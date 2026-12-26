//! Worker API: CRUD + start/stop/peek (RR-0034; parts of RR-0035 rename/alias
//! and RR-0040 group/env/permissions changes; Invariants 13, 17, 37, 43).
//!
//! Mounted at `/api/workers` inside the `protected` router (api/mod.rs), so
//! every handler sits behind bearer auth; the legacy `/api/sessions/*` paths
//! reach the same handlers through `aliases::alias_layer` (RR-0018a) and are
//! equally protected because the rewrite happens outside auth.
//!
//! Every mutation goes through `Store::write_async` and reports honestly:
//! `applied: false` with no rev/version bump on no-ops (Invariant 37), a
//! `ConfigChangeResult` naming the apply mode and any session swap on config
//! changes (Invariant 43), and `PendingEvent`s for every real change so
//! SSE/delta-sync consumers see it (Invariant 35).

use super::lifecycle_turns::{Ticket, Turn};
use super::aliases::{alias_fields, FieldStyle};
use super::health::{Admission, AdmissionOverride};
use super::worker_projection;
use super::AppState;
use crate::db::queries::{self, SessionRow, WorkerRow};
use crate::db::{PendingEvent, WriteOutcome};
use amux_core::ids::{GroupId, SessionId, WorkerId};
use amux_core::provider::{ProviderCapabilities, ProviderId};
use amux_core::revision::{EntityType, MutationKind};
use amux_core::search::PagedResponse;
use amux_core::session::{backend_ref, BackendId, ExitReason};
use amux_core::worker_type::WorkerTypeId;
use amux_core::worker::{
    apply_config, ConfigChangeResult, Worker, WorkerCapabilities, WorkerConfig, WorkerLifecycle,
    WorkerState,
};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_workers).post(create_worker))
        .route(
            "/{id}",
            get(get_worker).patch(patch_worker).delete(delete_worker),
        )
        .route("/{id}/start", post(start_worker))
        .route("/{id}/stop", post(stop_worker))
        .route("/{id}/peek", get(peek_worker))
        // THE CANONICAL SPELLING OF `send`, promoted out of the catch-all
        // (`/api/workers/{name}/{*verb}` in session_verbs.rs) that has been
        // answering it. Only `send` is promoted: naming the other 40-odd verbs
        // here would freeze the fleet substrate's spelling into this API before
        // anyone has decided which of them belong to it. The catch-all shrinks
        // as verbs earn a home, rather than being replaced wholesale.
        //
        // The body limit is disabled for the same reason the catch-all router
        // disables it: long prompts ride /send bodies. Scoped to this route, so
        // no other worker route's limit changes.
        .route(
            "/{id}/send",
            post(send_worker).layer(axum::extract::DefaultBodyLimit::disable()),
        )
        // AF-288, first of the nine RESOURCE verbs AF-203 classified. Promoted
        // now rather than with the rest because its precondition was the one
        // that had to land first: #137 (@tsukimiya) showed that exempting
        // `duplicate` is exactly what makes an unregistered twin reachable, so
        // the route had to wait on `register_twin`. That is settled (AF-236),
        // and the handler delegates to the SAME `duplicate_verb` the catch-all
        // runs, so the rollback-on-failed-registration has one implementation
        // rather than two.
        .route("/{id}/duplicate", post(duplicate_worker))
        // AF-288, the mechanical remainder of the RESOURCE set. Each delegates
        // to the same `*_verb` fn the catch-all runs, so promoting a verb moves
        // where it is ADDRESSED without forking what it DOES. `report` and
        // `steer` are deliberately absent: the classification calls them
        // load-bearing (D1's exit condition and turn-boundary delivery), and
        // they need their store-managed semantics decided rather than extracted.
        .route("/{id}/pause", post(pause_worker))
        .route("/{id}/resume", post(resume_worker_route))
        .route("/{id}/wake", post(wake_worker))
        .route("/{id}/reset", post(reset_worker))
        .route("/{id}/clear", post(clear_worker))
        .route("/{id}/resize", post(resize_worker))
        .route("/{id}/keys", post(keys_worker))
        // `report` is the harness reporting its own state — D1's exit condition
        // in ethos.md, the durable inverse of terminal scraping. Promoted last
        // of the routine set because it is the one whose UNAVAILABILITY on the
        // canonical surface is most costly, not because it was hard: the arm
        // was already a one-line delegation. Attribution is unchanged, since the
        // headers ride through to the same `report_post`.
        .route("/{id}/report", post(report_worker))
        // `steer` is the last RESOURCE verb and the only one that is READ AND
        // WRITE at one action: GET lists the lane's steering queue, POST queues,
        // DELETE cancels. `any` rather than `get`+`post` because the method
        // split lives inside the verb already, and splitting it here would put
        // the same decision in two places that can disagree.
        .route("/{id}/steer", axum::routing::any(steer_worker))
        // AF-294, the GUARDS pair: reachable ONLY through the catch-all until
        // now, which is what made them the awkward two. `config` is PATCH-only
        // and `share` is its own family that takes any method.
        .route("/{id}/config", axum::routing::patch(config_worker))
        .route("/{id}/share", axum::routing::any(share_worker))
        // AF-293. These two were filed under CONFIG READS, and they are not
        // reads: each has a GET arm and a POST arm, so a route mounted with
        // `get` would promote half a verb. Reclassified to RESOURCE in the doc.
        .route(
            "/{id}/instructions",
            axum::routing::any(instructions_worker),
        )
        .route("/{id}/memory", axum::routing::any(memory_worker))
        // AF-291: the checkout SUB-RESOURCE, grouped rather than promoted flat.
        // Six sibling routes on a worker for one sub-resource is the shape the
        // classification calls a UX defect IN the primitives; git/commits,
        // git/commit-detail and git/diff already had the right shape and are
        // the argument for it.
        //
        // EXPLICIT PER SUB-VERB, never `/{id}/git/{*sub}`. A wildcard here would
        // reproduce AF-204's defect one level down: an unrouted sub-verb would
        // answer whatever it answers instead of 404ing, and the route table
        // could not say which parts of the sub-resource exist.
        .route("/{id}/git", post(git_checkout_worker))
        .route("/{id}/git/commits", get(git_sub_read))
        .route("/{id}/git/commit-detail", get(git_sub_read))
        .route("/{id}/git/diff", get(git_sub_read))
        .route("/{id}/git/dirty", get(git_dirty_worker))
        .route("/{id}/git/push", post(git_push_worker))
        .route("/{id}/git/commit-report", post(git_commit_report_worker))
        .route(
            "/{id}/git/tracked-files",
            axum::routing::any(git_tracked_files_worker),
        )
        .route(
            "/{id}/git/commit-guard",
            axum::routing::any(git_commit_guard_worker),
        )
}

/// `GET /api/ollama/models` — list locally installed Ollama models by running
/// `ollama list`. Returns `{"models": ["qwen3.8:27b", ...]}`. Empty array when
/// the Ollama daemon is not running or the binary is missing — never an error,
/// so the dashboard can use the result to populate a picker without catching.
pub async fn ollama_models() -> impl IntoResponse {
    use crate::provider::static_providers::OllamaAdapter;
    use crate::provider::ProviderAdapter;
    let models = OllamaAdapter::default().models().await;
    Json(json!({ "models": models }))
}

/// `GET /api/models` — the typed, provider-aware model catalog used by every
/// dashboard picker. Backed by `provider::live_catalog`: whenever a vendor
/// API key (ANTHROPIC_API_KEY/OPENAI_API_KEY/GEMINI_API_KEY) is configured,
/// the periodic `model-catalog-refresh` job has already asked that vendor
/// directly, and its cached snapshot — a union over the static catalog, so a
/// probe failure never removes a previously offered id — is what this route
/// serves. No live snapshot yet (fresh boot, no keys configured, or every
/// probe has failed) falls back to the compiled-in static catalog alone, and
/// that fallback's own age is the honest signal worth a WARN: a working live
/// probe already answers the "is this current" question a human would
/// otherwise have to.
pub async fn model_catalog() -> impl IntoResponse {
    use crate::provider::live_catalog;
    use crate::provider::model_catalog::{catalog, CATALOG_UPDATED_AT};
    use std::sync::atomic::{AtomicBool, Ordering};

    let live = live_catalog::current();
    let (models, live_providers): (Vec<Value>, Vec<Value>) = match &live {
        Some(snap) => (
            snap.entries
                .iter()
                .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
                .collect(),
            snap.providers
                .iter()
                .map(|p| serde_json::to_value(p).unwrap_or(Value::Null))
                .collect(),
        ),
        None => (
            catalog()
                .into_iter()
                .map(|m| {
                    json!({
                        "vendor": m.vendor,
                        "provider": m.provider,
                        "id": m.id,
                        "model_type": m.model_type,
                        "worker_selectable": m.worker_selectable,
                        "source": "static",
                    })
                })
                .collect(),
            Vec::new(),
        ),
    };

    let updated = chrono::NaiveDate::parse_from_str(CATALOG_UPDATED_AT, "%Y-%m-%d").ok();
    let age_days = updated.map(|date| (chrono::Utc::now().date_naive() - date).num_days());
    let review_due = age_days.is_none_or(|days| days > 45);
    static WARNED_STALE: AtomicBool = AtomicBool::new(false);
    if review_due && live.is_none() && !WARNED_STALE.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            kind = "provider_model_catalog_stale",
            verdict = "review_required",
            measured = true,
            n_considered = models.len(),
            catalog_updated_at = CATALOG_UPDATED_AT,
            age_days = age_days.unwrap_or(-1),
            "static provider model catalog is overdue for comparison with vendor catalogs, \
             and no live refresh has run to cover the gap"
        );
    }

    Json(json!({
        "models": models,
        "catalog_updated_at": CATALOG_UPDATED_AT,
        "custom_model_ids": true,
        "review_due": review_due,
        "measured": true,
        "n_considered": models.len(),
        "why_unmeasured": null,
        "live_catalog": {
            "measured": live.is_some(),
            "computed_at": live.as_ref().map(|s| s.computed_at),
            "providers": live_providers,
        },
        "sources": {
            "openai": "https://developers.openai.com/api/docs/models/all",
            "anthropic": "https://platform.claude.com/docs/en/models/overview",
            "google": "https://ai.google.dev/gemini-api/docs/models"
        }
    }))
}

// ---- shared helpers -----------------------------------------------------

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

use super::internal;

fn not_found(key: &str) -> Response {
    err(
        StatusCode::NOT_FOUND,
        json!({ "error": "worker not found", "key": key }),
    )
}

/// Provider capabilities lookup, served from the REAL registry (AMUX-2613
/// gap 3 — this used to hardcode the all-false default, so a claude worker's
/// model change always classified as SessionRestart while the adapter's
/// measured matrix said `hot_model_switch: true`; the capability existed and
/// never reached the classifier, ethos rule 1). The registry is process-wide
/// and immutable, built once: `resolve` handles the worker-row legacy
/// spelling ("claude" -> "claude-code"). A provider the registry does not
/// know keeps the conservative all-false default — over-restarting is the
/// honest fallback for capabilities nobody measured.
/// `pub(crate)` because session_verbs' hot model switch (AMUX-2617) asks the
/// same question of the same registry: duplicating the accessor would give the
/// fleet path its own OnceLock and its own idea of the capability matrix, and
/// two components disagreeing about one fact is the shape of ethos rule 4.
pub(crate) fn provider_caps(provider: &str) -> ProviderCapabilities {
    static REGISTRY: std::sync::OnceLock<crate::provider::ProviderRegistry> =
        std::sync::OnceLock::new();
    REGISTRY
        .get_or_init(crate::provider::default_registry)
        .resolve(provider)
        .map(|a| a.capabilities())
        .unwrap_or_default()
}

/// The serde tag of a WorkerState ("stopped", "starting", ...) for
/// StatusChanged events and error bodies.
fn state_tag(state: &WorkerState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|v| v.get("state").and_then(|s| s.as_str()).map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

/// The status string for a typed state, in the projection's vocabulary
/// (`worker_projection::python_status`), so a mutation receipt and both list
/// routes spell one state one way. A stopped worker reads blank there.
fn dashboard_status(state: &WorkerState) -> &'static str {
    worker_projection::python_status(&serde_json::to_string(state).unwrap_or_default())
}

/// The canonical API body for a worker. Field aliasing (RR-0018a) is applied
/// by callers via `alias_fields`.
///
/// This is the typed store's half of a record. A mutation receipt returns it
/// as is; `GET /api/workers[/{id}]` passes it to
/// `worker_projection::worker_record`, which overwrites every shared field
/// (`status`, `running`, `preview`, `task_name`, ...) from the `/api/sessions`
/// projection row.
fn worker_body(row: &WorkerRow) -> Value {
    let status = dashboard_status(&row.state);
    let running = !matches!(row.state, WorkerState::Stopped);
    let rate_limited_until = match &row.state {
        WorkerState::RateLimited { reset_at } => reset_at.map(|t| t.to_rfc3339()),
        _ => None,
    };
    json!({
        "id": row.id,
        "name": row.display_name,
        "display_name": row.display_name,
        "name_aliases": row.name_aliases,
        "cwd": row.cwd,
        "dir": row.cwd,
        "provider": row.provider,
        "model": row.model,
        "backend": row.backend,
        "worker_type": row.worker_type,
        "renderer": WorkerTypeId::new(row.worker_type.clone()).descriptor().renderer,
        "environment": row.environment,
        "permissions": row.permissions,
        "group": row.group_id,
        "state": serde_json::to_value(&row.state).unwrap_or_else(|_| json!({"state": "stopped"})),
        "status": status,
        "running": running,
        "rate_limited_until": rate_limited_until,
        "version": row.version,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
        // A GET serializes these from the /api/sessions projection row
        // (worker_projection::worker_record); the receipt keeps placeholders.
        "preview_lines": Value::Null,
        "preview": Value::Null,
        "tokens": Value::Null,
        "last_activity": row.updated_at,
        "task_name": Value::Null,
        "lifecycle": row.lifecycle.as_str(),
    })
}

/// Event with no snapshot (session rows and other entities replay does not
/// yet reconstruct). Worker mutations must use [`ev_worker`] instead so the
/// journal stays replayable for them (RR-0111a).
fn ev(entity_type: EntityType, id: &str, mutation: MutationKind) -> PendingEvent {
    PendingEvent {
        entity_type,
        entity_id: id.to_string(),
        mutation,
        payload: None,
    }
}

/// Worker event carrying the post-mutation snapshot (RR-0111a). Every worker
/// event site has the row it just wrote in hand inside the write closure, so
/// the snapshot is one serialization — the journal can then replay worker
/// state without consulting the live table.
fn ev_worker(row: &WorkerRow, mutation: MutationKind) -> PendingEvent {
    PendingEvent {
        entity_type: EntityType::Worker,
        entity_id: row.id.clone(),
        mutation,
        payload: Some(row.snapshot()),
    }
}

fn no_write() -> WriteOutcome {
    WriteOutcome {
        applied: false,
        events: Vec::new(),
    }
}

/// Park a handler-level outcome in the slot and return the write outcome —
/// the only way data leaves a `Store::write` closure, since the closure's
/// return type is fixed by the writer loop.
fn finish<T>(
    slot: &Mutex<Option<T>>,
    outcome: T,
    write: WriteOutcome,
) -> rusqlite::Result<WriteOutcome> {
    *slot.lock().expect("outcome slot poisoned") = Some(outcome);
    Ok(write)
}

/// Map a non-SQL corruption (e.g. an unparseable id in a row we minted) into
/// the closure's error type so it surfaces as a 500 instead of a panic.
fn corrupt(e: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(e))
}

/// Resolve `display_name` vs the legacy `name` spelling (RR-0018a request
/// rule): either is accepted; both-present-and-different is a 400 naming
/// both values — never a silently picked winner (Invariant 37).
fn resolve_name_fields(
    display_name: Option<String>,
    name: Option<String>,
) -> Result<Option<String>, Box<Response>> {
    match (display_name, name) {
        (Some(a), Some(b)) if a != b => Err(Box::new(err(
            StatusCode::BAD_REQUEST,
            json!({
                "error": "display_name and name (legacy alias) carry different values",
                "display_name": a,
                "name": b,
            }),
        ))),
        (a, b) => Ok(a.or(b)),
    }
}

// ---- GET /api/workers ---------------------------------------------------

#[derive(Deserialize)]
pub struct ListParams {
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "default_limit")]
    pub limit: u64,
    #[serde(default)]
    pub lifecycle: Option<String>,
}

fn default_limit() -> u64 {
    200
}

/// List workers, PagedResponse-shaped (Invariant 40: `total`/`truncated`
/// announce what a page omits instead of silently capping).
/// Optional `?lifecycle=active` (or comma-separated: `active,paused`) filter.
///
/// THE SAME FLEET AS `/api/sessions` (audit P2, step 9). Every record is
/// serialized from that route's projection row by
/// [`worker_projection::worker_record`]; the typed store adds only the fields
/// it alone has. Typed workers come first in their creation order, then every
/// fleet worker the typed store does not know, by name. A typed row the
/// snapshot does not carry (a deleted row asked for by `?lifecycle=deleted`)
/// is served from the typed body alone and counted as `unprojected`.
pub async fn list_workers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(p): Query<ListParams>,
) -> Response {
    let offset = p.offset;
    let limit = p.limit.clamp(1, 1000);
    let lifecycles: Vec<WorkerLifecycle> = p
        .lifecycle
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter_map(|s| WorkerLifecycle::parse(s.trim()))
        .collect();
    let store = state.store.clone();
    let wanted = lifecycles.clone();
    let joined = crate::db::interactions::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        if wanted.is_empty() {
            Ok(queries::list_workers(&conn, 0, TYPED_ROWS_MAX)?.0)
        } else {
            Ok(queries::list_workers_by_lifecycle(&conn, &wanted, 0, TYPED_ROWS_MAX)?.0)
        }
    })
    .await;
    let typed_rows = match joined {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e),
    };
    worker_projection::refresh_for_typed(typed_rows.iter().map(|r| r.updated_at.as_str()));
    let fleet = match super::sessions_legacy::caller_sessions_values(state.store.clone(), &headers).await {
        Ok(rows) => rows,
        Err(e) => return super::sessions_legacy::discovery_failure(&e, e.to_string()),
    };
    let wanted_tags: Vec<&str> = lifecycles.iter().map(|l| l.as_str()).collect();
    // `sources[i]` is the projection row `records[i]` was serialized from.
    let mut records: Vec<Value> = Vec::new();
    let mut sources: Vec<Option<&Value>> = Vec::new();
    let mut unprojected = 0usize;
    for row in &typed_rows {
        let proj = worker_projection::row_for(&fleet, &row.display_name);
        records.push(match proj {
            Some(p) => worker_projection::worker_record(p, Some(worker_body(row))),
            None => {
                unprojected += 1;
                worker_body(row)
            }
        });
        sources.push(proj);
    }
    let typed_names: std::collections::BTreeSet<String> =
        typed_rows.iter().map(|r| r.display_name.to_lowercase()).collect();
    let mut untyped: Vec<&Value> = fleet
        .iter()
        .filter(|r| {
            r.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| !typed_names.contains(&n.to_lowercase()))
        })
        .filter(|r| {
            wanted_tags.is_empty()
                || r.get("lifecycle")
                    .and_then(Value::as_str)
                    .is_some_and(|l| wanted_tags.contains(&l))
        })
        .collect();
    untyped.sort_by_key(|r| r.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase());
    for proj in untyped {
        records.push(worker_projection::worker_record(proj, None));
        sources.push(Some(proj));
    }
    let checked: Vec<(&Value, &Value)> = sources
        .iter()
        .zip(&records)
        .filter_map(|(src, rec)| src.map(|p| (p, rec)))
        .collect();
    worker_projection::note_verdict("/api/workers", &checked, unprojected);
    let all = records;
    let total = all.len() as u64;
    let page: Vec<Value> = all
        .into_iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .collect();
    let page = match PagedResponse::new(page, total, offset, limit) {
        Ok(p) => p,
        Err(e) => return internal(e),
    };
    match serde_json::to_value(&page) {
        Ok(v) => Json(alias_fields(v, FieldStyle::default())).into_response(),
        Err(e) => internal(e),
    }
}

/// Every typed row is read per list call: the typed store is small (6 rows
/// live) and paging happens over the merged fleet, not over the typed table.
const TYPED_ROWS_MAX: u64 = 100_000;

// ---- POST /api/workers --------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)] // Invariant 37: unknown fields are rejected, not dropped
pub struct CreateWorkerBody {
    #[serde(default)]
    pub display_name: Option<String>,
    /// Legacy spelling (the Python dashboard says "name"); RR-0018a request
    /// aliasing rules apply.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub environment: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub permissions: Option<Vec<String>>,
    #[serde(default)]
    pub group: Option<String>,
    /// ACW-2: `coding` (default), `chat` or `shell`; see `amux_core::worker_type`.
    #[serde(default)]
    pub worker_type: Option<String>,
}

/// AF-651 (gh#202): `backend` was accepted as any string and answered
/// `applied:true` with no enum validation, deferring the failure to spawn
/// time — where `backend_of_cfg` (session_verbs.rs) silently falls through
/// any value that is not `"herdr"`/`"tmux"` to the `tmux` default. The valid
/// set is closed and known (that fallthrough IS the closure, empirically:
/// there is no third arm), so this validates it the same way `group` already
/// is a few lines below — parsed OUTSIDE the write closure, a clean 400
/// before anything touches the writer thread, the accepted set named in the
/// error body. Case-insensitive to match what `backend_of_cfg` itself
/// normalizes at spawn time, so this never rejects a value that would
/// actually have worked.
///
/// `permissions` is the OTHER half of gh#202; see `parse_permission` below,
/// wired in at the same two call sites once AF-650 settled what the field's
/// real vocabulary is.
fn parse_backend_id(raw: &str) -> Result<BackendId, String> {
    match raw.trim().to_lowercase().as_str() {
        BackendId::HERDR => Ok(BackendId::herdr()),
        BackendId::TMUX => Ok(BackendId::tmux()),
        _ => Err(format!(
            "backend must be one of: {}, {} — got {raw:?}",
            BackendId::HERDR,
            BackendId::TMUX,
        )),
    }
}

/// AF-650 (gh#203). Named backend's sibling ambiguity: aicodingND reported
/// `permissions` as stored, echoed, and never read at spawn — six hits, all
/// storage or serialization, so the field reads as an inert security control.
/// That undersold it. There IS a consumer, and its narrowness is the real
/// finding: api/policy.rs's `authorize_dispatch` denies task dispatch when an
/// entry is exactly `"deny:*"` or `"deny:execute_task"`. Re-checked here
/// rather than trusted from that report, and the re-check found a SECOND
/// consumer the report missed entirely: backend/bootstrap.rs's spawn-command
/// builder appends `--dangerously-skip-permissions` to a Claude invocation
/// when an entry is exactly `"unsafe"` or `"claude:skip_permissions"`. Grepped
/// the whole crate for all four literals to confirm there is no fifth: there
/// is not. So the real vocabulary is these four, not the two originally
/// reported, and getting it wrong in EITHER direction is a real cost —
/// narrower silently disables a permission an operator is relying on, wider
/// leaves the exact gh#203 gap open for the one this report missed, which
/// gates a genuine safety bypass rather than a task-dispatch policy.
///
/// This is the smallest change that makes the field's promise equal its
/// behaviour (its own recommended third option, over "wire into spawn" — a
/// new permission model — or "remove from the API surface" — a breaking
/// change to a field with a real, if narrow, consumer). It does not invent
/// policy; it names the policy that already runs.
const KNOWN_PERMISSIONS: [&str; 4] = [
    "deny:*",
    "deny:execute_task",
    "unsafe",
    "claude:skip_permissions",
];

fn parse_permission(raw: &str) -> Result<String, String> {
    if KNOWN_PERMISSIONS.contains(&raw) {
        Ok(raw.to_string())
    } else {
        Err(format!(
            "permissions entries must be one of: {} — got {raw:?}",
            KNOWN_PERMISSIONS.join(", "),
        ))
    }
}

fn parse_permissions(raw: &[String]) -> Result<Vec<String>, String> {
    raw.iter().map(|p| parse_permission(p)).collect()
}

/// Fleet-membership writes drop the legacy session-list cache (AMUX-2957).
///
/// The 2s cache on GET /api/sessions (7ca14b5) is invalidated on CONFIG writes
/// (AMUX-2926) — but a worker CREATE is also a list-shape change, and it was
/// not covered. Unobservable until tonight: the new worker-card-counts e2e
/// polls the dashboard in parallel, keeping the cache perpetually warm, so
/// control-plane's create-then-read (which had always passed) started landing
/// inside a hot window and reading a list from before its own create —
/// "legacy array carries the worker: Received: undefined". A cache that is
/// only cold when nobody is looking is how a passing test and a broken
/// product trade places. Wrapper, not per-return calls, for the same reason
/// as config_patch: a dozen exits, and the next one added would miss it.
pub async fn create_worker(state: State<AppState>, body: Json<CreateWorkerBody>) -> Response {
    let out = create_worker_inner(state, body).await;
    crate::api::sessions_legacy::invalidate_sessions_cache();
    out
}

async fn create_worker_inner(
    State(state): State<AppState>,
    Json(body): Json<CreateWorkerBody>,
) -> Response {
    let display_name = match resolve_name_fields(body.display_name, body.name) {
        Ok(Some(n)) if !n.trim().is_empty() => n,
        Ok(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": "display_name is required" }),
            )
        }
        Err(resp) => return *resp,
    };
    let group = match &body.group {
        Some(g) => match GroupId::parse(g) {
            Ok(id) => Some(id),
            Err(e) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": e.to_string(), "group": g }),
                )
            }
        },
        None => None,
    };
    let backend = match &body.backend {
        Some(b) => match parse_backend_id(b) {
            Ok(id) => Some(id),
            Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e, "backend": b })),
        },
        None => None,
    };
    let permissions = match &body.permissions {
        Some(p) => match parse_permissions(p) {
            Ok(v) => Some(v),
            Err(e) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": e, "permissions": p }),
                )
            }
        },
        None => None,
    };
    let worker_type = match WorkerTypeId::parse(body.worker_type.as_deref().unwrap_or("")) {
        Ok(t) => t,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": e, "worker_type": body.worker_type }),
            )
        }
    };
    let provider = body.provider.unwrap_or_else(|| {
        if worker_type.as_str() == WorkerTypeId::SHELL { WorkerTypeId::SHELL.into() } else { "claude".into() }
    });
    if let Err(e) = worker_type.descriptor().validate(&provider, false) {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": e, "worker_type": worker_type }),
        );
    }
    let config = WorkerConfig {
        worker_type,
        display_name,
        name_aliases: Vec::new(),
        cwd: body.cwd.unwrap_or_default(),
        provider: ProviderId::new(provider),
        model: body.model,
        backend: backend.unwrap_or_default(),
        environment: body.environment.unwrap_or_default(),
        permissions: permissions.unwrap_or_default(),
        group,
    };

    // RR-0034 create contract: server-minted ULID id, version 0, Stopped.
    let id = WorkerId::from_ulid(ulid::Ulid::new());
    let now = chrono::Utc::now().to_rfc3339();
    let row = WorkerRow::new(&id, &config, &now);

    let row_for_write = row.clone();
    let write = state
        .store
        .write_async(move |conn| {
            queries::insert_worker(conn, &row_for_write)?;
            Ok(WriteOutcome {
                applied: true,
                events: vec![ev_worker(&row_for_write, MutationKind::Created)],
            })
        })
        .await;
    match write {
        Ok(reply) => {
            let mut v = alias_fields(worker_body(&row), FieldStyle::default());
            v["rev"] = json!(reply.rev.0);
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => internal(e),
    }
}

// ---- GET /api/workers/{id} ----------------------------------------------

/// Detail by id, display_name, or alias (Invariant 17 — see
/// `queries::get_worker` for the resolution order), or by the name of a fleet
/// worker the typed store does not know. Serialized from the `/api/sessions`
/// projection row like the list, so the two routes agree about it.
pub async fn get_worker(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Response {
    let store = state.store.clone();
    let k = key.clone();
    let joined = crate::db::interactions::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        Ok(queries::get_worker(&conn, &k)?)
    })
    .await;
    let typed = match joined {
        Ok(Ok(row)) => row,
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e),
    };
    if let Some(row) = &typed {
        worker_projection::refresh_for_typed(std::iter::once(row.updated_at.as_str()));
    }
    let fleet = match super::sessions_legacy::caller_sessions_values(state.store.clone(), &headers).await {
        Ok(rows) => rows,
        Err(e) => return super::sessions_legacy::discovery_failure(&e, e.to_string()),
    };
    let name = typed.as_ref().map_or(key.as_str(), |r| r.display_name.as_str());
    let body = match (worker_projection::row_for(&fleet, name), &typed) {
        (Some(proj), t) => {
            let record = worker_projection::worker_record(proj, t.as_ref().map(worker_body));
            worker_projection::note_verdict("/api/workers/{id}", &[(proj, &record)], 0);
            record
        }
        (None, Some(row)) => {
            worker_projection::note_verdict("/api/workers/{id}", &[], 1);
            worker_body(row)
        }
        (None, None) => return not_found(&key),
    };
    Json(alias_fields(body, FieldStyle::default())).into_response()
}

// ---- PATCH /api/workers/{id} --------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)] // Invariant 37
pub struct PatchWorkerBody {
    #[serde(default)]
    pub display_name: Option<String>,
    /// Legacy spelling of display_name (RR-0018a).
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    /// NOTE: absent = unchanged. Clearing a model back to provider-default
    /// (`"model": null`) is indistinguishable from absent in this shape and
    /// therefore not supported yet — a double-Option lands with the full
    /// RR-0037 model-change work.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub environment: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub permissions: Option<Vec<String>>,
    #[serde(default)]
    pub group: Option<String>,
    /// ACW-2: switching type swaps the execution adapter (`SessionRestart`).
    #[serde(default)]
    pub worker_type: Option<String>,
    /// Optimistic concurrency (Invariant 35): when present, the write only
    /// applies if the entity is still at this version; otherwise 409.
    #[serde(default)]
    pub expect_version: Option<u64>,
}

enum PatchOutcome {
    NotFound,
    /// The merged config is one its worker type cannot run (ACW-2).
    Invalid {
        error: String,
    },
    Conflict {
        current_version: u64,
    },
    Noop {
        body: Value,
    },
    Applied {
        body: Value,
        change: ConfigChangeResult,
    },
}

pub async fn patch_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<PatchWorkerBody>,
) -> Response {
    if let Some(refusal) = crate::api::session_verbs::membership_patch_refusal(&headers, body.group.is_some()) { return refusal; }
    let display_name = match resolve_name_fields(body.display_name.clone(), body.name.clone()) {
        Ok(n) => n,
        Err(resp) => return *resp,
    };
    // Parse the group id OUTSIDE the write closure so a bad request is a
    // clean 400 before anything touches the writer thread.
    let group: Option<GroupId> = match &body.group {
        Some(g) => match GroupId::parse(g) {
            Ok(id) => Some(id),
            Err(e) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": e.to_string(), "group": g }),
                )
            }
        },
        None => None,
    };
    // Same shape, same reason (AF-651 / gh#202): backend was PATCHable to any
    // string, stored, and answered `applied:true` — a wrong answer that does
    // not look wrong (ethos rule 4), since the value nothing will honour is
    // echoed back exactly as sent.
    let backend: Option<BackendId> = match &body.backend {
        Some(b) => match parse_backend_id(b) {
            Ok(id) => Some(id),
            Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e, "backend": b })),
        },
        None => None,
    };
    // AF-650 (gh#203): same boundary, the other half of the field pair.
    // `permissions` is a Vec, so this validates every entry and reports the
    // list back on refusal, not just the one that failed first.
    let permissions: Option<Vec<String>> = match &body.permissions {
        Some(p) => match parse_permissions(p) {
            Ok(v) => Some(v),
            Err(e) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": e, "permissions": p }),
                )
            }
        },
        None => None,
    };

    let worker_type: Option<WorkerTypeId> = match &body.worker_type {
        Some(t) => match WorkerTypeId::parse(t) {
            Ok(id) => Some(id),
            Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e, "worker_type": t })),
        },
        None => None,
    };

    let slot: Arc<Mutex<Option<PatchOutcome>>> = Arc::new(Mutex::new(None));
    let slot_w = slot.clone();
    let key_w = key.clone();

    let write = state
        .store
        .write_async(move |conn| {
            let Some(row) = queries::get_worker(conn, &key_w)? else {
                return finish(&slot_w, PatchOutcome::NotFound, no_write());
            };
            // Conflict outranks no-op: a stale caller should learn their view
            // of the world is old, even if the change they wanted is moot.
            if let Some(expect) = body.expect_version {
                if expect != row.version {
                    return finish(
                        &slot_w,
                        PatchOutcome::Conflict {
                            current_version: row.version,
                        },
                        no_write(),
                    );
                }
            }

            let old_cfg = row.config();
            let mut new_cfg = old_cfg.clone();
            if let Some(v) = display_name {
                new_cfg.display_name = v;
            }
            if let Some(v) = body.cwd {
                new_cfg.cwd = v;
            }
            if let Some(v) = body.provider {
                new_cfg.provider = ProviderId::new(v);
            }
            if let Some(v) = body.model {
                new_cfg.model = Some(v);
            }
            if let Some(id) = backend.clone() {
                new_cfg.backend = id;
            }
            if let Some(v) = body.environment {
                new_cfg.environment = v;
            }
            if let Some(v) = permissions.clone() {
                new_cfg.permissions = v;
            }
            if let Some(g) = group {
                new_cfg.group = Some(g);
            }
            if let Some(t) = worker_type.clone() {
                new_cfg.worker_type = t;
            }
            // Validate the MERGED config: a type-only patch must be checked
            // against the provider already on the row, not just the body.
            if let Err(error) = new_cfg
                .worker_type
                .descriptor()
                .validate(new_cfg.provider.as_str(), false)
            {
                return finish(&slot_w, PatchOutcome::Invalid { error }, no_write());
            }
            // Invariant 17: a rename leaves the old name behind as an alias,
            // so `@old-name` written yesterday still resolves tomorrow.
            if new_cfg.display_name != old_cfg.display_name {
                new_cfg.name_aliases.retain(|a| a != &new_cfg.display_name);
                if !new_cfg.name_aliases.contains(&old_cfg.display_name) {
                    new_cfg.name_aliases.push(old_cfg.display_name.clone());
                }
            }

            if new_cfg == old_cfg {
                // Invariant 37: a no-op says so — no version bump, no rev
                // bump, no events.
                return finish(
                    &slot_w,
                    PatchOutcome::Noop {
                        body: worker_body(&row),
                    },
                    no_write(),
                );
            }

            let worker_id = WorkerId::parse(&row.id).map_err(corrupt)?;
            let live = queries::live_session_for(conn, &row.id)?;
            let current_session = live.as_ref().and_then(|s| SessionId::parse(&s.id).ok());

            // Classification + application via core (`apply_config` calls
            // `classify_config_change` and escalates to the strongest mode).
            let mut core_worker =
                Worker::new(worker_id.clone(), old_cfg, WorkerCapabilities::default());
            core_worker.state = row.state.clone();
            core_worker.version = row.version;
            let now = chrono::Utc::now();
            let (updated, change) = apply_config(
                core_worker,
                new_cfg.clone(),
                &provider_caps(new_cfg.provider.as_str()),
                now,
                current_session,
                || SessionId::from_ulid(ulid::Ulid::new()),
            );
            let now_s = now.to_rfc3339();

            let n = queries::update_worker_config(conn, &row.id, &new_cfg, row.version, &now_s)?;
            if n == 0 {
                // Unreachable under the single-writer (we read the version in
                // this same transaction), kept because the guarded UPDATE is
                // the real optimistic check when these queries compose
                // elsewhere.
                return finish(
                    &slot_w,
                    PatchOutcome::Conflict {
                        current_version: row.version,
                    },
                    no_write(),
                );
            }

            // The post-mutation row, built BEFORE the events so each worker
            // event can journal it as its payload (RR-0111a): config from
            // new_cfg, version bumped exactly as update_worker_config wrote
            // it, state as apply_config decided.
            let mut new_row = row.clone();
            new_row.set_config(&new_cfg);
            new_row.version = row.version + 1;
            new_row.state = updated.state.clone();
            new_row.updated_at = now_s.clone();

            let mut events = Vec::new();
            if updated.state != row.state {
                queries::update_worker_state(conn, &row.id, &updated.state, &now_s)?;
                events.push(ev_worker(
                    &new_row,
                    MutationKind::StatusChanged {
                        from: state_tag(&row.state),
                        to: state_tag(&updated.state),
                    },
                ));
            } else {
                events.push(ev_worker(&new_row, MutationKind::Updated));
            }

            // Session replacement bookkeeping (Invariant 43). The actual
            // process swap arrives with the orchestrator (RR-0041); the
            // durable record — old session ended as Replaced, new session
            // row Starting — is written here so the swap is one auditable
            // event, never an unpaired death and birth.
            if change.session_replaced {
                if let (Some(old_ses), Some(new_ses)) = (&change.old_session, &change.new_session) {
                    queries::end_session(conn, old_ses.as_str(), &ExitReason::Replaced, &now_s)?;
                    events.push(ev(
                        EntityType::Session,
                        old_ses.as_str(),
                        MutationKind::Updated,
                    ));
                    queries::insert_session(
                        conn,
                        &SessionRow {
                            id: new_ses.as_str().to_string(),
                            worker_id: row.id.clone(),
                            backend: new_cfg.backend.as_str().to_string(),
                            backend_ref: backend_ref(&worker_id),
                            pid: None,
                            started_at: now_s.clone(),
                            ended_at: None,
                            exit_reason: None,
                        },
                    )?;
                    events.push(ev(
                        EntityType::Session,
                        new_ses.as_str(),
                        MutationKind::Created,
                    ));
                }
            }

            finish(
                &slot_w,
                PatchOutcome::Applied {
                    body: worker_body(&new_row),
                    change,
                },
                WriteOutcome {
                    applied: true,
                    events,
                },
            )
        })
        .await;

    let reply = match write {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let outcome = slot.lock().expect("outcome slot poisoned").take();
    match outcome {
        None => internal("patch produced no outcome"),
        Some(PatchOutcome::NotFound) => not_found(&key),
        Some(PatchOutcome::Invalid { error }) => {
            err(StatusCode::BAD_REQUEST, json!({ "error": error }))
        }
        Some(PatchOutcome::Conflict { current_version }) => err(
            StatusCode::CONFLICT,
            json!({ "error": "version conflict", "current_version": current_version }),
        ),
        Some(PatchOutcome::Noop { body }) => {
            let mut v = alias_fields(body, FieldStyle::default());
            v["applied"] = json!(false);
            v["change"] = Value::Null;
            Json(v).into_response()
        }
        Some(PatchOutcome::Applied { body, change }) => {
            let mut v = alias_fields(body, FieldStyle::default());
            v["applied"] = json!(true);
            v["change"] = serde_json::to_value(&change).unwrap_or(Value::Null);
            v["rev"] = json!(reply.rev.0);
            Json(v).into_response()
        }
    }
}

// ---- start / stop / delete ----------------------------------------------

enum StepOutcome {
    NotFound,
    /// The requested transition is illegal from the current state -> 409.
    Refused {
        error: &'static str,
        state: String,
    },
    Applied {
        body: Value,
    },
    /// Already in the requested state -> honest no-op (Invariant 37).
    Noop {
        body: Value,
    },
}

/// POST /api/workers/{id}/start — 202 Accepted. Writes the durable record of
/// the start (worker -> Starting, a live session row, events); the actual
/// process spawn is the orchestrator's job (RR-0041) and lands there — this
/// endpoint accepts the request, it does not pretend the process exists.
///
/// `admission` is `None` in the server, which reads the live host. A test
/// router pins it with `AdmissionOverride` (see health.rs for why).
pub async fn start_worker(
    State(state): State<AppState>,
    admission: Option<Extension<AdmissionOverride>>,
    Path(key): Path<String>,
) -> Response {
    // Lifecycle refusal is independent of host capacity and must remain stable.
    match state
        .store
        .read()
        .and_then(|conn| Ok(queries::get_worker(&conn, &key)?))
    {
        Ok(Some(row)) if !row.lifecycle.can_start() => {
            return err(
                StatusCode::CONFLICT,
                json!({"error":"worker must be active before starting; resume it first", "lifecycle":row.lifecycle.as_str()}),
            )
        }
        Ok(_) => {}
        Err(e) => return internal(e),
    }
    // Host admission check BEFORE any state is written (AMUX-3396 follow-through).
    //
    // amux published memory pressure on /health for nine days and never acted on
    // it. The 2026-08-24 JetsamEvent names the top holders at kill time and they
    // are Claude Code binaries — amux's own lanes — and three WindowServer
    // watchdog kills followed in a week. Refusing here is the cheap half: it does
    // not fix Apple's TCC deadlock, it stops amux being the reason the machine is
    // too starved to service it inside the watchdog's 40-second budget.
    //
    // Deliberately a REFUSAL and not a kill. Draining someone's in-flight lane is
    // a decision about a human's work (ethos rule 8); declining to start a NEW one
    // costs nobody anything they had.
    let (verdict, admission_source) = match admission {
        Some(Extension(AdmissionOverride(fixed))) => (fixed, "override"),
        None => (crate::api::health::admission(), "host"),
    };
    if verdict == Admission::Deny {
        let m = crate::api::health::mem_health();
        tracing::warn!(
            worker = %key,
            pressure = m.pressure,
            swap_used_mb = m.swap_used_mb,
            admission_source,
            "REFUSED to start worker — the host is out of memory headroom. amux lanes were \
             the top holders in the 2026-08-24 jetsam, and starvation is what turns the \
             recurring WindowServer/tccd stall into a watchdog kill. Nothing was stopped; \
             this only declines to start MORE (AMUX-3396)"
        );
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "error": "host is out of memory headroom — refusing to start another worker",
                "pressure": m.pressure,
                "swap_used_mb": m.swap_used_mb,
                "admission_source": admission_source,
                "hint": "nothing was stopped. Free memory or stop a lane, then retry. \
                         Threshold: AMUX_MEM_SWAP_DENY_MB (default 8192).",
            }),
        );
    }
    let slot: Arc<Mutex<Option<StepOutcome>>> = Arc::new(Mutex::new(None));
    let slot_w = slot.clone();
    let key_w = key.clone();
    let write = state
        .store
        .write_async(move |conn| {
            let Some(row) = queries::get_worker(conn, &key_w)? else {
                return finish(&slot_w, StepOutcome::NotFound, no_write());
            };
            if !row.lifecycle.can_start() {
                return finish(
                    &slot_w,
                    StepOutcome::Refused {
                        error: match row.lifecycle {
                            WorkerLifecycle::Archived => "worker is archived; restore it first",
                            WorkerLifecycle::Deleted => "worker is deleted",
                            _ => "worker lifecycle does not permit starting",
                        },
                        state: row.lifecycle.as_str().to_string(),
                    },
                    no_write(),
                );
            }
            if !matches!(row.state, WorkerState::Stopped) {
                return finish(
                    &slot_w,
                    StepOutcome::Refused {
                        error: "worker is not stopped",
                        state: state_tag(&row.state),
                    },
                    no_write(),
                );
            }
            let worker_id = WorkerId::parse(&row.id).map_err(corrupt)?;
            let ses_id = SessionId::from_ulid(ulid::Ulid::new());
            let now_s = chrono::Utc::now().to_rfc3339();
            queries::insert_session(
                conn,
                &SessionRow {
                    id: ses_id.as_str().to_string(),
                    worker_id: row.id.clone(),
                    backend: row.backend.clone(),
                    backend_ref: backend_ref(&worker_id),
                    pid: None,
                    started_at: now_s.clone(),
                    ended_at: None,
                    exit_reason: None,
                },
            )?;
            queries::update_worker_state(conn, &row.id, &WorkerState::Starting, &now_s)?;
            // The other half of the record: a start CLEARS an owner stop, or a
            // lane the owner deliberately resumed would read as "owner stopped"
            // forever and never be driven again. Same shape as the fleet start
            // path (`session_verbs`), so one predicate answers for both.
            record_owner_lifecycle(conn, &row.display_name, "session.started", "api-start")?;
            // Post-mutation snapshot for the journal (RR-0111a): the row as
            // update_worker_state just left it.
            let mut after = row.clone();
            after.state = WorkerState::Starting;
            after.updated_at = now_s.clone();
            let events = vec![
                ev_worker(
                    &after,
                    MutationKind::StatusChanged {
                        from: "stopped".into(),
                        to: "starting".into(),
                    },
                ),
                ev(EntityType::Session, ses_id.as_str(), MutationKind::Created),
            ];
            finish(
                &slot_w,
                StepOutcome::Applied {
                    body: json!({
                        "session": "starting",
                        "session_id": ses_id.as_str(),
                        "worker_id": row.id,
                        "state": "starting",
                    }),
                },
                WriteOutcome {
                    applied: true,
                    events,
                },
            )
        })
        .await;
    // A STORE MISS IS NOT A MISSING WORKER (AF-298), same shape as peek_worker:
    // the fleet is ~125 env-file lanes and one of them is a row in this table,
    // so 404ing every store miss answered "not found" for essentially every
    // real lane's start. Checked AFTER `step_response` would have converted
    // the outcome, not before, and — the point AF-398 raised — AFTER the
    // admission check above already ran unconditionally for THIS request
    // regardless of whether a row exists. So a fleet lane reaching this
    // fallback is governed by the exact same memory-pressure refusal a
    // store-row start already gets; this closes AF-398's gap for this route
    // rather than routing around it, and does not touch session_verbs.rs's
    // own separate dispatch of admission-free real starts.
    if write.is_ok() {
        let is_not_found = matches!(
            *slot.lock().expect("outcome slot poisoned"),
            Some(StepOutcome::NotFound)
        );
        if is_not_found && crate::api::session_verbs::lane_env_exists(&key) {
            let (ok, msg) = crate::api::session_verbs::start_session_as("api-start", &state, &key, "", false).await;
            return if ok {
                (
                    StatusCode::ACCEPTED,
                    Json(json!({ "ok": true, "message": msg, "worker_id": key })),
                )
                    .into_response()
            } else {
                err(
                    StatusCode::CONFLICT,
                    json!({ "ok": false, "error": msg, "worker_id": key }),
                )
            };
        }
    }
    step_response(write, slot, &key, StatusCode::ACCEPTED)
}

/// Record a stop or a start in `session_events`, keyed by the lane name.
///
/// WHY: `WorkerState::Stopped` carries no reason, so this row IS the reason.
/// Both stop paths (`amux stop` for a fleet lane, `POST /api/workers/{id}/stop`
/// for a durable worker) write `session.stopped` with source `api-stop`, and
/// `board_drive::owner_stopped` — the predicate the board drive and the
/// bootstrap `todo_owner_autostart` sweep both consult — reads exactly that.
/// A start writes `session.started`, which clears the hold; without it a lane
/// the owner resumed would stay "owner stopped" forever.
///
/// `ts` is epoch seconds (REAL), the unit `owner_stopped` compares.
fn record_owner_lifecycle(
    conn: &rusqlite::Connection,
    lane: &str,
    etype: &str,
    source: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO session_events (ts, session, type, data, source) \
         VALUES (?1, ?2, ?3, NULL, ?4)",
        rusqlite::params![crate::config::now_f64(), lane, etype, source],
    )
}

/// POST /api/workers/{id}/stop — worker -> Stopped; the live session row (if
/// any) is ended as Killed. Stopping a stopped worker is an honest no-op.
/// Stop types `/exit` and waits for the shell before it records the stop, so a
/// dropped request must not end between the two (`run_to_completion`).
pub async fn stop_worker(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Response {
    // Only the owner or the worker itself may stop a worker
    // (`session_verbs::worker_stop_refusal`, Ethan 2026-12-10).
    let display = state
        .store
        .read()
        .ok()
        .and_then(|conn| queries::get_worker(&conn, &key).ok().flatten())
        .map(|row| row.display_name);
    if let Some(refusal) =
        super::session_verbs::worker_stop_refusal(&state, &headers, &key, display.as_deref())
    {
        return refusal;
    }
    stop_worker_ungated(state, key).await
}

/// The stop itself, for server-internal callers (pause) that already decided.
async fn stop_worker_ungated(state: AppState, key: String) -> Response {
    let target = key.clone();
    crate::db::interactions::run_to_completion("stop", &target, stop_worker_inner(state, key)).await
}

async fn stop_worker_inner(state: AppState, key: String) -> Response {
    let slot: Arc<Mutex<Option<StepOutcome>>> = Arc::new(Mutex::new(None));
    let slot_w = slot.clone();
    let key_w = key.clone();
    let write = state
        .store
        .write_async(move |conn| {
            let Some(row) = queries::get_worker(conn, &key_w)? else {
                return finish(&slot_w, StepOutcome::NotFound, no_write());
            };
            let live = queries::live_session_for(conn, &row.id)?;
            if matches!(row.state, WorkerState::Stopped) && live.is_none() {
                return finish(
                    &slot_w,
                    StepOutcome::Noop {
                        body: json!({ "applied": false, "state": "stopped", "worker_id": row.id }),
                    },
                    no_write(),
                );
            }
            let now_s = chrono::Utc::now().to_rfc3339();
            let mut events = Vec::new();
            if let Some(ses) = live {
                queries::end_session(conn, &ses.id, &ExitReason::Killed, &now_s)?;
                events.push(ev(EntityType::Session, &ses.id, MutationKind::Updated));
            }
            if !matches!(row.state, WorkerState::Stopped) {
                queries::update_worker_state(conn, &row.id, &WorkerState::Stopped, &now_s)?;
                let mut after = row.clone();
                after.state = WorkerState::Stopped;
                after.updated_at = now_s.clone();
                events.push(ev_worker(
                    &after,
                    MutationKind::StatusChanged {
                        from: state_tag(&row.state),
                        to: "stopped".into(),
                    },
                ));
            }
            // THE REASON, in the one place every reader of it already looks. A
            // stop recorded here used to leave no trace, so the bootstrap
            // `todo_owner_autostart` sweep could not tell it from a crash and
            // restarted the worker on its next tick (review on #391). Written in
            // the same transaction as the state change: a stop that cannot be
            // explained is worse than no stop at all.
            record_owner_lifecycle(conn, &row.display_name, "session.stopped", "api-stop")?;
            finish(
                &slot_w,
                StepOutcome::Applied {
                    body: json!({ "applied": true, "state": "stopped", "worker_id": row.id }),
                },
                WriteOutcome {
                    applied: true,
                    events,
                },
            )
        })
        .await;
    // Same fallback shape as start_worker/peek_worker (AF-298): a store miss
    // that names a real fleet lane delegates to the dispatcher's own stop
    // rather than 404ing. No admission gate applies to stopping (that only
    // governs starting MORE load), so this is the caller's own request to
    // stop a NAMED lane -- the same thing `amux stop <lane>` already does
    // through a different path.
    if write.is_ok() {
        let is_not_found = matches!(
            *slot.lock().expect("outcome slot poisoned"),
            Some(StepOutcome::NotFound)
        );
        if is_not_found && crate::api::session_verbs::lane_env_exists(&key) {
            return match crate::api::session_verbs::stop_for_pause(&state, &key).await {
                Ok(()) => (
                    StatusCode::OK,
                    Json(json!({ "applied": true, "state": "stopped", "worker_id": key })),
                )
                    .into_response(),
                Err(e) => err(
                    StatusCode::BAD_GATEWAY,
                    json!({ "error": format!("stop failed: {e}"), "worker_id": key }),
                ),
            };
        }
    }
    step_response(write, slot, &key, StatusCode::OK)
}

/// DELETE /api/workers/{id} — soft delete, only from Stopped (a running
/// worker must be stopped first; 409 otherwise). The row survives for the
/// audit/session history hanging off it; it just stops resolving.
pub async fn delete_worker(state: State<AppState>, key: Path<String>) -> Response {
    let out = delete_worker_inner(state, key).await;
    crate::api::sessions_legacy::invalidate_sessions_cache();
    out
}

async fn delete_worker_inner(State(state): State<AppState>, Path(key): Path<String>) -> Response {
    let slot: Arc<Mutex<Option<StepOutcome>>> = Arc::new(Mutex::new(None));
    let slot_w = slot.clone();
    let key_w = key.clone();
    let hook: Arc<Mutex<Option<(String, String, String)>>> = Arc::new(Mutex::new(None));
    let hook_w = hook.clone();
    let write = state
        .store
        .write_async(move |conn| {
            let Some(row) = queries::get_worker(conn, &key_w)? else {
                return finish(&slot_w, StepOutcome::NotFound, no_write());
            };
            if !matches!(row.state, WorkerState::Stopped) {
                return finish(
                    &slot_w,
                    StepOutcome::Refused {
                        error: "worker is not stopped; stop it before deleting",
                        state: state_tag(&row.state),
                    },
                    no_write(),
                );
            }
            let now_s = chrono::Utc::now().to_rfc3339();
            let n = queries::soft_delete_worker(conn, &row.id, &now_s)?;
            if n == 0 {
                return finish(&slot_w, StepOutcome::NotFound, no_write());
            }
            let mut after = row.clone();
            after.lifecycle = WorkerLifecycle::Deleted;
            after.deleted_at = Some(now_s.clone());
            after.updated_at = now_s.clone();
            *hook_w.lock().unwrap_or_else(|p| p.into_inner()) = Some((row.display_name.clone(), row.cwd.clone(), now_s));
            finish(
                &slot_w,
                StepOutcome::Applied {
                    body: json!({ "deleted": true, "id": row.id }),
                },
                WriteOutcome {
                    applied: true,
                    events: vec![ev_worker(&after, MutationKind::Deleted)],
                },
            )
        })
        .await;
    // The `worker.deleted` hook (api/worker_deleted.rs). This path leaves the
    // folder alone, so reading git after the write still sees it as it was.
    let deleted = if write.is_ok() { hook.lock().unwrap_or_else(|p| p.into_inner()).take() } else { None };
    if let Some((name, cwd, at)) = deleted {
        use crate::api::worker_deleted as wd;
        let git = wd::probe(&cwd).await;
        let data = wd::event_data(&name, "workers", &at, &cwd, &git, &wd::AmuxReclaim::default());
        wd::emit(&state, &name, data).await;
    }
    step_response(write, slot, &key, StatusCode::OK)
}

fn step_response(
    write: anyhow::Result<crate::db::WriteReply>,
    slot: Arc<Mutex<Option<StepOutcome>>>,
    key: &str,
    applied_status: StatusCode,
) -> Response {
    let reply = match write {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let outcome = slot.lock().expect("outcome slot poisoned").take();
    match outcome {
        None => internal("mutation produced no outcome"),
        Some(StepOutcome::NotFound) => not_found(key),
        Some(StepOutcome::Refused { error, state }) => err(
            StatusCode::CONFLICT,
            json!({ "error": error, "state": state }),
        ),
        Some(StepOutcome::Noop { body }) => (StatusCode::OK, Json(body)).into_response(),
        Some(StepOutcome::Applied { mut body }) => {
            body["rev"] = json!(reply.rev.0);
            (applied_status, Json(body)).into_response()
        }
    }
}

// ---- lifecycle transitions ------------------------------------------------

/// Expired legacy/fan-out workers are represented by `sessions/<name>.env.reaped`,
/// not by a worker-table lifecycle row. Restore that receipt back to the normal
/// env filename before routing through the same pause/resume/archive verbs used
/// by visible workers. Resume restores as paused so the existing resume path
/// clears the flag and starts the worker; if startup fails, it remains a visible
/// paused worker that can be retried or archived.
fn restore_retired_legacy_for_resume(name: &str) -> anyhow::Result<bool> {
    use crate::api::session_verbs as fleet;
    anyhow::ensure!(fleet::valid_session_name(name), "invalid session name");
    let active = fleet::env_path(name);
    if active.exists() {
        return Ok(false);
    }
    let retired = active.with_extension("env.reaped");
    if !retired.exists() {
        return Ok(false);
    }
    if let Some(parent) = active.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(&retired, &active)?;
    let mut cfg = fleet::EnvFile::load(&active);
    cfg.remove("CC_ARCHIVED");
    cfg.set("CC_PAUSED", "1");
    cfg.write(&active)?;
    crate::api::sessions_legacy::invalidate_sessions_cache();
    tracing::info!(
        session = name,
        mode = "resume",
        verdict = "expired_worker_restored",
        measured = true,
        n_considered = 1,
        "restored retired worker env so normal lifecycle controls can operate"
    );
    Ok(true)
}

/// Serialize lifecycle transitions by resolved worker name, including typed
/// bootstrap, so an in-flight spawn cannot complete after Pause acknowledges.
pub(crate) fn lifecycle_lock(name: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        std::sync::OnceLock::new();
    LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap()
        .entry(name.to_owned())
        .or_default()
        .clone()
}

// Pause stops the process tree and resume starts it; neither may end halfway
// because the client left (`run_to_completion`).
/// `?schedules=hold` holds the worker's enabled schedules until resume;
/// `keep` (the default) leaves them running (#574).
#[derive(Debug, Default, Deserialize)]
pub struct PauseParams {
    #[serde(default)]
    schedules: Option<String>,
}

pub async fn pause_worker(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Query(params): Query<PauseParams>,
) -> Response {
    let hold = match params.schedules.as_deref().map(str::trim) {
        None | Some("") | Some("keep") => false,
        Some("hold") => true,
        Some(other) => {
            return err(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("schedules must be hold or keep, not '{other}'")}),
            )
        }
    };
    // A pause stops the worker, so the same rule as stop: the owner or the
    // worker itself (`session_verbs::worker_stop_refusal`, Ethan 2026-12-10).
    let display = state
        .store
        .read()
        .ok()
        .and_then(|conn| queries::get_worker(&conn, &key).ok().flatten())
        .map(|row| row.display_name);
    if let Some(refusal) =
        super::session_verbs::worker_stop_refusal(&state, &headers, &key, display.as_deref())
    {
        return refusal;
    }
    let target = key.clone();
    crate::db::interactions::run_to_completion("pause", &target, change_pause(state, key, true, None, hold)).await
}

/// The pause itself, for the server's own goal keeper (a timed backoff that
/// resumes on its own). Never reachable by a worker's request.
pub(crate) async fn pause_worker_internal(state: AppState, key: String) -> Response {
    let target = key.clone();
    crate::db::interactions::run_to_completion("pause", &target, change_pause(state, key, true, None, false)).await
}

/// `POST /api/workers/{id}/resume`. Resume starts the worker, so on a host out
/// of memory it says so and leaves the worker as it was; `?force=1` goes ahead.
pub async fn resume_worker_route(
    State(state): State<AppState>,
    admission: Option<Extension<AdmissionOverride>>,
    Path(key): Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    if q.get("force").is_some_and(|v| v == "1") {
        return resume_worker(State(state), Some(Extension(AdmissionOverride(Admission::Allow))), Path(key)).await;
    }
    // Any worker that is not running, not only a paused one: Resume starts an
    // expired worker too.
    if admission.is_none() && !crate::api::session_verbs::is_running(&key).await {
        if let Some(refusal) = super::idle_workers::memory_refusal(&state, &key).await {
            return refusal;
        }
    }
    resume_worker(State(state), admission, Path(key)).await
}

pub async fn resume_worker(
    State(state): State<AppState>,
    admission: Option<Extension<AdmissionOverride>>,
    Path(key): Path<String>,
) -> Response {
    let target = key.clone();
    crate::db::interactions::run_to_completion("resume", &target, change_pause(state, key, false, admission, false)).await
}

/// What a pause or resume does with the worker's schedules (#574). A pause
/// lists the worker's enabled schedules and holds them when asked; a resume
/// turns back on the ones a pause held. The answer carries both, so the
/// caller sees what keeps running while the worker is paused.
async fn pause_schedules(state: &AppState, name: &str, paused: bool, hold: bool) -> Value {
    use crate::runtime_jobs::schedule_lifecycle as sl;
    let n = name.to_string();
    let slot = Arc::new(Mutex::new(json!({})));
    let slot_w = slot.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let listed = if paused { sl::enabled_schedules_of(conn, &n)? } else { vec![] };
            let changed = if !paused {
                sl::release_after_resume(conn, &n, "api-resume")?
            } else if hold {
                sl::hold_for_pause(conn, &n, "api-pause")?
            } else {
                vec![]
            };
            let events = changed
                .iter()
                .map(|(id, _)| PendingEvent {
                    entity_type: EntityType::Schedule,
                    entity_id: id.clone(),
                    mutation: MutationKind::Updated,
                    payload: None,
                })
                .collect::<Vec<_>>();
            let ids = |rows: &[(String, String)]| rows.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
            *slot_w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = if paused {
                json!({
                    "schedules": listed.iter().map(|(id, title, kind)| json!({"id": id, "title": title, "kind": kind})).collect::<Vec<_>>(),
                    "schedules_action": if hold { "held" } else { "kept" },
                    "schedules_held": ids(&changed[..]),
                })
            } else {
                json!({"schedules_released": ids(&changed[..])})
            };
            Ok(WriteOutcome { applied: !events.is_empty(), events })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(session = name, paused, hold, error = %e, verdict = "pause_schedules_failed",
            measured = false, n_considered = 0, "could not read or change the worker's schedules on pause or resume");
        return json!({"schedules_error": e.to_string()});
    }
    let out = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if paused && !hold {
        let n = out["schedules"].as_array().map_or(0, Vec::len);
        if n > 0 {
            tracing::info!(session = name, kept = n, verdict = "schedules_kept_on_pause", measured = true, n_considered = n,
                "worker paused with its schedules kept running; what they send peers is refused while it is paused");
        }
    }
    out
}

/// `admission` only matters on Resume, which starts the worker through
/// `start_worker` and must see the same verdict the router was built with.
async fn change_pause(
    state: AppState,
    key: String,
    paused: bool,
    admission: Option<Extension<AdmissionOverride>>,
    hold_schedules: bool,
) -> Response {
    use crate::api::session_verbs as fleet;
    let name = match resolve_key(&state, key.clone()).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    // Taken before the lock, so a request that waits knows what came after it.
    let ticket = Ticket::arrive(&name, crate::db::interactions::current_id().as_deref(), paused);
    crate::api::sessions_legacy::invalidate_sessions_cache();
    let lock = lifecycle_lock(&name);
    let _guard = lock.lock().await;
    let turn = ticket.turn();
    if turn != Turn::Act {
        let superseded = turn == Turn::Superseded;
        tracing::info!(session = name, paused, superseded, measured = true, n_considered = 1,
            verdict = "lifecycle_request_stood_aside",
            "a newer pause or resume for this worker came in while this one waited; it did nothing");
        let newest_pauses = paused != superseded;
        return (
            StatusCode::ACCEPTED,
            Json(json!({
                "applied": false, "name": name, "superseded": superseded,
                "lifecycle": if newest_pauses { "paused" } else { "active" },
            })),
        )
            .into_response();
    }
    if !paused {
        if let Err(error) = restore_retired_legacy_for_resume(&name) {
            return err(
                StatusCode::CONFLICT,
                json!({"error": error.to_string(), "state": "expired"}),
            );
        }
    }
    let row = match state
        .store
        .read()
        .and_then(|conn| Ok(queries::get_worker(&conn, &key)?))
    {
        Ok(row) => row,
        Err(e) => return internal(e),
    };
    let legacy = fleet::lane_env_exists(&name);
    if row.is_none() && !legacy {
        return not_found(&key);
    }
    let cfg = fleet::parse_env(&name);
    let current = row.as_ref().map(|r| r.lifecycle).unwrap_or_else(|| {
        if cfg.get("CC_ARCHIVED") == Some("1") {
            WorkerLifecycle::Archived
        } else if cfg.get("CC_PAUSED") == Some("1") {
            WorkerLifecycle::Paused
        } else {
            WorkerLifecycle::Active
        }
    });
    if !matches!(current, WorkerLifecycle::Active | WorkerLifecycle::Paused)
        || cfg.get("CC_ARCHIVED") == Some("1")
    {
        return err(
            StatusCode::CONFLICT,
            json!({"error":"restore the worker before pausing or resuming", "state":current.as_str()}),
        );
    }
    let target = if paused {
        WorkerLifecycle::Paused
    } else {
        WorkerLifecycle::Active
    };
    // A repeated Resume is a no-op, not a request to restart a manually stopped worker.
    if !paused && current == target && cfg.get("CC_PAUSED") != Some("1") {
        return (
            StatusCode::OK,
            Json(json!({"applied":false,"lifecycle":"active","name":name})),
        )
            .into_response();
    }
    if !paused {
        fleet::record_wake(&state, &name, "api-resume").await;
    }
    if let Some(row) = &row {
        let response = lifecycle_transition(
            state.clone(),
            row.id.clone(),
            &[WorkerLifecycle::Active, WorkerLifecycle::Paused],
            target,
            if paused { "pause" } else { "resume" },
        )
        .await;
        if !response.status().is_success() {
            return response;
        }
    }
    let mut schedules = json!({});
    let outcome: anyhow::Result<Value> = async {
        fleet::set_legacy_paused(&name, paused)?;
        schedules = pause_schedules(&state, &name, paused, hold_schedules).await;
        if let (Some(row), Some(protocol)) = (&row, crate::opencode::process_protocol()) {
            let worker = WorkerId::parse(&row.id)?;
            let result = if paused {
                protocol.pause(&worker).await
            } else {
                protocol.resume(&worker).await
            };
            if !matches!(result, Err(crate::opencode::ProtocolError::NoSession(_))) {
                result?;
            }
        }
        if !paused {
            // Resume with a lost conversation ref (#73): the next turn
            // starts a fresh provider conversation, so queue one bounded
            // memory re-supply. Best-effort and idempotent. A failure here
            // must not fail the resume itself, and a live conversation
            // needs nothing.
            if let Some(row) = &row {
                if let Ok(worker) = WorkerId::parse(&row.id) {
                    let worker_id = worker.clone();
                    if let Err(e) = state.store.write_async(move |conn| {
                        let enqueued = if crate::orchestrator::memory_resupply::has_conversation_ref(conn, &worker_id) {
                            false
                        } else {
                            crate::orchestrator::memory_resupply::enqueue_resupply(
                                conn,
                                &worker_id,
                                amux_core::protocol::MemoryResupplyReason::Resume,
                                chrono::Utc::now(),
                            )?
                        };
                        Ok(WriteOutcome { applied: enqueued, events: vec![] })
                    }).await {
                        tracing::warn!(target: "amux::memory_resupply", worker = %row.id, error = %e,
                            measured = false, n_considered = 1, verdict = "memory_resupply_enqueue_failed",
                            "resume memory re-supply enqueue failed; resume continues without it");
                    }
                }
            }
        }
        if legacy {
            if paused {
                fleet::stop_for_pause(&state, &name).await?;
                Ok(json!({"running":false,"session":"stopped"}))
            } else {
                let (ok, detail) = fleet::start_session_as("api-resume", &state, &name, "", false).await;
                anyhow::ensure!(ok, "{detail}");
                Ok(json!({"running":true,"session":"started"}))
            }
        } else if paused {
            let row = row.as_ref().unwrap();
            // End the durable session first so bootstrap cannot re-adopt it.
            let response = stop_worker_ungated(state.clone(), row.id.clone()).await;
            anyhow::ensure!(
                response.status().is_success(),
                "could not end worker session"
            );
            let has_session = state.store.read()?.query_row(
                "SELECT EXISTS(SELECT 1 FROM _amux_sessions WHERE worker_id=?1)",
                [&row.id],
                |r| r.get::<_, bool>(0),
            )?;
            if !has_session {
                return Ok(json!({"running":false,"session":"stopped"}));
            }
            let backend = crate::backend::process_backend(&row.backend).ok_or_else(|| {
                anyhow::anyhow!(
                    "backend '{}' is unavailable; shutdown cannot be verified",
                    row.backend
                )
            })?;
            let process = crate::backend::ProcessRef {
                backend_ref: backend_ref(&WorkerId::parse(&row.id)?),
                pid: None,
            };
            backend.terminate(&process).await?;
            anyhow::ensure!(
                !matches!(
                    backend.status(&process).await?,
                    crate::backend::BackendStatus::Running
                ),
                "worker is still running after pause"
            );
            Ok(json!({"running":false,"session":"stopped"}))
        } else {
            let response = start_worker(State(state.clone()), admission, Path(key.clone())).await;
            if !response.status().is_success() {
                let bytes = axum::body::to_bytes(response.into_body(), 65536).await?;
                let body: Value = serde_json::from_slice(&bytes)?;
                anyhow::bail!(
                    "{}",
                    body["error"].as_str().unwrap_or("worker start was refused")
                );
            }
            Ok(json!({"session":"starting"}))
        }
    }
    .await;
    crate::api::sessions_legacy::invalidate_sessions_cache();
    match outcome {
        Ok(mut body) => {
            if let (Some(body), Some(extra)) = (body.as_object_mut(), schedules.as_object()) {
                body.extend(extra.clone());
            }
            body["applied"] = json!(current != target);
            body["lifecycle"] = json!(target.as_str());
            body["name"] = json!(name);
            tracing::info!(
                session = name,
                lifecycle = target.as_str(),
                verdict = "worker_lifecycle_applied",
                "worker lifecycle and runtime transition completed"
            );
            (
                if body["session"] == "starting" {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::OK
                },
                Json(body),
            )
                .into_response()
        }
        Err(e) => {
            // Fail closed: a failed Resume stays paused and can be retried.
            if !paused {
                if let Some(row) = &row {
                    let _ = lifecycle_transition(
                        state.clone(),
                        row.id.clone(),
                        &[WorkerLifecycle::Active, WorkerLifecycle::Paused],
                        WorkerLifecycle::Paused,
                        "resume_failed",
                    )
                    .await;
                    if let Some(protocol) = crate::opencode::process_protocol() {
                        if let Ok(worker) = WorkerId::parse(&row.id) {
                            if let Err(rollback) = protocol.pause(&worker).await {
                                if !matches!(rollback, crate::opencode::ProtocolError::NoSession(_))
                                {
                                    tracing::error!(session = name, %rollback, "worker_protocol_rollback_failed");
                                }
                            }
                        }
                    }
                }
                if let Err(rollback) = fleet::set_legacy_paused(&name, true) {
                    tracing::error!(session = name, %rollback, "worker_lifecycle_rollback_failed");
                }
                // A start that timed out may still come up a moment later (its
                // receipt outran the deadline on a loaded host). Left running, it
                // works behind CC_PAUSED=1 and every peer send it makes is refused
                // as paused (backend, 2026-12-02, 38 minutes). Stop it, so a
                // failed resume leaves a paused lane with no process.
                if legacy {
                    match fleet::stop_for_pause(&state, &name).await {
                        Ok(()) => tracing::info!(session = name, measured = true, n_considered = 1,
                            verdict = "resume_rollback_stopped", "a failed resume's half-started session was stopped; the lane stays paused"),
                        Err(stop) => tracing::error!(session = name, %stop, measured = true, n_considered = 1,
                            verdict = "resume_rollback_stop_failed", "a failed resume's session could not be stopped; it may run while the lane reads paused"),
                    }
                }
            }
            tracing::warn!(session = name, %e, paused, verdict = "worker_lifecycle_failed", "worker lifecycle transition failed; completion was not acknowledged");
            err(
                StatusCode::BAD_GATEWAY,
                json!({"error":e.to_string(),"applied":false,"name":name}),
            )
        }
    }
}

/// Shared lifecycle transition logic.
async fn lifecycle_transition(
    state: AppState,
    key: String,
    from: &[WorkerLifecycle],
    to: WorkerLifecycle,
    verb: &'static str,
) -> Response {
    let slot: Arc<Mutex<Option<StepOutcome>>> = Arc::new(Mutex::new(None));
    let slot_w = slot.clone();
    let key_w = key.clone();
    let from_owned: Vec<WorkerLifecycle> = from.to_vec();
    let write = state
        .store
        .write_async(move |conn| {
            let Some(row) = queries::get_worker(conn, &key_w)? else {
                return finish(&slot_w, StepOutcome::NotFound, no_write());
            };
            if !from_owned.contains(&row.lifecycle) {
                return finish(
                    &slot_w,
                    StepOutcome::Refused {
                        error: "lifecycle transition not permitted from current state",
                        state: row.lifecycle.as_str().to_string(),
                    },
                    no_write(),
                );
            }
            if row.lifecycle == to {
                return finish(
                    &slot_w,
                    StepOutcome::Noop {
                        body: json!({
                            "applied": false,
                            "lifecycle": to.as_str(),
                            "worker_id": row.id,
                        }),
                    },
                    no_write(),
                );
            }
            let now_s = chrono::Utc::now().to_rfc3339();
            let n = queries::update_worker_lifecycle(conn, &row.id, &from_owned, to, &now_s)?;
            if n == 0 {
                return finish(
                    &slot_w,
                    StepOutcome::Refused {
                        error: "lifecycle transition failed (concurrent change)",
                        state: row.lifecycle.as_str().to_string(),
                    },
                    no_write(),
                );
            }
            let mut after = row.clone();
            after.lifecycle = to;
            after.updated_at = now_s;
            if to == WorkerLifecycle::Deleted {
                after.deleted_at = Some(after.updated_at.clone());
            }
            finish(
                &slot_w,
                StepOutcome::Applied {
                    body: json!({
                        "applied": true,
                        "lifecycle": to.as_str(),
                        "worker_id": after.id,
                        "verb": verb,
                    }),
                },
                WriteOutcome {
                    applied: true,
                    events: vec![ev_worker(&after, MutationKind::Updated)],
                },
            )
        })
        .await;
    step_response(write, slot, &key, StatusCode::OK)
}

// ---- GET /api/workers/{id}/peek -----------------------------------------

#[derive(Deserialize)]
pub struct PeekParams {
    /// Terminal lines to capture (herdr `pane read --lines`, tmux
    /// `capture-pane` history depth). Clamped to 1..=2000.
    #[serde(default)]
    pub lines: Option<u32>,
}

/// GET /api/workers/{id}/peek?lines=N — recent terminal output of the
/// worker's live session, read through the session's own backend (herdr
/// pane read / tmux capture-pane). Was a 501 (AMUX-2613 gap 4: the API
/// layer had no backend handle); now answers from
/// `backend::process_backend`, with every non-answer NAMED rather than
/// shaped like empty output — the Python peek's viewport bug taught us
/// that "no output" and "could not look" must be distinguishable.
///
/// This is a DIAGNOSTIC view, not the control plane (D1): worker state
/// comes from the structured protocol; peek is for the human who wants to
/// see the terminal.
pub async fn peek_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    Query(p): Query<PeekParams>,
) -> Response {
    let store = state.store.clone();
    let k = key.clone();
    let joined = crate::db::interactions::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        let Some(row) = queries::get_worker(&conn, &k)? else {
            return Ok(None);
        };
        let live = queries::live_session_for(&conn, &row.id)?;
        Ok(Some((row, live)))
    })
    .await;
    let (row, live) = match joined {
        Ok(Ok(Some(v))) => v,
        // A STORE MISS IS NOT A MISSING WORKER (AF-298). The fleet is ~50
        // env-file-plus-tmux lanes and exactly one of them is a row in this
        // table, so returning not_found here answered 404 for essentially every
        // lane anyone asked about. `send_worker` never had the problem: it falls
        // back to the key and lets the fleet substrate answer by name. Same
        // fallback, same landing spot — the substrate's own existence gate then
        // reports a genuine miss under the name the caller used.
        Ok(Ok(None)) => {
            // ONLY for a name that IS a fleet lane. Delegating on every store
            // miss turned "unknown worker" into whatever the substrate says for
            // a name it also does not have, and in this crate's own test that
            // was a 200 — a clean 404 becoming a plausible answer, which is the
            // failure this surface exists to prevent. The existence gate is the
            // lane's env file, the same artifact `lane_groups` and
            // `scope_env_layers` treat as the definition of a lane.
            if !crate::api::session_verbs::lane_env_exists(&key) {
                return not_found(&key);
            }
            let qs = vec![("lines".to_string(), p.lines.unwrap_or(80).to_string())];
            return crate::api::session_verbs::peek_verb(&state, &key, &qs).await;
        }
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e),
    };
    let Some(ses) = live else {
        // No live session: there is no terminal to read. 409, not an empty
        // 200 — absence of a session and absence of output are different
        // facts.
        return err(
            StatusCode::CONFLICT,
            json!({
                "error": "worker has no live session to peek",
                "worker_id": row.id,
                "state": state_tag(&row.state),
            }),
        );
    };
    let Some(backend) = crate::backend::process_backend(&ses.backend) else {
        // Published-but-absent vs never-published both mean "this process
        // cannot look", but the remedy differs — name which one it is.
        let detail = if crate::backend::process_backends_published() {
            format!(
                "backend '{}' is not available on this server \
                 (herdr requires AMUX_HERDR_SESSION)",
                ses.backend
            )
        } else {
            "terminal backends are not initialized in this process".to_string()
        };
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": detail, "worker_id": row.id, "backend": ses.backend }),
        );
    };
    let lines = p.lines.unwrap_or(200).clamp(1, 2000);
    let proc = crate::backend::ProcessRef {
        backend_ref: ses.backend_ref.clone(),
        pid: ses.pid.map(|p| p as u32),
    };
    match backend.capture(&proc, lines).await {
        Ok(output) => Json(json!({
            "worker_id": row.id,
            "session_id": ses.id,
            "backend": ses.backend,
            "backend_ref": ses.backend_ref,
            "lines_requested": lines,
            "output": output,
            "captured_at": chrono::Utc::now().to_rfc3339(),
        }))
        .into_response(),
        Err(crate::backend::BackendError::NotFound(what)) => err(
            // The store says live, the backend says gone — surface the
            // DISAGREEMENT (ethos rule 4), never an empty capture. With
            // herdr this is also the shape of a finished process (its
            // GAP-EXIT-CODE: exited panes are reaped, unobservably).
            StatusCode::CONFLICT,
            json!({
                "error": "session is recorded live but its backend process was not found",
                "worker_id": row.id,
                "session_id": ses.id,
                "backend": ses.backend,
                "backend_ref": ses.backend_ref,
                "backend_says": format!("not found: {what}"),
            }),
        ),
        Err(e) => err(
            StatusCode::BAD_GATEWAY,
            json!({
                "error": format!("terminal capture failed: {e}"),
                "worker_id": row.id,
                "backend": ses.backend,
                "backend_ref": ses.backend_ref,
            }),
        ),
    }
}

/// `POST /api/workers/{id}/send` — deliver a prompt to a worker.
///
/// WHAT THIS ADDS over the catch-all it takes precedence over: the target is
/// resolved through the store ONCE, so an id or a name alias reaches the same
/// worker a display name does, and a rename between resolution and delivery
/// cannot land the text in a different lane than the one that was addressed.
///
/// WHAT THIS DELIBERATELY DOES NOT DO: implement `send`. It hands off to
/// `session_verbs::send_verb`, which is the one implementation — origin
/// stamping (AMUX-1768), cross-group scoping, msg_id idempotency, board
/// capture and the submitted/queued verdict all stay there. A second
/// implementation of send is how two callers end up disagreeing about whether
/// a message was delivered.
///
/// A key the store does not know is NOT a 404 here. The catch-all this route
/// displaces serves every session name, store-backed or not, and `amux send`
/// posts to this path for all of them; 404-ing the ones without a worker row
/// would take delivery away from sessions that have it today. Unknown keys are
/// passed through as session names, and `send_verb`'s existence gate answers
/// for them exactly as the dispatcher would have.
pub async fn send_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    headers: axum::http::HeaderMap,
    body_bytes: axum::body::Bytes,
) -> Response {
    let store = state.store.clone();
    let k = key.clone();
    let joined = crate::db::interactions::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        Ok(queries::get_worker(&conn, &k)?)
    })
    .await;
    let resolved = match joined {
        Ok(Ok(Some(row))) if !row.display_name.is_empty() => row.display_name,
        // A row with no display name has no env file to address either, so
        // there is nothing better to try than the key the caller used; the
        // existence gate then reports the miss under the name they asked for.
        Ok(Ok(_)) => key,
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e),
    };
    // A renamed worker's old name reaches the worker it became, as it does on
    // /api/sessions/<old>/send (session_verbs::dispatch).
    let followed = crate::api::session_verbs::renamed_target(&state, &resolved).await;
    let resolved = match followed.clone() {
        Some(current) => {
            tracing::info!(old = %resolved, new = %current, action = "send",
                measured = true, n_considered = 1, verdict = "renamed_name_followed",
                "a send to a renamed worker's old name was delivered to the worker it became");
            current
        }
        None => resolved,
    };
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    let mut resp = crate::api::session_verbs::send_verb(&state, &resolved, &headers, &body).await;
    if let Some(v) = followed.and_then(|n| axum::http::HeaderValue::from_str(&n).ok()) {
        resp.headers_mut().insert("x-amux-renamed-to", v);
    }
    resp
}

/// Resolve a `/api/workers/{id}` path key to the session name the fleet verbs
/// address, so a worker ID and its display name reach the same worker.
///
/// Factored out because every promoted verb needs it identically, and five
/// copies of a resolution rule is five places for the id/name split to be
/// fixed in only four of them.
async fn resolve_key(state: &AppState, key: String) -> Result<String, Response> {
    let store = state.store.clone();
    let k = key.clone();
    let joined = crate::db::interactions::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        Ok(queries::get_worker(&conn, &k)?)
    })
    .await;
    match joined {
        Ok(Ok(Some(row))) if crate::api::worker_control::name_leaves_its_folder(&row.display_name) && {
            tracing::warn!(key = ?row.display_name, verdict = "worker_name_is_a_path", measured = true, n_considered = 1,
                "a stored worker name that is a path was refused");
            true
        } => Err(err(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid session name", "code": "invalid_worker_name", "why": "this worker's stored name is a path; rename it from the dashboard"}),
        )),
        Ok(Ok(Some(row))) if !row.display_name.is_empty() => Ok(row.display_name),
        // A row with no display name has no env file to address either, so the
        // key the caller used is the best remaining handle; the verb's own
        // existence gate then reports the miss under the name they asked for.
        Ok(Ok(_)) => Ok(key),
        Ok(Err(e)) => Err(internal(e)),
        Err(e) => Err(internal(e)),
    }
}

/// `GET|POST /api/workers/{id}/instructions` — the worker's standing
/// instructions, read and written.
pub async fn instructions_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    method: axum::http::Method,
    headers: HeaderMap,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
        return crate::api::session_verbs::instructions_get_verb(&name);
    }
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    if let Some(r) = crate::api::session_verbs::context_write_refused(&headers, "worker", &name, "instructions") {
        return r;
    }
    crate::api::session_verbs::instructions_post_verb(&state, &name, &body).await
}

/// `GET|POST /api/workers/{id}/memory` — the worker's memory file.
///
/// NOT the same thing as the `memory` SCOPE capability, which is about which
/// level a value comes from. This is the file's content.
pub async fn memory_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    method: axum::http::Method,
    headers: HeaderMap,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
        return crate::api::session_verbs::memory_get_verb(&name);
    }
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    if let Some(r) = crate::api::session_verbs::context_write_refused(&headers, "worker", &name, "memory (worker scope)") {
        return r;
    }
    crate::api::session_verbs::memory_post_verb(&name, &body, &crate::api::session_verbs::memory_actor(&headers))
}

/// The read sub-verbs of the git group: `commits`, `commit-detail`, `diff`.
///
/// One handler for three routes because `git_get` already dispatches on the
/// sub-verb; the LAST path segment is passed through as that key. Routing them
/// explicitly rather than with a wildcard is the point (AF-291) — the table has
/// to be able to say which sub-verbs exist.
pub async fn git_sub_read(
    State(state): State<AppState>,
    Path(key): Path<String>,
    uri: axum::http::Uri,
    axum::extract::RawQuery(q): axum::extract::RawQuery,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    let sub = uri.path().rsplit('/').next().unwrap_or("").to_string();
    let qs = crate::api::fs::parse_qs(q.as_deref().unwrap_or(""));
    crate::api::session_verbs::git_get(&name, &sub, &qs).await
}

/// `POST /api/workers/{id}/git` — check out a branch in the worker's checkout.
pub async fn git_checkout_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::git_checkout_verb(&name, &body).await
}

/// `GET /api/workers/{id}/git/dirty`
pub async fn git_dirty_worker(State(state): State<AppState>, Path(key): Path<String>) -> Response {
    match resolve_key(&state, key).await {
        Ok(name) => crate::api::session_verbs::dirty_verb(&name).await,
        Err(r) => r,
    }
}

/// `POST /api/workers/{id}/git/push` — the grouped spelling of `git-push`.
pub async fn git_push_worker(State(state): State<AppState>, Path(key): Path<String>) -> Response {
    match resolve_key(&state, key).await {
        Ok(name) => crate::api::session_verbs::git_push_verb(&state, &name).await,
        Err(r) => r,
    }
}

/// `POST /api/workers/{id}/git/commit-report`
pub async fn git_commit_report_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::commit_report_verb(&state, &name, &body).await
}

/// `GET|POST|DELETE /api/workers/{id}/git/tracked-files`
pub async fn git_tracked_files_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    method: axum::http::Method,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
        return crate::api::session_verbs::tracked_files_verb(&name);
    }
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::tracked_files_mutate(&name, &method, &body)
}

/// `GET|PATCH /api/workers/{id}/git/commit-guard`
pub async fn git_commit_guard_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    method: axum::http::Method,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
        return crate::api::session_verbs::commit_guard_verb(&name);
    }
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::commit_guard_patch_verb(&name, &body)
}

/// `PATCH /api/workers/{id}/config` — edit the worker's env file.
///
/// PATCH-only because that is the whole verb: there is no `config` arm in
/// `get_dispatch`, so mounting a GET here would invent a read that does not
/// exist rather than promote one that does.
///
/// This does NOT displace the bare-PATCH alias on `/api/sessions/{name}`, which
/// routes an empty action to `config` and exists because a tags edit sent to the
/// resource once answered an unreadable 404. That alias lives on the sessions
/// route and is untouched by anything the workers surface does.
pub async fn config_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    headers: axum::http::HeaderMap,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    if let Some(refusal) = crate::api::session_verbs::membership_patch_refusal(&headers, body.get("tags").is_some() || body.get("tag_expires").is_some())
        .or_else(|| crate::api::session_verbs::reach_patch_refusal(&headers, &body)) { return refusal; }
    let body = crate::api::session_verbs::with_desc_writer(&body, &headers);
    crate::api::session_verbs::config_patch(&state, &name, &body).await
}

/// `ANY /api/workers/{id}/share` — the share family, whose method split is its
/// own (`share_handler` reads the method), so the router does not re-express it.
pub async fn share_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::share_handler(&state, &name, &method, &headers, &body).await
}

/// `GET|POST|DELETE /api/workers/{id}/steer` — the lane's steering queue.
///
/// Carries BOTH halves deliberately. The GET arm reads like an observability
/// endpoint on its own, and a promoted route that served only it would silently
/// drop the half that queues work — the verb the classification calls
/// load-bearing, since this is how board state reaches a lane at its turn
/// boundary. The method split is the verb's own, not re-decided here.
pub async fn steer_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(q): axum::extract::RawQuery,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
        let qs = crate::api::fs::parse_qs(q.as_deref().unwrap_or(""));
        return crate::api::session_verbs::steer_history_verb(&state, &name, &qs).await;
    }
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::steer_mutate(&state, &name, &method, &headers, &body).await
}

/// `POST /api/workers/{id}/report` — a session reporting its own state.
///
/// The headers are passed through deliberately: a self-report is the one write
/// in amux that is only ever legitimate from inside the session it describes,
/// and `report_post` enforces that from them. Promoting the route must not
/// become a way to post a report for somebody else.
pub async fn report_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    headers: axum::http::HeaderMap,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::report_post(&state, &name, &headers, &body).await
}

/// `POST /api/workers/{id}/wake`
pub async fn wake_worker(State(state): State<AppState>, Path(key): Path<String>) -> Response {
    match resolve_key(&state, key).await {
        Ok(name) => crate::api::session_verbs::wake_verb(&state, &name).await,
        Err(r) => r,
    }
}

/// `POST /api/workers/{id}/reset`
pub async fn reset_worker(State(state): State<AppState>, Path(key): Path<String>) -> Response {
    match resolve_key(&state, key).await {
        Ok(name) => crate::api::session_verbs::reset_verb(&state, &name).await,
        Err(r) => r,
    }
}

/// `POST /api/workers/{id}/clear`
pub async fn clear_worker(State(state): State<AppState>, Path(key): Path<String>) -> Response {
    match resolve_key(&state, key).await {
        Ok(name) => crate::api::session_verbs::clear_verb(&name).await,
        Err(r) => r,
    }
}

/// `POST /api/workers/{id}/resize`
pub async fn resize_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::resize_verb(&name, &body).await
}

/// `POST /api/workers/{id}/keys` — write keystrokes to the terminal. NOT
/// `send`, which delivers a prompt at a turn boundary; the classification keeps
/// both because the names have to say which is which.
pub async fn keys_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    body_bytes: axum::body::Bytes,
) -> Response {
    let name = match resolve_key(&state, key).await {
        Ok(n) => n,
        Err(r) => return r,
    };
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::keys_verb(&name, &body).await
}

/// `POST /api/workers/{id}/duplicate` — copy a worker's env file and register
/// the twin in the worker store, or roll the copy back if it cannot.
///
/// Resolves the path key through the store exactly as `send_worker` does, so
/// `/api/workers/{id}` accepts a worker id or its display name and the verb
/// addresses the same worker either spelling reaches.
pub async fn duplicate_worker(
    State(state): State<AppState>,
    Path(key): Path<String>,
    body_bytes: axum::body::Bytes,
) -> Response {
    let store = state.store.clone();
    let k = key.clone();
    let joined = crate::db::interactions::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        Ok(queries::get_worker(&conn, &k)?)
    })
    .await;
    let resolved = match joined {
        Ok(Ok(Some(row))) if !row.display_name.is_empty() => row.display_name,
        Ok(Ok(_)) => key,
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e),
    };
    let body = match crate::api::fs::parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    crate::api::session_verbs::duplicate_verb(&state, &resolved, &body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{router, AppState};
    use crate::db::Store;
    use axum::body::Body;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use tower::ServiceExt;

    fn app_with_token(token: Option<String>) -> (axum::Router, tempfile::TempDir) {
        app_admitting(token, Admission::Allow)
    }

    /// Every router in this module pins host admission, so no test here passes
    /// or fails with the memory state of the machine running it. The refusal
    /// branch has its own `Deny` router.
    fn app_admitting(
        token: Option<String>,
        verdict: Admission,
    ) -> (axum::Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("amux-test.db")).unwrap();
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: token,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        (
            router(state).layer(Extension(AdmissionOverride(verdict))),
            dir,
        )
    }

    fn app() -> (axum::Router, tempfile::TempDir) {
        app_with_token(None)
    }

    async fn send(
        app: &axum::Router,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        send_with(app, method, path, body, &[]).await
    }

    /// Like `read_fixture_sessions`, but bounded by a DEADLINE instead of an
    /// attempt count, for tests that read the REAL handler.
    ///
    /// AMUX-4647. `SESSIONS_EPOCH` is process-wide, 12 call sites bump it, and
    /// cargo runs this binary's tests in parallel, so a sibling create or delete
    /// invalidates this build. Measured on this host: 7 of 10 module runs failed,
    /// every one of them `legacy_sessions_stores_do_not_share_cached_rows` at the
    /// assert after its retry loop.
    ///
    /// SEPARATE FROM `read_fixture_sessions` ON PURPOSE. That helper's attempt
    /// count is a pinned contract:
    /// `fixture_session_reader_preserves_errors_and_bounds_epoch_churn` stands up
    /// a stub router and asserts EXACTLY 5 reads for the race body and 1 for any
    /// other error. Widening it in place made that test spin 722 times against a
    /// stub that returns the same refusal by construction, which is how I learned
    /// the count is load-bearing rather than incidental.
    ///
    /// Still fails closed: only the one explicit race body is retried, every
    /// other status and body returns immediately, and an exhausted deadline
    /// returns the last refusal for the caller to assert on.
    async fn read_real_sessions_settled(
        app: &axum::Router,
        stage: &str,
    ) -> (StatusCode, HeaderMap, Value) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut attempts = 0u32;
        loop {
            let result = send(app, "GET", "/api/sessions", None).await;
            attempts += 1;
            let racing = result.0 == StatusCode::SERVICE_UNAVAILABLE
                && result.2["error"].as_str()
                    == Some("sessions list changed during discovery; retry");
            if !racing || std::time::Instant::now() >= deadline {
                if racing {
                    eprintln!(
                        "{}",
                        json!({"verdict":"discovery_deadline_exhausted", "stage":stage,
                        "attempts":attempts, "measured":true, "n_considered":1})
                    );
                }
                return result;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    // The attempt-count policy has its own stub-router negative control below.
    // Real-handler tests use the settled-read deadline above under epoch churn.
    async fn read_fixture_sessions(
        app: &axum::Router,
        stage: &str,
    ) -> (StatusCode, HeaderMap, Value) {
        for attempt in 0..5 {
            let result = send(app, "GET", "/api/sessions", None).await;
            if result.0 != StatusCode::SERVICE_UNAVAILABLE
                || result.2["error"].as_str()
                    != Some("sessions list changed during discovery; retry")
                || attempt == 4
            {
                return result;
            }
            eprintln!(
                "{}",
                json!({"verdict":"fixture_session_discovery_retry", "stage":stage,
                "attempt":attempt + 1, "max_attempts":5, "measured":true, "n_considered":1})
            );
            tokio::time::sleep(std::time::Duration::from_millis(50 * (attempt + 1))).await;
        }
        unreachable!("the final attempt returns its actual response")
    }

    #[tokio::test]
    async fn fixture_session_reader_preserves_errors_and_bounds_epoch_churn() {
        // AMUX-4637: the race is served as 503. The reader retries that pair
        // only; the same words on a 500 are an ordinary failure and read once.
        for (error, served, expected_reads) in [
            (
                "database query failed",
                StatusCode::INTERNAL_SERVER_ERROR,
                1,
            ),
            (
                "sessions list changed during discovery; retry",
                StatusCode::SERVICE_UNAVAILABLE,
                5,
            ),
            (
                "sessions list changed during discovery; retry",
                StatusCode::INTERNAL_SERVER_ERROR,
                1,
            ),
        ] {
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed = calls.clone();
            let app = axum::Router::new().route(
                "/api/sessions",
                axum::routing::get(move || {
                    let calls = calls.clone();
                    async move {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (served, axum::Json(json!({"error":error})))
                    }
                }),
            );
            let (status, _, body) = read_fixture_sessions(&app, "negative-control").await;
            assert_eq!(status, served, "{body}");
            assert_eq!(body["error"], error);
            assert_eq!(
                observed.load(std::sync::atomic::Ordering::SeqCst),
                expected_reads
            );
        }
    }

    async fn send_with(
        app: &axum::Router,
        method: &str,
        path: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Value) {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, headers, v)
    }

    async fn create(app: &axum::Router, name: &str) -> String {
        let (st, _, body) = send(
            app,
            "POST",
            "/api/workers",
            Some(json!({ "display_name": name, "cwd": "/tmp/w" })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "create failed: {body}");
        body["id"].as_str().unwrap().to_string()
    }

    async fn health_rev(app: &axum::Router) -> u64 {
        let (st, _, body) = send(app, "GET", "/health", None).await;
        assert_eq!(st, StatusCode::OK);
        body["rev"].as_u64().unwrap()
    }

    /// AMUX-4018: the modern id route and legacy name route are two spellings
    /// of the same persisted worker policy. Both must return the effective
    /// composed source/reason, not just echo the value they wrote.
    #[tokio::test]
    async fn both_worker_config_routes_enforce_shared_groups_and_clear_obsolete_allowances() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("amux.env"), "CC_SEND_ALLOW=*\n").unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _db) = app();
        let id = create(&app, "policy-worker").await;
        std::fs::write(
            home.path().join("sessions/policy-worker.env"),
            "CC_TAGS=customers\n",
        )
        .unwrap();

        let (status, _, denied) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}/config"),
            Some(json!({"spans_groups": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{denied}");
        assert_eq!(denied["spans_groups"], json!(false), "{denied}");
        assert_eq!(denied["source"], json!("shared-group-only"), "{denied}");
        assert_eq!(denied["explicit_deny"], json!(true), "{denied}");

        std::fs::write(
            home.path().join("sessions/legacy-policy-worker.env"),
            "CC_TAGS=customers\n",
        )
        .unwrap();
        let (status, _, allowed) = send(
            &app,
            "PATCH",
            "/api/sessions/legacy-policy-worker/config",
            Some(json!({"send_allow": "ops"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{allowed}");
        assert_eq!(allowed["code"], json!("worker_group_boundary"));
        assert!(!crate::config::parse_env_file(&home.path().join("sessions/legacy-policy-worker.env")).contains_key("CC_SEND_ALLOW"), "refusal must precede persistence");
        let (status, _, cleared) = send(&app, "PATCH", "/api/sessions/legacy-policy-worker/config", Some(json!({"send_allow":""}))).await;
        assert_eq!(status, StatusCode::OK, "{cleared}");
        assert_eq!(cleared["spans_groups"], false);
        assert_eq!(cleared["effective"], "", "global wildcard cannot become permission");
        assert_eq!(cleared["source"], "shared-group-only");
    }

    #[tokio::test]
    async fn worker_group_patch_requires_owner_input_and_preserves_native_membership() {
        let home=tempfile::tempdir().unwrap();
        let _guard=crate::api::settings::test_env::set_home(home.path());
        let (app, _db)=app();
        let id=create(&app,"membership-worker").await;
        let new_group=GroupId::from_ulid(ulid::Ulid::new());
        for (path,body) in [(format!("/api/workers/{id}"),json!({"group":new_group.as_str()})),(format!("/api/workers/{id}/config"),json!({"tags":["outside"]}))] {
            let response=app.clone().oneshot(Request::builder().method("PATCH").uri(&path)
                .header(axum::http::header::CONTENT_TYPE,"application/json").header("X-Amux-Session",&id)
                .body(Body::from(body.to_string())).unwrap()).await.unwrap();
            assert_eq!(response.status(),StatusCode::FORBIDDEN);
        }
        let (status,_,before)=send(&app,"GET",&format!("/api/workers/{id}"),None).await;
        assert_eq!(status,StatusCode::OK);
        assert!(before["group"].is_null());
        let (status,_,after)=send(&app,"PATCH",&format!("/api/workers/{id}"),Some(json!({"group":new_group.as_str()}))).await;
        assert_eq!(status,StatusCode::OK,"owner control: {after}");
        assert_eq!(after["group"],new_group.as_str());
    }

    // ---- RR-0034 test list ----------------------------------------------

    /// The UI contract for the shared catalog: the route is really mounted,
    /// its population is measured, all three hosted providers are present,
    /// and an incompatible modality is typed without being offered to a
    /// coding worker. Removing `/api/models`, one provider, or the guard bit
    /// makes a different assertion fail.
    #[tokio::test]
    async fn typed_model_catalog_route_is_complete_and_discriminating() {
        let (app, _dir) = app();
        let (status, _, body) = send(&app, "GET", "/api/models", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let models = body["models"].as_array().expect("models array");
        assert_eq!(body["measured"], true, "{body}");
        assert_eq!(body["n_considered"], models.len(), "{body}");
        assert_eq!(body["custom_model_ids"], true, "{body}");
        for provider in ["codex", "claude", "gemini"] {
            assert!(
                models.iter().any(|model| model["provider"] == provider),
                "provider {provider} missing from catalog"
            );
        }
        let image = models
            .iter()
            .find(|model| model["id"] == "gpt-image-2")
            .expect("OpenAI image model must be represented");
        assert_eq!(image["model_type"], "image");
        assert_eq!(image["worker_selectable"], false);
        let flagship = models
            .iter()
            .find(|model| model["id"] == "gpt-6-astra")
            .expect("current OpenAI flagship must be represented");
        assert_eq!(flagship["model_type"], "flagship");
        assert_eq!(flagship["worker_selectable"], true);
    }

    /// A stored `display_name` cannot walk out of the sessions directory.
    ///
    /// `create_worker` only checks that `display_name` is non-empty, so the
    /// store can hold `../escaped`. This route is the first thing that turns a
    /// stored name into a filesystem path, and the paths are built by
    /// concatenation (`sessions_dir().join(format!("{name}.env"))`), so without
    /// the name check the existence gate stats outside `sessions/` — and a
    /// `/compact` send goes further and `create_dir_all`s under
    /// `transcripts_dir().join(name)`.
    ///
    /// The planted file is what makes this test bite: with it, the traversed
    /// path EXISTS, so an existence-first ordering sails past the gate and the
    /// send proceeds under a name that is a path.
    ///
    /// What is pinned here is the ORDER — the refusal names the name, before
    /// anything builds a path from it. The `create_dir_all` itself does not
    /// happen in this fixture (`claude_home()` holds no project matching the
    /// planted `CC_DIR`, so the backup returns before writing), which is why
    /// this asserts on the refusal rather than on an absent directory: an
    /// assertion that cannot fail would pin nothing.
    #[tokio::test]
    async fn a_stored_display_name_cannot_escape_the_sessions_dir() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("escaped.env"), "CC_DIR=/tmp\n").unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, dir) = app();
        // A new worker can no longer take such a name (worker_control.rs), so this is one
        // stored before that rule.
        let id = create(&app, "fine").await;
        let changed = rusqlite::Connection::open(dir.path().join("amux-test.db"))
            .unwrap()
            .execute("UPDATE _amux_workers SET display_name='../escaped' WHERE id=?1", [&id])
            .unwrap();
        assert_eq!(changed, 1, "the old name is on record");

        let (st, _, v) = send(
            &app,
            "POST",
            &format!("/api/workers/{id}/send"),
            Some(json!({ "text": "/compact" })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "a name with a path separator must be refused before it is used as one: {v}"
        );
        // The DISTINGUISHING assertion: refused on the name. Without the check
        // this is the late `auto-wake failed: invalid session name` shape,
        // which arrives only after the name has already been used as a path.
        assert_eq!(v["error"], json!("invalid session name"), "{v}");
    }

    /// A worker ID addressed at the modern send route reaches that worker.
    ///
    /// THE DEFECT THIS FAILS ON: before `/{id}/send` was a route, this path
    /// fell to the catch-all `/api/workers/{name}/{*verb}`, which addresses the
    /// fleet substrate BY NAME. The ulid was handed to `env_path(<id>)`
    /// verbatim, matched nothing, and answered `session '<id>' not found` — so
    /// the assertion below reads back the id instead of `hw` without the fix.
    /// Every other worker route accepts an id; send was the one that did not,
    /// which leaves a caller holding the only handle a rename does not move
    /// unable to deliver with it.
    ///
    /// Asserted at the existence gate, not on a 200: a 200 needs a live
    /// terminal, would launch one on the machine running the suite, and — the
    /// reason that matters — would still pass against a route that resolved
    /// nothing, because the name only becomes observable in the answer.
    #[tokio::test]
    async fn send_route_resolves_a_worker_id_to_its_session_name() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();
        let id = create(&app, "hw").await;

        let (st, _, v) = send(
            &app,
            "POST",
            &format!("/api/workers/{id}/send"),
            Some(json!({ "text": "hi" })),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
        assert_eq!(
            v["error"],
            json!("session 'hw' not found"),
            "the id must resolve to the worker's name, not be used as one: {v}"
        );
    }

    /// A promoted route that `/api/debug/routes` does not report is a route
    /// nobody can find.
    ///
    /// The drift guard in request_log.rs (`every_absolute_route_literal_is_in_
    /// route_table`) cannot see this one: it scans for `.route("/api/…")`
    /// literals, and everything this module mounts is written relative to the
    /// `/api/workers` nest — peek, start and stop are unguarded by it for the
    /// same reason. So the promoted route is pinned against the served table
    /// directly. Adjacent and pre-existing; not this change's to close.
    #[tokio::test]
    async fn the_promoted_send_route_is_reported_by_debug_routes() {
        let (app, _dir) = app();
        let (st, _, v) = send(&app, "GET", "/api/debug/routes", None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let row = v["routes"]
            .as_array()
            .expect("routes array")
            .iter()
            .find(|r| r["path"] == "/api/workers/{id}/send")
            .unwrap_or_else(|| panic!("promoted route absent from the served table: {v}"));
        assert_eq!(row["methods"], json!(["POST"]));
    }

    /// Promoting the route did not put a ceiling on prompts that had none.
    ///
    /// The catch-all's router disables the body limit outright (session_verbs.
    /// rs — "long prompts ride /send bodies"), so `POST /api/workers/<n>/send`
    /// has been uncapped. Nested under `/api/workers` it would instead inherit
    /// the protected router's 16MB cap (mod.rs), which is a narrowing, not a
    /// default — hence the disable on the route. Sized ABOVE 16MB deliberately:
    /// at 3MB this passes either way and pins nothing.
    #[tokio::test]
    async fn a_prompt_larger_than_the_default_body_limit_still_reaches_the_gate() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();

        let big = "x".repeat(17 * 1024 * 1024);
        let (st, _, v) = send(
            &app,
            "POST",
            "/api/workers/ghost/send",
            Some(json!({ "text": big })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "a 17MB prompt must reach the existence gate, not be refused by size: {v}"
        );
    }

    /// The promoted route does not narrow what the catch-all it displaces
    /// served.
    ///
    /// A real route takes precedence over the wildcard, so every `amux send`
    /// now lands here — including sends to plain env-file sessions that have no
    /// worker row at all. Answering `worker not found` for those would take
    /// delivery away from sessions that have it today, and it would be the
    /// wrong fact besides: the store's silence says nothing about whether the
    /// session exists.
    #[tokio::test]
    async fn send_route_passes_a_key_with_no_worker_row_through_as_a_session() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();

        let (st, _, v) = send(
            &app,
            "POST",
            "/api/workers/ghost/send",
            Some(json!({ "text": "hi" })),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
        assert_eq!(
            v["error"],
            json!("session 'ghost' not found"),
            "an unknown key is a session miss, not a worker miss: {v}"
        );
    }

    #[tokio::test]
    async fn create_get_rename_then_alias_resolves() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, _dir) = app();
        let (st, _, created) = send(
            &app,
            "POST",
            "/api/workers",
            Some(json!({ "display_name": "backend", "cwd": "/tmp/x" })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let id = created["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("wrk_"));
        assert_eq!(created["version"], json!(0));
        assert_eq!(created["state"]["state"], json!("stopped"));

        let (st, _, by_id) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(by_id["id"].as_str().unwrap(), id);
        let (st, _, by_name) = send(&app, "GET", "/api/workers/backend", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(by_name["id"].as_str().unwrap(), id);

        // Rename (RR-0035): Immediate, version bumps, old name becomes alias.
        let (st, _, patched) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "display_name": "rust-backend", "expect_version": 0 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{patched}");
        assert_eq!(patched["applied"], json!(true));
        assert_eq!(patched["version"], json!(1));
        assert_eq!(patched["change"]["mode"], json!("immediate"));
        assert_eq!(patched["change"]["session_replaced"], json!(false));
        assert!(patched["name_aliases"]
            .as_array()
            .unwrap()
            .contains(&json!("backend")));

        // Invariant 17: the OLD name still resolves, to the SAME id.
        let (st, _, by_alias) = send(&app, "GET", "/api/workers/backend", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(by_alias["id"].as_str().unwrap(), id);
        assert_eq!(by_alias["display_name"], json!("rust-backend"));
    }

    #[tokio::test]
    async fn stale_expect_version_is_409_and_applies_nothing() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, _dir) = app();
        let id = create(&app, "w").await;
        // Move to version 1.
        let (st, _, _) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "display_name": "w2", "expect_version": 0 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // Stale write against version 0.
        let (st, _, body) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "cwd": "/stale/view", "expect_version": 0 })),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(body["error"], json!("version conflict"));
        assert_eq!(body["current_version"], json!(1));

        // Nothing changed.
        let (_, _, back) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(back["cwd"], json!("/tmp/w"));
        assert_eq!(back["version"], json!(1));
    }

    #[tokio::test]
    async fn noop_patch_reports_unapplied_and_bumps_nothing() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, _dir) = app();
        let id = create(&app, "w").await;
        let rev_before = health_rev(&app).await;

        // Same values -> no-op (Invariant 37).
        let (st, _, body) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "display_name": "w", "cwd": "/tmp/w" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["applied"], json!(false));
        assert_eq!(body["change"], Value::Null);
        assert_eq!(body["version"], json!(0)); // NOT bumped
        assert!(body.get("rev").is_none()); // a no-op carries no new rev

        // Read back: entity version AND global rev both unmoved.
        let (_, _, back) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(back["version"], json!(0));
        assert_eq!(health_rev(&app).await, rev_before);
    }

    #[tokio::test]
    async fn pause_lifecycle_validates_and_blocks_start() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();
        for verb in ["pause", "resume"] {
            let (st, _, body) =
                send(&app, "POST", &format!("/api/workers/ghost/{verb}"), None).await;
            assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
        }
        let id = create(&app, "pause-probe").await;
        for applied in [true, false] {
            let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/pause"), None).await;
            assert_eq!(st, StatusCode::OK, "{body}");
            assert_eq!(body["lifecycle"], "paused");
            assert_eq!(body["running"], false);
            assert_eq!(body["applied"], applied);
        }
        let (st, _, _) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::CONFLICT);
        // Admission is pinned to Allow, so this always reaches the success path.
        // The denied Resume is its own test below and no longer depends on the
        // host being out of memory when the suite runs.
        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/resume"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["session"], "starting");
        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/resume"), None).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["applied"], false);
    }

    /// The host-admission refusal, pinned instead of inherited from the machine.
    /// Start answers 503 before writing anything, and Resume fails closed: the
    /// worker stays paused and stopped. Until AdmissionOverride this branch ran
    /// only on a host that happened to be out of memory, and on that host the
    /// start tests went red instead.
    #[tokio::test]
    async fn host_admission_denial_refuses_start_and_resume_without_writing() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app_admitting(None, Admission::Deny);
        let id = create(&app, "admission-probe").await;

        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("memory headroom"),
            "{body}"
        );
        assert_eq!(body["admission_source"], "override", "{body}");
        let (_, _, worker) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(
            worker["state"]["state"], "stopped",
            "a refused start wrote state: {worker}"
        );

        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/pause"), None).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "pause does not consult admission: {body}"
        );
        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/resume"), None).await;
        assert_eq!(st, StatusCode::BAD_GATEWAY, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("memory headroom"),
            "{body}"
        );
        let (_, _, worker) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(worker["lifecycle"], "paused", "{worker}");
        assert_eq!(worker["state"]["state"], "stopped", "{worker}");
    }

    #[tokio::test]
    async fn expired_legacy_resume_restores_reaped_env_before_starting() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let active = home.path().join("sessions/expired-probe.env");
        let retired = active.with_extension("env.reaped");
        std::fs::write(&retired, "CC_BACKEND=herdr\nCC_DIR=/tmp\nCC_ARCHIVED=1\n").unwrap();
        let (app, _dir) = app();

        let (st, _, body) = send(&app, "POST", "/api/workers/expired-probe/resume", None).await;
        assert_eq!(
            st,
            StatusCode::BAD_GATEWAY,
            "resume should restore then fail honestly on unsupported backend: {body}"
        );
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("herdr-backed session start"),
            "{body}"
        );
        assert!(
            active.exists(),
            "expired receipt must be restored to the normal env path"
        );
        assert!(
            !retired.exists(),
            "restored worker must leave the expired accordion"
        );
        let env = crate::api::session_verbs::parse_env("expired-probe");
        assert_eq!(
            env.get("CC_PAUSED"),
            Some("1"),
            "failed resume stays visible and retryable as paused"
        );
        assert_ne!(
            env.get("CC_ARCHIVED"),
            Some("1"),
            "resume must not leave archived outranking paused"
        );
    }

    /// Requests that waited behind a slow start do not all run: the newest one
    /// does. Driven through the routes, with the lock held as a start holds it.
    #[tokio::test]
    async fn only_the_newest_of_several_waiting_requests_acts() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();
        let id = create(&app, "turns-probe").await;
        let held = lifecycle_lock("turns-probe").lock_owned().await;
        let press = |verb: &'static str| {
            let (app, id) = (app.clone(), id.clone());
            tokio::spawn(async move { send(&app, "POST", &format!("/api/workers/{id}/{verb}"), None).await })
        };
        let mut waiting = vec![];
        for (verb, shown) in [("pause", "pausing"), ("resume", "resuming"), ("pause", "pausing")] {
            waiting.push(press(verb));
            while crate::api::lifecycle_turns::pending("turns-probe") != Some(shown) {
                tokio::task::yield_now().await;
            }
        }
        drop(held);
        let mut answers = vec![];
        for w in waiting {
            let (status, _, body) = w.await.unwrap();
            answers.push((status, body));
        }
        assert_eq!(answers[0].0, StatusCode::ACCEPTED, "an older copy of the same wish: {answers:?}");
        assert_eq!(answers[0].1["superseded"], false);
        assert_eq!(answers[1].1["superseded"], true, "the resume was replaced: {answers:?}");
        assert_eq!(answers[1].1["lifecycle"], "paused");
        assert_eq!(answers[2].0, StatusCode::OK);
        assert_eq!(answers[2].1["applied"], true, "only the newest acted: {answers:?}");
        assert_eq!(crate::api::lifecycle_turns::pending("turns-probe"), None);
    }

    #[tokio::test]
    async fn pause_legacy_failure_and_resume_failure_are_honest() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let env = home.path().join("sessions/pause-probe.env");
        std::fs::write(&env, "CC_PAUSED=1\nCC_BACKEND=herdr\nCC_DIR=/tmp\n").unwrap();
        let (app, _dir) = app();
        // Unsupported startup cannot advertise an active worker or remove its gate.
        let (st, _, body) = send(&app, "POST", "/api/workers/pause-probe/resume", None).await;
        assert_eq!(st, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["applied"], false);
        assert_eq!(
            crate::api::session_verbs::parse_env("pause-probe").get("CC_PAUSED"),
            Some("1")
        );
        std::fs::write(&env, "CC_ARCHIVED=1\n").unwrap();
        for verb in ["pause", "resume"] {
            let (st, _, body) = send(
                &app,
                "POST",
                &format!("/api/workers/pause-probe/{verb}"),
                None,
            )
            .await;
            assert_eq!(st, StatusCode::CONFLICT, "{body}");
        }
        assert_eq!(std::fs::read_to_string(&env).unwrap(), "CC_ARCHIVED=1\n");
    }

    #[tokio::test]
    async fn start_stop_delete_lifecycle() {
        // The list now carries the fleet registry too (audit P2 step 9), so pin
        // an empty one: the total below is about the typed worker alone.
        let empty_home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(empty_home.path());
        let (app, _dir) = app();
        let id = create(&app, "w").await;

        // Start: 202, durable Starting record.
        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED);
        assert_eq!(body["session"], json!("starting"));
        assert!(body["session_id"].as_str().unwrap().starts_with("ses_"));
        let (_, _, back) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(back["state"]["state"], json!("starting"));

        // Delete while running: 409.
        let (st, _, body) = send(&app, "DELETE", &format!("/api/workers/{id}"), None).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(body["state"], json!("starting"));
        // Double-start: 409 too.
        let (st, _, _) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::CONFLICT);

        // Stop: applied, back to stopped, live session ended.
        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/stop"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["applied"], json!(true));
        let (_, _, back) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(back["state"]["state"], json!("stopped"));

        // Stopping again: honest no-op (Invariant 37).
        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/stop"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["applied"], json!(false));

        // Delete now succeeds (soft), and the worker stops resolving.
        let (st, _, body) = send(&app, "DELETE", &format!("/api/workers/{id}"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["deleted"], json!(true));
        let (st, _, _) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (_, _, list) = send(&app, "GET", "/api/workers", None).await;
        assert_eq!(list["total"], json!(0));
    }

    /// Review on #391: `WorkerState::Stopped` carries no reason, so an owner
    /// stop made through this route must leave one where every reader already
    /// looks. The bootstrap `todo_owner_autostart` sweep consults
    /// `board_drive::owner_stopped`; before this the dashboard stop was
    /// indistinguishable from a crash and sweep 0 restarted the worker on its
    /// next tick. A start must clear the hold, or a lane the owner resumed
    /// reads "owner stopped" forever.
    #[tokio::test]
    async fn an_api_stop_is_recorded_and_the_sweep_predicate_reads_it() {
        let (app, dir) = app();
        let id = create(&app, "ownerstop").await;
        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/stop"), None).await;
        assert_eq!(st, StatusCode::OK, "{body}");

        let conn = rusqlite::Connection::open(dir.path().join("amux-test.db")).unwrap();
        let events = |kind: &str, source: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM session_events WHERE session='ownerstop' \
                 AND type=?1 AND source=?2",
                rusqlite::params![kind, source],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(events("session.started", "api-start"), 1, "the start is recorded");
        assert_eq!(
            events("session.stopped", "api-stop"),
            1,
            "the stop carries its reason"
        );
        assert!(
            crate::runtime_jobs::board_drive::owner_stopped(&conn, "ownerstop"),
            "the predicate the sweep reads must see this stop as the owner's"
        );

        drop(conn);
        let (st, _, body) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        let conn = rusqlite::Connection::open(dir.path().join("amux-test.db")).unwrap();
        assert!(
            !crate::runtime_jobs::board_drive::owner_stopped(&conn, "ownerstop"),
            "a later start clears the hold"
        );
    }

    #[tokio::test]
    async fn cwd_change_with_live_session_replaces_it_atomically() {
        // Invariant 43: cwd is process-level -> SessionRestart; with a live
        // session the ONE result carries both ids and the DB shows the old
        // session ended as Replaced and the new one live.
        let (app, dir) = app();
        let id = create(&app, "w").await;
        let (st, _, started) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED);
        let first_ses = started["session_id"].as_str().unwrap().to_string();

        let (st, _, body) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "cwd": "/somewhere/else", "expect_version": 0 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["applied"], json!(true));
        assert_eq!(body["change"]["mode"], json!("session_restart"));
        assert_eq!(body["change"]["session_replaced"], json!(true));
        let old_ses = body["change"]["old_session"].as_str().unwrap().to_string();
        let new_ses = body["change"]["new_session"].as_str().unwrap().to_string();
        assert_eq!(old_ses, first_ses);
        assert_ne!(old_ses, new_ses);

        // Verify the durable record directly against the store's DB file.
        let conn = rusqlite::Connection::open(dir.path().join("amux-test.db")).unwrap();
        let live = queries::live_session_for(&conn, &id).unwrap().unwrap();
        assert_eq!(live.id, new_ses);
        assert_eq!(
            queries::live_session_for(&conn, &id)
                .unwrap()
                .unwrap()
                .ended_at,
            None
        );
        let reason: String = conn
            .query_row(
                "SELECT exit_reason FROM _amux_sessions WHERE id = ?1",
                rusqlite::params![old_ses],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<ExitReason>(&reason).unwrap(),
            ExitReason::Replaced
        );
    }

    // ---- one worker projection behind both routes (audit P2, step 9) -----

    /// `/api/sessions` and `/api/workers` list the same fleet and agree, per
    /// worker, on every shared field: env-file workers (paused, stopped,
    /// archived, isolated) and a typed worker. A peer sees the isolated worker
    /// on neither route, and the detail route serves the same record.
    #[tokio::test]
    async fn sessions_and_workers_serialize_one_projection_per_worker() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        for (name, extra) in [
            ("rt-paused", "CC_PAUSED=\"1\"\n"),
            ("rt-stopped", ""),
            ("rt-archived", "CC_ARCHIVED=\"1\"\n"),
            ("rt-isolated", "CC_ISOLATED=\"1\"\n"),
        ] {
            std::fs::write(
                sessions.join(format!("{name}.env")),
                format!("CC_DIR=\"/tmp/{name}\"\nCC_PROVIDER=\"claude\"\n{extra}"),
            )
            .unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while crate::api::sessions_legacy::fleet_suppressed() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let (app, _dir) = app();
        let typed_id = create(&app, "rt-typed").await;
        crate::api::sessions_legacy::invalidate_sessions_cache();

        let (st, _, legacy) = read_real_sessions_settled(&app, "projection").await;
        assert_eq!(st, StatusCode::OK, "{legacy}");
        let rows = legacy.as_array().expect("bare array").clone();
        let (st, _, list) = send(&app, "GET", "/api/workers?limit=1000", None).await;
        assert_eq!(st, StatusCode::OK, "{list}");
        let items = list["items"].as_array().expect("items").clone();
        let names = |v: &[Value]| -> std::collections::BTreeSet<String> {
            v.iter().filter_map(|r| r["name"].as_str().map(str::to_string)).collect()
        };
        assert_eq!(names(&rows), names(&items), "both routes list one fleet");
        assert_eq!(names(&rows).len(), 5, "{rows:?}");
        assert_eq!(list["total"], json!(rows.len()));
        for row in &rows {
            let name = row["name"].as_str().unwrap();
            let item = worker_projection::row_for(&items, name).unwrap();
            assert_eq!(worker_projection::diverged_fields(row, item), Vec::<&str>::new(),
                "{name}: sessions {row} workers {item}");
            // Named outright as well, so a field dropped from SHARED_FIELDS (which
            // also hides it from the comparator) still fails here.
            for key in ["status", "running", "lifecycle", "activity", "agent_state", "provider"] {
                assert_eq!(item.get(key), row.get(key), "{name}.{key}: sessions {row} workers {item}");
            }
        }
        let typed = worker_projection::row_for(&items, "rt-typed").unwrap();
        assert_eq!(typed["id"], json!(typed_id), "the typed fields survive: {typed}");
        let paused = worker_projection::row_for(&items, "rt-paused").unwrap();
        assert_eq!((paused["lifecycle"].clone(), paused["status"].clone()), (json!("paused"), json!("")));
        let archived = worker_projection::row_for(&items, "rt-archived").unwrap();
        assert_eq!(archived["archived"], json!(true), "{archived}");

        // The detail route is the same record.
        let (st, _, detail) = send(&app, "GET", "/api/workers/rt-paused", None).await;
        assert_eq!(st, StatusCode::OK, "{detail}");
        let row = worker_projection::row_for(&rows, "rt-paused").unwrap();
        assert_eq!(worker_projection::diverged_fields(row, &detail), Vec::<&str>::new(), "{detail}");

        // The lifecycle filter reads the projection's lifecycle.
        let (_, _, only) = send(&app, "GET", "/api/workers?lifecycle=paused", None).await;
        assert_eq!(names(only["items"].as_array().unwrap()), names(&[json!({"name":"rt-paused"})]), "{only}");

        // A peer finds the isolated worker on neither route.
        let peer = [("x-amux-worker", "some-peer")];
        let (_, _, peer_rows) = send_with(&app, "GET", "/api/sessions", None, &peer).await;
        let (_, _, peer_list) = send_with(&app, "GET", "/api/workers?limit=1000", None, &peer).await;
        let peer_rows = peer_rows.as_array().expect("peer array").clone();
        assert!(!names(&peer_rows).contains("rt-isolated"), "{peer_rows:?}");
        assert_eq!(names(&peer_rows), names(peer_list["items"].as_array().unwrap()), "{peer_list}");
        let (st, _, _) = send_with(&app, "GET", "/api/workers/rt-isolated", None, &peer).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "a peer cannot read an isolated worker by name");
        let (st, _, _) = send(&app, "GET", "/api/workers/rt-isolated", None).await;
        assert_eq!(st, StatusCode::OK, "the owner can");
    }

    // ---- RR-0018a wiring -------------------------------------------------

    #[tokio::test]
    async fn legacy_sessions_route_serves_workers_with_deprecated_header() {
        // Keep this test's verdict machine-independent: without suppression
        // the legacy route merges the REAL fleet (env + tmux read at call
        // time) and the assertion below depends on how many live sessions
        // this box runs. See SUPPRESS_FLEET_FOR_TEST for the named deviation.
        // Bound, so suppression ends with this test instead of leaking into
        // every later one in this binary (AMUX-4703).
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, _dir) = app();
        let id = create(&app, "w").await;

        let (st, headers, canonical) = send(&app, "GET", "/api/workers", None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(headers.get("deprecated").is_none());
        assert_eq!(canonical["total"], json!(1));
        assert_eq!(canonical["truncated"], json!(false)); // PagedResponse shape

        // Bare /api/sessions now serves the PYTHON SHAPE (bare array from
        // the dedicated handler, no Deprecated header) — the SPA's
        // fetchSessions throws on anything else (browser-golden finding #3).
        let (st, headers, legacy) = read_real_sessions_settled(&app, "deprecated-header").await;
        assert_eq!(st, StatusCode::OK, "legacy discovery response: {legacy}");
        assert!(headers.get("deprecated").is_none());
        let arr = legacy.as_array().expect("bare array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], json!("w"));
        assert!(arr[0]["status"].is_string());

        // Per-session verbs now PROXY to the Python fleet owner; a
        // rust-managed worker on the legacy path gets the modern pointer,
        // never a silent Python 404.
        let (st, _headers, detail) = send(&app, "GET", "/api/sessions/w", None).await;
        assert_eq!(st, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(detail["hint"], json!("/api/workers/w"));
        // The modern path serves the detail.
        let (st, _h, detail) = send(&app, "GET", "/api/workers/w", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(detail["id"].as_str().unwrap(), id);
    }

    #[tokio::test]
    async fn legacy_sessions_stores_do_not_share_cached_rows() {
        // Bound, so suppression ends with this test instead of leaking into
        // every later one in this binary (AMUX-4703).
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (first, _first_dir) = app();
        let (second, _second_dir) = app();
        create(&first, "first-store-worker").await;
        create(&second, "second-store-worker").await;
        // Both stores now have the same global epoch. Alternate reads without
        // invalidating: a fresh snapshot from one must never answer the other.
        for (app, name) in [
            (&first, "first-store-worker"),
            (&second, "second-store-worker"),
            (&first, "first-store-worker"),
        ] {
            let (status, _, rows) = read_real_sessions_settled(app, "stores-do-not-share").await;
            assert_eq!(status, StatusCode::OK, "{rows}");
            let rows = rows.as_array().expect("legacy rows");
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["name"], name, "{rows:?}");
        }
    }

    /// ATE-92 acceptance contract: the HTTP session projection, not only a
    /// helper test, must carry one measured runtime/board verdict. A client
    /// may never have to reconstruct its WORKING badge from a separate board
    /// poll. A later control prompt cannot erase a still-live claimed card.
    #[tokio::test]
    async fn legacy_sessions_http_serializes_sticky_runtime_board_truth() {
        // Bound, so suppression ends with this test instead of leaking into
        // every later one in this binary (AMUX-4703).
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, dir) = app();
        // Deterministic counterpart of CI's shared discovery-epoch race: the
        // idle read must retain the same retry policy as the initial read.
        let idle_race = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let injected = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (race, count) = (idle_race.clone(), injected.clone());
        let app = app.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let (race, count) = (race.clone(), count.clone());
                async move {
                    if request.uri().path() == "/api/sessions"
                        && race.swap(false, std::sync::atomic::Ordering::SeqCst)
                    {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            axum::Json(
                                json!({"error":"sessions list changed during discovery; retry"}),
                            ),
                        )
                            .into_response();
                    }
                    next.run(request).await
                }
            },
        ));
        let now = chrono::Utc::now().timestamp();
        let marker_ts = now as f64 + 60.0;
        let conn = rusqlite::Connection::open(dir.path().join("amux-test.db")).unwrap();
        for (worker, session) in [
            ("linked", "ses-linked"),
            ("multiple", "ses-multiple"),
            ("sticky", "ses-sticky"),
            ("tailspin", "ses-tailspin"),
            ("released", "ses-released"),
            ("conflict", "ses-conflict"),
            ("decomposed", "ses-decomposed"),
            ("verifier", "ses-verifier"),
        ] {
            conn.execute(
                "INSERT INTO _amux_workers (id, display_name, state, created_at, updated_at) \
                 VALUES (?1, ?2, '{\"state\":\"active\"}', 'now', 'now')",
                rusqlite::params![format!("wrk-{worker}"), worker],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO _amux_sessions (id, worker_id, backend, backend_ref, started_at) \
                 VALUES (?1, ?2, 'tmux', ?3, 'now')",
                rusqlite::params![session, format!("wrk-{worker}"), format!("amux-{worker}")],
            )
            .unwrap();
        }
        for (id, session) in [
            ("LINKED-1", "linked"),
            ("MULTI-1", "multiple"),
            ("MULTI-2", "multiple"),
            ("STICKY-1", "sticky"),
            ("TSPIN-2459", "tailspin"),
            ("CONFLICT-1", "conflict"),
            ("CONFLICT-2", "conflict"),
            ("DECOMP-1", "decomposed"),
            ("DECOMP-2", "decomposed"),
        ] {
            conn.execute(
                "INSERT INTO issues (id, title, status, session, creator, created, updated) \
                 VALUES (?1, ?2, 'doing', ?3, 'test', ?4, ?4)",
                rusqlite::params![id, format!("title {id}"), session, now],
            )
            .unwrap();
        }
        conn.execute("UPDATE issues SET type='epic' WHERE id='DECOMP-1'", [])
            .unwrap();
        conn.execute("UPDATE issues SET epic='DECOMP-1' WHERE id='DECOMP-2'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO issues (id, title, status, session, creator, created, updated) \
             VALUES ('RELEASED-1', 'released title', 'done', 'released', 'test', ?1, ?1)",
            rusqlite::params![now],
        )
        .unwrap();
        // `verifier` claimed VERIFY-0, parked it, and is now writing to its own
        // done card VERIFY-1 (evidence/desc_append): only the request log sees it.
        for (id, status) in [("VERIFY-0", "backlog"), ("VERIFY-1", "done")] {
            conn.execute(
                "INSERT INTO issues (id, title, status, session, creator, created, updated) \
                 VALUES (?1, ?2, ?3, 'verifier', 'test', ?4, ?4)",
                rusqlite::params![id, format!("title {id}"), status, now],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO _amux_request_log (ts, method, path, family, status, latency_ms, amux_session) \
             VALUES (?1, 'PATCH', '/api/board/VERIFY-1', '/api/board', 200, 3.0, 'verifier')",
            rusqlite::params![marker_ts + 5.0],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO issues (id, title, status, session, creator, created, updated) \
             VALUES ('TSPIN-2496', 'renewed clearance', 'backlog', 'tailspin', 'test', ?1, ?1)",
            rusqlite::params![now],
        )
        .unwrap();
        conn.execute(
            "UPDATE issues SET depends_on='[\"TSPIN-2496\"]', \
                    blocked_on='writer stopped at cursor 429000 pending renewed clearance' \
             WHERE id='TSPIN-2459'",
            [],
        )
        .unwrap();
        for (session, card) in [
            ("linked", "LINKED-1"),
            ("multiple", "MULTI-1"),
            ("sticky", "STICKY-1"),
            ("tailspin", "TSPIN-2459"),
            ("released", "RELEASED-1"),
            ("conflict", "CONFLICT-1"),
            ("conflict", "CONFLICT-2"),
            ("decomposed", "DECOMP-1"),
            ("decomposed", "DECOMP-2"),
            ("verifier", "VERIFY-0"),
        ] {
            conn.execute(
                "INSERT INTO session_events (ts, session, type, data, source) \
                 VALUES (?1, ?2, 'task.claimed', ?3, 'test')",
                rusqlite::params![
                    marker_ts + if card.ends_with("2") { 1.0 } else { 0.0 },
                    session,
                    json!({"issue": card}).to_string()
                ],
            )
            .unwrap();
        }
        for (session, reason) in [
            ("sticky", "control-prompt"),
            // The historical transport-only marker from the live specimen is
            // deliberately invalid. It cannot make substantive work cardless.
            ("tailspin", "explicit-no-board"),
            ("released", "informational-query"),
        ] {
            conn.execute(
                "INSERT INTO session_events (ts, session, type, data, source) \
                 VALUES (?1, ?2, 'task.cardless', ?3, 'test')",
                rusqlite::params![
                    marker_ts + 2.0,
                    session,
                    json!({"reason": reason}).to_string()
                ],
            )
            .unwrap();
        }
        drop(conn);
        crate::api::sessions_legacy::invalidate_sessions_cache();

        let (status, _, payload) = read_real_sessions_settled(&app, "active").await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        let rows = payload.as_array().expect("legacy session array");
        let linked = rows
            .iter()
            .find(|row| row["name"] == "linked")
            .expect("linked row");
        assert_eq!(linked["runtime_board"]["measured"], json!(true), "{linked}");
        assert_eq!(
            linked["runtime_board"]["status"],
            json!("linked"),
            "{linked}"
        );
        assert_eq!(
            linked["runtime_board"]["card_id"],
            json!("LINKED-1"),
            "{linked}"
        );
        assert_eq!(linked["runtime_board"]["card_count"], json!(1), "{linked}");
        assert_eq!(linked["task_board_id"], json!("LINKED-1"), "{linked}");

        // Aggregate Doing count is diagnostic, not a substitute for causal
        // ownership: MULTI-1 remains exact even with unrelated MULTI-2 live.
        let multiple = rows
            .iter()
            .find(|row| row["name"] == "multiple")
            .expect("multiple row");
        assert_eq!(multiple["status"], json!("active"), "{multiple}");
        assert_eq!(
            multiple["runtime_board"]["measured"],
            json!(true),
            "{multiple}"
        );
        assert_eq!(
            multiple["runtime_board"]["status"],
            json!("linked"),
            "{multiple}"
        );
        assert_eq!(
            multiple["runtime_board"]["card_count"],
            json!(2),
            "{multiple}"
        );
        assert_eq!(
            multiple["runtime_board"]["card_id"],
            json!("MULTI-1"),
            "{multiple}"
        );
        assert_eq!(multiple["task_board_id"], json!("MULTI-1"), "{multiple}");

        let sticky = rows
            .iter()
            .find(|row| row["name"] == "sticky")
            .expect("sticky row");
        assert_eq!(
            sticky["runtime_board"]["status"],
            json!("linked"),
            "{sticky}"
        );
        assert_eq!(
            sticky["runtime_board"]["card_id"],
            json!("STICKY-1"),
            "{sticky}"
        );
        assert_eq!(sticky["runtime_board"]["card_count"], json!(1), "{sticky}");
        assert_eq!(
            sticky["runtime_board"]["cardless_suppressed_by_live_claim"],
            json!(true),
            "{sticky}"
        );
        assert_eq!(sticky["task_board_id"], json!("STICKY-1"), "{sticky}");

        let tailspin = rows
            .iter()
            .find(|row| row["name"] == "tailspin")
            .expect("active Tailspin row");
        assert_eq!(
            tailspin["status"],
            json!("unattributed"),
            "{tailspin}"
        );
        assert_eq!(
            tailspin["runtime_board"]["status"],
            json!("active-card-invalid"),
            "{tailspin}"
        );
        assert_eq!(
            tailspin["runtime_board"]["blocked_doing_count"],
            json!(1),
            "{tailspin}"
        );
        assert_eq!(
            tailspin["runtime_board"]["card_count"],
            json!(0),
            "{tailspin}"
        );
        assert!(
            tailspin["runtime_board"]["card_id"].is_null(),
            "{tailspin}"
        );
        assert!(
            tailspin["task_board_id"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "{tailspin}"
        );
        assert_eq!(
            tailspin["runtime_board"]["observed_card_id"],
            json!("TSPIN-2459"),
            "the rejected stale claim remains diagnostic evidence, never current truth: {tailspin}"
        );

        let released = rows
            .iter()
            .find(|row| row["name"] == "released")
            .expect("released row");
        let verifier = rows
            .iter()
            .find(|row| row["name"] == "verifier")
            .expect("verifier row");
        assert_eq!(
            verifier["runtime_board"]["verdict"],
            json!("linked-verifying"),
            "a lane writing to its own done card is attributed to it: {verifier}"
        );
        assert_eq!(verifier["runtime_board"]["card_id"], json!("VERIFY-1"), "{verifier}");
        assert_eq!(verifier["runtime_board"]["violation"], json!(false), "{verifier}");
        assert_eq!(
            released["runtime_board"]["status"],
            json!("cardless-allowed"),
            "{released}"
        );
        assert_eq!(
            released["runtime_board"]["card_count"],
            json!(0),
            "{released}"
        );
        assert!(released["runtime_board"]["card_id"].is_null(), "{released}");
        assert_eq!(
            released["runtime_board"]["cardless_suppressed_by_live_claim"],
            json!(false),
            "{released}"
        );
        assert!(
            released["task_board_id"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "{released}"
        );

        let decomposed = rows.iter().find(|row| row["name"] == "decomposed").unwrap();
        assert_eq!(decomposed["status"], json!("active"), "{decomposed}");
        assert_eq!(decomposed["runtime_board"]["status"], json!("linked"));
        assert_eq!(decomposed["runtime_board"]["card_id"], json!("DECOMP-2"));
        assert_eq!(decomposed["runtime_board"]["card_count"], json!(1));
        assert_eq!(
            decomposed["runtime_board"]["epic_container_count"],
            json!(1)
        );

        let conflict = rows
            .iter()
            .find(|row| row["name"] == "conflict")
            .expect("conflict row");
        // Two claims still Doing: the newer one (CONFLICT-2, claimed 1s
        // later) names the live card instead of withholding WORKING.
        assert_ne!(conflict["status"], json!("unattributed"), "{conflict}");
        assert_eq!(
            conflict["runtime_board"]["verdict"],
            json!("linked-newest-of-several"),
            "{conflict}"
        );
        assert_eq!(
            conflict["runtime_board"]["card_count"],
            json!(2),
            "{conflict}"
        );
        assert_eq!(conflict["runtime_board"]["card_id"], json!("CONFLICT-2"), "{conflict}");
        assert_eq!(conflict["runtime_board"]["violation"], json!(false), "{conflict}");

        let conn = rusqlite::Connection::open(dir.path().join("amux-test.db")).unwrap();
        conn.execute(
            "UPDATE _amux_workers SET state = '{\"state\":\"idle\"}' WHERE display_name = 'tailspin'",
            [],
        )
        .unwrap();
        drop(conn);
        crate::api::sessions_legacy::invalidate_sessions_cache();
        idle_race.store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, _, idle_payload) = read_real_sessions_settled(&app, "idle").await;
        assert_eq!(
            injected.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "idle discovery-race control must execute"
        );
        assert_eq!(status, StatusCode::OK, "{idle_payload}");
        let idle_tailspin = idle_payload
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "tailspin"))
            .expect("idle Tailspin row");
        assert_eq!(
            idle_tailspin["status"],
            json!("idle"),
            "{idle_tailspin}"
        );
        assert_eq!(
            idle_tailspin["runtime_board"]["status"],
            json!("runtime-not-active"),
            "{idle_tailspin}"
        );
        assert!(
            idle_tailspin["runtime_board"]["card_id"].is_null(),
            "{idle_tailspin}"
        );
        assert!(
            idle_tailspin["task_board_id"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "{idle_tailspin}"
        );
        assert_eq!(
            idle_tailspin["runtime_board"]["blocked_doing_count"],
            json!(1),
            "{idle_tailspin}"
        );
    }

    #[tokio::test]
    async fn conflicting_name_fields_are_400_and_legacy_name_is_accepted() {
        let (app, _dir) = app();
        // Both spellings, different values: 400 naming both (never a silent
        // winner — Invariant 37 via RR-0018a).
        let (st, _, body) = send(
            &app,
            "POST",
            "/api/workers",
            Some(json!({ "display_name": "a", "name": "b" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(body["display_name"], json!("a"));
        assert_eq!(body["name"], json!("b"));

        // The legacy spelling alone works.
        let (st, _, body) = send(
            &app,
            "POST",
            "/api/workers",
            Some(json!({ "name": "legacy-created" })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(body["display_name"], json!("legacy-created"));
    }

    // ---- auth + peek ------------------------------------------------------

    #[tokio::test]
    async fn worker_routes_sit_behind_auth_including_legacy_paths() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, _dir) = app_with_token(Some("sekrit".into()));
        let (st, _, _) = send(&app, "GET", "/api/workers", None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        // The legacy alias must not be an auth bypass.
        let (st, _, _) = send(&app, "GET", "/api/sessions", None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        // Nor is the promoted send route, which is the one route here that
        // puts text into somebody else's terminal. It sits in the same
        // protected router as the rest, and this says so out loud.
        let (st, _, _) = send(
            &app,
            "POST",
            "/api/workers/hw/send",
            Some(json!({ "text": "hi" })),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        let (st, _, _) = send_with(
            &app,
            "GET",
            "/api/workers",
            None,
            &[("authorization", "Bearer sekrit")],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }

    // ---- provider capabilities (AMUX-2613 gap 3) --------------------------

    #[test]
    fn provider_caps_serves_the_measured_matrix_not_all_false() {
        // Pre-fix, provider_caps() returned ProviderCapabilities::default()
        // (all false) for EVERY provider; this test then fails on the first
        // assert. claude-code's measured caps (provider/claude.rs, cited to
        // the RR-0028e spike) must reach the config classifier — and both
        // worker-row spellings must land on them.
        for spelling in ["claude", "claude-code"] {
            let caps = provider_caps(spelling);
            assert!(caps.hot_model_switch, "{spelling}: /model is a hot switch");
            assert!(caps.structured_events, "{spelling}: stream-json exists");
            assert!(caps.hooks, "{spelling}: lifecycle hooks exist");
            assert!(caps.reports_usage, "{spelling}: OAuth usage endpoint");
        }
        // gemini/codex: structured events + hooks, no usage surface.
        for spelling in ["gemini", "codex"] {
            let caps = provider_caps(spelling);
            assert!(caps.structured_events, "{spelling}");
            assert!(!caps.reports_usage, "{spelling}");
        }
        // Unknown providers keep the conservative default (over-restart,
        // never a promised capability nobody measured).
        let unknown = provider_caps("some-future-provider");
        assert!(!unknown.hot_model_switch && !unknown.structured_events);
    }

    #[tokio::test]
    async fn model_change_on_claude_is_next_turn_not_session_restart() {
        // The observable consequence of gap 3: a claude worker's model
        // change rides the hot-switch path — no session replacement.
        let (app, _dir) = app();
        let id = create(&app, "w").await;
        let (st, _, _) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED);
        let (st, _, body) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "model": "haiku" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["change"]["mode"], json!("next_turn"), "{body}");
        assert_eq!(body["change"]["session_replaced"], json!(false));
    }

    // ---- durable turn events reach the API (AMUX-2613 gap 1) --------------

    /// During a (mock-protocol) turn, GET /api/workers/{id} shows the worker
    /// ACTIVE with the turn id; after completion, idle — and the journal
    /// carries both transitions with payloads (RR-0111a). Pre-fix, nothing
    /// subscribed to protocol.events() in the server process, so a worker's
    /// DB state sat at whatever the last poll wrote for the whole turn.
    #[tokio::test]
    async fn turn_events_flow_to_worker_state_and_journal() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        use crate::opencode::mock::MockProtocol;
        use amux_core::ids::TurnId;
        use amux_core::protocol::{TurnResult, WorkerEvent};

        let (app, dir) = app();
        let id = create(&app, "w").await;
        let (st, _, started) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{started}");

        // The same store the router serves, via the DB file.
        let store =
            std::sync::Arc::new(crate::db::Store::open(&dir.path().join("amux-test.db")).unwrap());
        let wid = WorkerId::parse(&id).unwrap();
        let protocol = std::sync::Arc::new(MockProtocol::new());
        protocol.register(wid.clone(), crate::opencode::AgentState::Idle);
        let proc = crate::orchestrator::events::spawn_event_processor(
            store.clone(),
            protocol.clone(),
            wid.clone(),
        );

        let turn = TurnId::from_ulid(ulid::Ulid::new());
        protocol.emit(
            &wid,
            WorkerEvent::TurnStarted {
                turn_id: turn.clone(),
            },
        );
        let mut active = Value::Null;
        for _ in 0..200 {
            let (_, _, body) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
            // The typed state machine's own tag. `status` is the /api/sessions
            // projection's (audit P2 step 9), which reads `unattributed` for a
            // working lane with no board card.
            if body["state"]["state"] == json!("active") {
                active = body;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            active["state"]["state"],
            json!("active"),
            "worker never went active: {active}"
        );
        assert_eq!(
            active["state"]["turn"],
            json!(turn.as_str()),
            "the API must name WHICH turn: {active}"
        );

        protocol.emit(
            &wid,
            WorkerEvent::TurnCompleted(TurnResult {
                turn_id: turn.clone(),
                outcome: "done".into(),
            }),
        );
        let mut settled = Value::Null;
        for _ in 0..200 {
            let (_, _, body) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
            if body["state"]["state"] == json!("idle") {
                settled = body;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            settled["state"]["state"],
            json!("idle"),
            "worker never settled idle: {settled}"
        );
        proc.abort();

        // Journal proof (RR-0111a): both transitions landed as worker
        // StatusChanged events WITH payload snapshots.
        let conn = rusqlite::Connection::open(dir.path().join("amux-test.db")).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT mutation, payload IS NOT NULL FROM _amux_state_events
                 WHERE entity_type = 'worker' AND entity_id = ?1 ORDER BY rev",
            )
            .unwrap();
        let rows: Vec<(String, bool)> = stmt
            .query_map(rusqlite::params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let to_active = rows
            .iter()
            .find(|(m, _)| m.contains("\"to\":\"active\""))
            .unwrap_or_else(|| panic!("no ->active journal row: {rows:?}"));
        assert!(
            to_active.1,
            "->active journal row must carry a payload snapshot"
        );
        let to_idle = rows
            .iter()
            .find(|(m, _)| m.contains("\"to\":\"idle\""))
            .unwrap_or_else(|| panic!("no ->idle journal row: {rows:?}"));
        assert!(
            to_idle.1,
            "->idle journal row must carry a payload snapshot"
        );
    }

    // ---- peek (AMUX-2613 gap 4) -------------------------------------------

    /// One test fn on purpose: the scenarios share the process-wide backend
    /// slot, and parallel tests mutating it would race each other.
    #[tokio::test]
    async fn peek_reads_the_live_terminal_and_names_every_non_answer() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        use crate::backend::{
            AttachInfo, BackendError, BackendSession, BackendStatus, ProcessRef, SessionBackend,
            SessionSpec,
        };
        use async_trait::async_trait;

        struct ScriptedBackend {
            name: &'static str,
            frame: Result<String, fn() -> BackendError>,
        }
        #[async_trait]
        impl SessionBackend for ScriptedBackend {
            fn name(&self) -> &'static str {
                self.name
            }
            async fn spawn(&self, _s: &SessionSpec) -> crate::backend::Result<ProcessRef> {
                Err(BackendError::SpawnFailed("scripted".into()))
            }
            async fn terminate(&self, _p: &ProcessRef) -> crate::backend::Result<()> {
                Ok(())
            }
            async fn status(&self, _p: &ProcessRef) -> crate::backend::Result<BackendStatus> {
                Ok(BackendStatus::Running)
            }
            async fn attach_info(&self, _p: &ProcessRef) -> crate::backend::Result<AttachInfo> {
                Ok(AttachInfo {
                    command: "true".into(),
                })
            }
            async fn reconcile(&self) -> crate::backend::Result<Vec<BackendSession>> {
                Ok(vec![])
            }
            async fn capture(&self, _p: &ProcessRef, _l: u32) -> crate::backend::Result<String> {
                match &self.frame {
                    Ok(s) => Ok(s.clone()),
                    Err(mk) => Err(mk()),
                }
            }
        }

        let (app, _dir) = app();

        // Unknown worker: 404, before anything else.
        let (st, _, _) = send(&app, "GET", "/api/workers/ghost/peek", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // No live session: 409 naming the fact — never an empty 200.
        let id = create(&app, "w").await;
        let (st, _, body) = send(&app, "GET", &format!("/api/workers/{id}/peek"), None).await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert!(body["error"].as_str().unwrap().contains("no live session"));

        // Live tmux-backed session + a scripted backend: 200 with the frame
        // and the full provenance shape.
        let (st, _, created) = send(
            &app,
            "POST",
            "/api/workers",
            Some(json!({ "display_name": "t", "cwd": "/tmp/w", "backend": "tmux" })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let tid = created["id"].as_str().unwrap().to_string();
        let (st, _, started) = send(&app, "POST", &format!("/api/workers/{tid}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED);
        crate::backend::set_process_backends(vec![std::sync::Arc::new(ScriptedBackend {
            name: "tmux",
            frame: Ok("❯ cargo test\nok. 42 passed".into()),
        })]);
        let (st, _, body) = send(
            &app,
            "GET",
            &format!("/api/workers/{tid}/peek?lines=50"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["output"], json!("❯ cargo test\nok. 42 passed"));
        assert_eq!(body["backend"], json!("tmux"));
        assert_eq!(body["lines_requested"], json!(50));
        assert_eq!(body["session_id"], started["session_id"]);
        assert_eq!(
            body["backend_ref"],
            json!(format!("amux-{tid}")),
            "ref derives from worker id (Invariant 43)"
        );

        // Backend configured out of this process (worker says herdr, only
        // tmux published): 503 naming the missing backend.
        let (st, _, body) = send(&app, "GET", &format!("/api/workers/{id}/peek"), None).await;
        // (id has no live session — start it on the default herdr backend.)
        let _ = (st, body);
        let (st, _, _) = send(&app, "POST", &format!("/api/workers/{id}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED);
        let (st, _, body) = send(&app, "GET", &format!("/api/workers/{id}/peek"), None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body["error"].as_str().unwrap().contains("herdr"), "{body}");

        // Store says live, backend says gone: 409 surfacing the
        // disagreement (herdr's reaped-pane shape), not an empty capture.
        crate::backend::set_process_backends(vec![std::sync::Arc::new(ScriptedBackend {
            name: "tmux",
            frame: Err(|| BackendError::NotFound("pane gone".into())),
        })]);
        let (st, _, body) = send(&app, "GET", &format!("/api/workers/{tid}/peek"), None).await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("recorded live"),
            "{body}"
        );
        assert!(body["backend_says"].as_str().unwrap().contains("pane gone"));

        // Other capture failures: 502 carrying the reason.
        crate::backend::set_process_backends(vec![std::sync::Arc::new(ScriptedBackend {
            name: "tmux",
            frame: Err(|| BackendError::CommandFailed("socket timeout".into())),
        })]);
        let (st, _, body) = send(&app, "GET", &format!("/api/workers/{tid}/peek"), None).await;
        assert_eq!(st, StatusCode::BAD_GATEWAY, "{body}");
        assert!(body["error"].as_str().unwrap().contains("socket timeout"));
    }

    // ---- start/stop fall back to the fleet substrate (AF-298) -------------

    /// AF-298: a store miss on `/api/workers/{id}/start` is not a missing
    /// worker for the same reason peek's fix established -- the fleet is
    /// ~125 env-file lanes and one of them is a store row. Falls back to
    /// `start_session` for a name that IS a real lane, and a config the CLI
    /// CLI never got to spawn (CC_PAUSED=1) proves delegation happened rather
    /// than just getting lucky on a 404-shaped coincidence.
    #[tokio::test]
    async fn start_falls_back_to_a_real_fleet_lane_the_store_never_heard_of() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();

        // Unknown name, no env file at all: still a clean 404, never a
        // plausible-looking answer for a lane that does not exist -- the
        // exact property peek's own fix test pins.
        let (st, _, _) = send(&app, "POST", "/api/workers/zzz-nolane-af298/start", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // A real lane, not a store row: CC_PAUSED=1 makes start_session
        // return a defined, non-spawning refusal, so this proves the
        // fallback reached the fleet dispatcher rather than merely not
        // 404ing by accident.
        std::fs::write(
            home.path().join("sessions/fleet-lane-af298.env"),
            "CC_PAUSED=\"1\"\n",
        )
        .unwrap();
        let (st, _, body) = send(&app, "POST", "/api/workers/fleet-lane-af298/start", None).await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("paused"),
            "must reach start_session's own refusal, not a generic 404: {body}"
        );
    }

    /// AF-298/AF-398: the fallback above must not route a fleet lane's start
    /// AROUND the host memory-pressure refusal every store-row start already
    /// gets. Same lane, same request shape as the test above, Admission::Deny
    /// this time -- must 503 with the SAME refusal shape start_worker's
    /// store-row path uses, never reaching start_session at all.
    #[tokio::test]
    async fn start_fallback_is_still_refused_under_memory_pressure() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        std::fs::write(
            home.path().join("sessions/fleet-lane-af398.env"),
            "CC_PAUSED=\"1\"\n",
        )
        .unwrap();
        let (app, _dir) = app_admitting(None, Admission::Deny);

        let (st, _, body) = send(&app, "POST", "/api/workers/fleet-lane-af398/start", None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("memory headroom"),
            "must be the SAME admission refusal a store-row start gets, not a bypass: {body}"
        );
    }

    /// AF-298: same fallback shape for stop. Unlike start, stop carries no
    /// admission gate (it never adds load), so the caller's own request to
    /// stop a NAMED real lane is delegated rather than 404ing. A lane with no
    /// live process is `stop_for_pause`'s own honest no-op, which proves the
    /// fallback reached the dispatcher (a truly unknown name never gets this
    /// far at all).
    #[tokio::test]
    async fn stop_falls_back_to_a_real_fleet_lane_the_store_never_heard_of() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();

        let (st, _, _) = send(&app, "POST", "/api/workers/zzz-nolane-af298/stop", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        std::fs::write(home.path().join("sessions/fleet-lane-stop-af298.env"), "").unwrap();
        let (st, _, body) = send(
            &app,
            "POST",
            "/api/workers/fleet-lane-stop-af298/stop",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["applied"], json!(true), "{body}");
        assert_eq!(body["worker_id"], json!("fleet-lane-stop-af298"));
    }

    /// AF-288: the promoted `duplicate` route resolves a worker ID, and the
    /// twin it creates is registered in the store rather than left as a bare
    /// env file.
    ///
    /// THE DEFECT THIS FAILS ON is the one `send` had: without a real
    /// `/{id}/duplicate` route this falls to the catch-all
    /// `/api/workers/{name}/{*verb}`, which addresses the fleet substrate BY
    /// NAME. The ulid reaches `env_path(<id>)` verbatim, matches nothing, and
    /// answers `session '<id>' not found`. So a caller holding the only handle
    /// a rename does not move cannot duplicate with it.
    ///
    /// The `registered` flag is asserted, not just the 200, because that is the
    /// half #137 was about: a copy that succeeds while the store insert fails
    /// is precisely the invisible twin, and a 200 alone cannot tell the two
    /// apart.
    #[tokio::test]
    async fn duplicate_route_resolves_a_worker_id_and_registers_the_twin() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();
        let id = create(&app, "twinsrc").await;
        // `duplicate` copies the source's env file, so the fixture needs one;
        // without it the verb answers "copy failed" before it ever reaches the
        // registration this test is about.
        std::fs::write(home.path().join("sessions/twinsrc.env"), "CC_TAGS=\"x\"\n").unwrap();

        let (st, _, v) = send(
            &app,
            "POST",
            &format!("/api/workers/{id}/duplicate"),
            Some(json!({ "new_name": "twindst" })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "promoted duplicate route must answer: {v}"
        );
        assert_eq!(
            v["registered"],
            json!(true),
            "the twin must be registered in the worker store, not left as an env file \
             /api/workers cannot see (#137): {v}"
        );

        let (st, _, list) = send(&app, "GET", "/api/workers", None).await;
        assert_eq!(st, StatusCode::OK, "{list}");
        // `{"items":[...]}`, not a bare array — asserted against the shape the
        // live endpoint returns rather than the one that reads naturally.
        let names: Vec<String> = list["items"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|w| w["display_name"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            names.iter().any(|n| n == "twindst"),
            "the duplicate must be visible to /api/workers; got {names:?}"
        );
    }

    /// AF-288: every promoted RESOURCE verb resolves a worker ID to the session
    /// name, instead of handing the ulid to the fleet substrate verbatim.
    ///
    /// THE DISCRIMINATOR WAS THE ID LEAK, and since AF-204 it is a 404. While
    /// the catch-all existed an unrouted verb reached the substrate BY NAME and
    /// the ulid came back in the answer; now it 404s. Both forms distinguish a
    /// routed verb from an unrouted one, which is what the control at the end
    /// pins — the id-absence assertions in the loop are meaningless without a
    /// path that behaves differently.
    ///
    /// Asserted at the resolution gate rather than on a 200, for the reason the
    /// send test gives: a 200 needs a live terminal and would launch one on the
    /// machine running the suite.
    #[tokio::test]
    async fn promoted_resource_routes_resolve_a_worker_id_to_its_session_name() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();
        let id = create(&app, "resverb").await;

        for (verb, body) in [
            ("wake", None),
            ("reset", None),
            ("clear", None),
            ("resize", Some(json!({ "cols": 80, "rows": 24 }))),
            ("keys", Some(json!({ "keys": "Enter" }))),
            ("report", Some(json!({ "state": "idle" }))),
            ("steer", Some(json!({ "text": "hi" }))),
        ] {
            let (_, _, v) = send(&app, "POST", &format!("/api/workers/{id}/{verb}"), body).await;
            assert!(
                !v.to_string().contains(&id),
                "{verb}: the raw worker id reached the answer, so this fell to the catch-all and \
                 addressed the substrate BY ID instead of resolving it to the session name: {v}"
            );
        }

        // The GUARDS pair (AF-294), each at its own method: `config` is
        // PATCH-only and `share` takes any. Covered here rather than in the
        // POST loop above because a promoted route mounted at the wrong method
        // 405s. The leak check alone WOULD catch that — the 405 body echoes the
        // path, id included, as the mutation confirms — but it would report it
        // as "the id reached the answer", which reads as a routing failure and
        // sends the next reader to resolve_key. The explicit method assertion
        // names the actual fault instead.
        for (verb, m, body) in [
            ("config", "PATCH", Some(json!({ "CC_TAGS": "x" }))),
            ("share", "POST", None),
        ] {
            let (st, _, v) = send(&app, m, &format!("/api/workers/{id}/{verb}"), body).await;
            assert_ne!(
                st,
                StatusCode::METHOD_NOT_ALLOWED,
                "{verb}: promoted at the wrong method, so the route exists and cannot be \
                 reached: {v}"
            );
            assert!(
                !v.to_string().contains(&id),
                "{verb}: the raw worker id reached the answer: {v}"
            );
        }

        // AF-293's pair, both halves each: filed as CONFIG READS and actually
        // read AND write, so a `get`-only route would have promoted half a verb
        // and the POST half would have kept falling to the catch-all.
        for (verb, m) in [
            ("instructions", "GET"),
            ("instructions", "POST"),
            ("memory", "GET"),
            ("memory", "POST"),
        ] {
            let (_, _, v) = send(
                &app,
                m,
                &format!("/api/workers/{id}/{verb}"),
                Some(json!({})),
            )
            .await;
            assert!(
                !v.to_string().contains(&id),
                "{verb} {m}: the raw worker id reached the answer, so this half fell to the \
                 catch-all: {v}"
            );
        }

        // The GET half of steer too: it is the one promoted verb that is read
        // AND write at one action, so a route carrying only POST would drop the
        // queue listing without failing anything above.
        let (_, _, v) = send(&app, "GET", &format!("/api/workers/{id}/steer"), None).await;
        assert!(
            !v.to_string().contains(&id),
            "steer GET: the raw worker id reached the answer, so the read half fell to the \
             catch-all while the write half was promoted: {v}"
        );

        // CONTROL, flipped by AF-204. `commit-report` moved to /{id}/git/, so
        // the FLAT spelling is unrouted — and with the catch-all retired an
        // unrouted path now 404s instead of reaching the substrate by name. That
        // 404 is the property this whole epic bought: a wrong guess FAILS rather
        // than answering plausibly. Before the retirement this same call leaked
        // the ulid, which is what the assertion used to pin.
        let (st, _, v) = send(
            &app,
            "POST",
            &format!("/api/workers/{id}/commit-report"),
            None,
        )
        .await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "control failed: an unrouted worker verb must 404 now that the catch-all is gone, \
             or the loop above cannot distinguish a routed verb from an unrouted one: {v}"
        );
    }

    /// AF-291: every git sub-verb resolves a worker ID at its own explicit route.
    ///
    /// THE CONTROL IS AN UNROUTED SUB-VERB. While the catch-all still exists,
    /// `/api/workers/{id}/git/not-a-subverb` does not 404 — it matches
    /// `/api/workers/{name}/{*verb}` and reaches the substrate BY NAME, so the
    /// ulid comes back in the answer. That is what makes "the id is absent" mean
    /// "an explicit route handled this" rather than "something returned an empty
    /// body". When AF-204 retires the catch-all this control flips to a 404, and
    /// the assertion it guards is the reason the sub-verbs are routed explicitly
    /// instead of behind a `/{*sub}` wildcard.
    #[tokio::test]
    async fn git_group_sub_verbs_resolve_a_worker_id_at_explicit_routes() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();
        let id = create(&app, "gitgroup").await;

        for (path, m) in [
            ("git", "POST"),
            ("git/commits", "GET"),
            ("git/commit-detail", "GET"),
            ("git/diff", "GET"),
            ("git/dirty", "GET"),
            ("git/push", "POST"),
            ("git/commit-report", "POST"),
            ("git/tracked-files", "GET"),
            ("git/tracked-files", "POST"),
            ("git/commit-guard", "GET"),
            ("git/commit-guard", "PATCH"),
        ] {
            let (st, _, v) = send(
                &app,
                m,
                &format!("/api/workers/{id}/{path}"),
                Some(json!({ "branch": "x", "sha": "deadbeef", "subject": "s" })),
            )
            .await;
            assert_ne!(
                st,
                StatusCode::METHOD_NOT_ALLOWED,
                "{m} {path}: mounted at the wrong method: {v}"
            );
            assert!(
                !v.to_string().contains(&id),
                "{m} {path}: the raw worker id reached the answer, so this fell to the \
                 catch-all instead of the grouped route: {v}"
            );
        }

        let (st, _, v) = send(
            &app,
            "POST",
            &format!("/api/workers/{id}/git/not-a-subverb"),
            None,
        )
        .await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "control failed: an unrouted git sub-verb must 404 now that the catch-all is gone. \
             This is the assertion the explicit-per-sub-verb routing exists to make true, and \
             it is why /{{id}}/git/{{*sub}} was never an option: a wildcard would answer here: {v}"
        );
    }

    /// AF-298: peek at the workers spelling reaches a FLEET lane, which is not a
    /// row in the workers store.
    ///
    /// The two misses have different bodies and that is what makes this test
    /// possible: the store answers `{"error":"worker not found","key":...}`,
    /// the substrate answers about the SESSION. Asserting the store shape is
    /// absent is therefore "the fallback ran", not "something returned".
    ///
    /// Measured before the fix: GET /api/workers returns ONE row on this
    /// machine while the fleet is ~50 lanes, so this route answered the store's
    /// 404 for essentially every lane anyone asked about — and had since peek
    /// was promoted in ea65b5bf, because axum prefers the static suffix over the
    /// catch-all that used to sit beside it.
    #[tokio::test]
    async fn peek_at_the_workers_spelling_reaches_a_fleet_lane_not_in_the_store() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(
            home.path().join("sessions/fleetlane.env"),
            "CC_TAGS=\"x\"\n",
        )
        .unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = app();

        let (_, _, v) = send(&app, "GET", "/api/workers/fleetlane/peek", None).await;
        let body = v.to_string();
        assert!(
            !body.contains("worker not found"),
            "peek fell back to the STORE's miss for a lane that exists in the fleet: {v}"
        );
        // CONTROL: the substrate answered about this lane by NAME. Without it,
        // "the store shape is absent" would also pass on an empty body.
        assert!(
            body.contains("fleetlane"),
            "premise gone — the answer does not name the lane, so the assertion above \
             cannot tell a fallback from an empty response: {v}"
        );
    }

    // AF-651 (gh#202). aicodingND reproduced this on a fresh install: PATCH
    // /api/workers/<id> {"backend":"__probe__"} answered applied:true and stored
    // it, deferring the failure to spawn time where it is silently swallowed
    // (see backend_of_cfg's fallthrough in session_verbs.rs). These pin the
    // boundary check at the API layer, matching the pattern already proven for
    // `group` a few lines above it in the source.

    #[tokio::test]
    async fn create_worker_rejects_an_unknown_backend_string() {
        let (app, _dir) = app();
        let (st, _, body) = send(
            &app,
            "POST",
            "/api/workers",
            Some(json!({ "display_name": "x", "cwd": "/tmp/w", "backend": "__probe__" })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "must refuse at creation, not at spawn: {body}"
        );
        assert_eq!(
            body["backend"],
            json!("__probe__"),
            "the refused value must be named back"
        );
        let msg = body["error"].as_str().unwrap_or_default();
        assert!(
            msg.contains("herdr") && msg.contains("tmux"),
            "must name the valid set: {msg}"
        );
    }

    #[tokio::test]
    async fn create_worker_accepts_both_real_backends_case_insensitively() {
        let (app, _dir) = app();
        for raw in ["herdr", "TMUX", " Tmux "] {
            let (st, _, body) = send(
                &app,
                "POST",
                "/api/workers",
                Some(json!({ "display_name": raw, "cwd": "/tmp/w", "backend": raw })),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED, "{raw:?} must be accepted: {body}");
        }
    }

    #[tokio::test]
    async fn patch_worker_rejects_an_unknown_backend_string_before_writing() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, _dir) = app();
        let id = create(&app, "af651-patch").await;
        let rev_before = health_rev(&app).await;

        let (st, _, body) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "backend": "__probe__" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["backend"], json!("__probe__"));

        // THE CELL THAT MATTERS: no write happened. A 400 whose refusal is
        // cosmetic (the closure already ran) is the exact `applied:true`-beside
        // -a-value-nothing-honours shape this entry is about, one layer deeper.
        assert_eq!(
            health_rev(&app).await,
            rev_before,
            "a refused PATCH must not bump revision"
        );
        let (_, _, got) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(
            got["backend"],
            json!("herdr"),
            "the stored backend must be untouched"
        );
    }

    #[tokio::test]
    async fn patch_worker_accepts_a_real_backend_and_applies_it() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, _dir) = app();
        let id = create(&app, "af651-patch-ok").await;
        let (st, _, body) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "backend": "tmux" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let (_, _, got) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(got["backend"], json!("tmux"));
    }

    // AF-650 (gh#203). `permissions` is a Vec, and the real vocabulary is
    // FOUR literals across two consumers this crate actually implements
    // (api/policy.rs's task-dispatch deny, backend/bootstrap.rs's spawn-time
    // --dangerously-skip-permissions bypass) -- not the two the original
    // report named, since it missed the second consumer entirely.

    #[tokio::test]
    async fn create_worker_rejects_an_unknown_permission_string() {
        let (app, _dir) = app();
        let (st, _, body) = send(
            &app,
            "POST",
            "/api/workers",
            Some(json!({ "display_name": "x", "cwd": "/tmp/w", "permissions": ["deny:bash"] })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "must refuse at creation, not at spawn: {body}"
        );
        assert_eq!(
            body["permissions"],
            json!(["deny:bash"]),
            "the refused list must be named back"
        );
        let msg = body["error"].as_str().unwrap_or_default();
        assert!(
            msg.contains("deny:*")
                && msg.contains("deny:execute_task")
                && msg.contains("unsafe")
                && msg.contains("claude:skip_permissions"),
            "must name all four real literals, not just the two the original report found: {msg}"
        );
    }

    #[tokio::test]
    async fn create_worker_accepts_every_real_permission_literal() {
        let (app, _dir) = app();
        for lit in [
            "deny:*",
            "deny:execute_task",
            "unsafe",
            "claude:skip_permissions",
        ] {
            let (st, _, body) = send(
                &app,
                "POST",
                "/api/workers",
                Some(json!({ "display_name": lit, "cwd": "/tmp/w", "permissions": [lit] })),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED, "{lit:?} must be accepted: {body}");
        }
    }

    #[tokio::test]
    async fn create_worker_rejects_if_any_entry_in_the_list_is_unknown() {
        // A mix of one real literal and one fake one must still refuse whole —
        // partial application of a validated list is its own silent-drop bug.
        let (app, _dir) = app();
        let (st, _, body) = send(
            &app,
            "POST",
            "/api/workers",
            Some(json!({ "display_name": "x", "cwd": "/tmp/w",
                         "permissions": ["deny:*", "__probe__"] })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    }

    #[tokio::test]
    async fn patch_worker_rejects_an_unknown_permission_before_writing() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, _dir) = app();
        let id = create(&app, "af650-patch").await;
        let rev_before = health_rev(&app).await;

        let (st, _, body) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "permissions": ["deny:bash"] })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");

        // THE CELL THAT MATTERS, same shape as the backend test: no write
        // happened. Composes directly with gh#202/AF-651's own finding --
        // ["deny:bash"] must not become applied:true anywhere in this API.
        assert_eq!(
            health_rev(&app).await,
            rev_before,
            "a refused PATCH must not bump revision"
        );
        let (_, _, got) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(
            got["permissions"],
            json!([]),
            "the stored permissions must be untouched"
        );
    }

    #[tokio::test]
    async fn patch_worker_accepts_a_real_permission_and_applies_it() {
        let _fleet = crate::api::sessions_legacy::suppress_fleet_for_test();
        let (app, _dir) = app();
        let id = create(&app, "af650-patch-ok").await;
        let (st, _, body) = send(
            &app,
            "PATCH",
            &format!("/api/workers/{id}"),
            Some(json!({ "permissions": ["unsafe"] })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let (_, _, got) = send(&app, "GET", &format!("/api/workers/{id}"), None).await;
        assert_eq!(got["permissions"], json!(["unsafe"]));
    }
}
