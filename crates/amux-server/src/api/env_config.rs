//! /api/env — declarative environment config (AMUX-2977, the owner's centerpiece).
//!
//! One YAML that CREATES an amux environment by configuring the existing
//! primitives — this is a loader OVER the primitives (groups, workers,
//! schedulers, board, files), NOT a new primitive, which is the whole ethos:
//! "model your organization as configuration of the eight primitives."
//!
//!   POST /api/env/apply            apply the YAML (idempotent)
//!   POST /api/env/apply?dry_run=1  report what WOULD change, write nothing
//!   GET  /api/env/schema           the accepted shape, as docs
//!   GET  /api/env/export           this environment as that YAML
//!   GET  /api/env/factory-templates  the factories a `template:` can name, with their sample files
//!
//! Body is YAML (Content-Type text/yaml or application/x-yaml) OR JSON — both
//! parse to the same shape. Idempotent by IDENTITY: a group is its name, a
//! worker is its env file, so applying twice converges instead of duplicating.
//!
//! PHASE 1 (this) covers the org STRUCTURE — `groups` and `workers` — the two
//! primitives everything else hangs off. `schedules`, board `columns` + `gates`,
//! seed `files`, and `global` env are PHASE 2, each an additive stanza the
//! report already accounts for as "not-yet-applied" so nothing is silently
//! dropped. See AMUX-2977.

use super::AppState;
use crate::db::WriteOutcome;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{json, Value};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/apply", post(apply))
        .route("/schema", get(schema))
        .route("/export", get(export))
        .route("/factory-templates", get(factory_templates))
}

// ---- the accepted shape ----------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct EnvSpec {
    #[serde(default)]
    groups: Vec<GroupSpec>,
    #[serde(default)]
    workers: Vec<WorkerSpec>,
    #[serde(default)]
    files: Vec<FileSpec>,
    #[serde(default)]
    schedules: Vec<ScheduleSpec>,
    #[serde(default)]
    cards: Vec<CardSpec>,
    #[serde(default)]
    messages: Vec<MessageSpec>,
    #[serde(default)]
    columns: Vec<ColumnSpec>,
    #[serde(default)]
    global: Option<Value>,
    #[serde(default)]
    view: Option<super::env_view::ViewSpec>,
    #[serde(default)]
    resources: Option<super::env_view::ResourceSpec>,
    #[serde(default)]
    factories: Vec<super::env_view::FactorySpec>,
    #[serde(default)]
    skins: Option<Value>,
    #[serde(default)]
    scope: Vec<ScopeSpec>,
    #[serde(default)]
    policies: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct CardSpec {
    /// Owning session (the worker this card is on).
    worker: String,
    title: String,
    #[serde(default)]
    desc: String,
    /// Board status; defaults to `backlog` (a seeded card is not auto-dispatched
    /// until a human/worker moves it).
    #[serde(default)]
    status: String,
    /// Item type; defaults to `code`.
    #[serde(rename = "type", default)]
    item_type: String,
    /// Optional epic (semantic id of a type=epic card) to roll this card under.
    #[serde(default)]
    epic: String,
}

#[derive(Debug, Deserialize)]
struct MessageSpec {
    /// Recipient: a worker name, a group name, or the literal "human".
    to: String,
    /// Sender: a worker name, or "human"/"owner". Defaults to the owner — an
    /// env is applied by the owner, so an unspecified sender is honestly them.
    #[serde(default)]
    from: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct ScheduleSpec {
    /// The session the schedule fires a command into.
    worker: String,
    title: String,
    /// Human schedule string (e.g. "every weekday at 07:00"), re-parsed by the
    /// real scheduler.
    #[serde(default)]
    expr: String,
    /// Default FALSE: an applied env never auto-runs; a human arms it.
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    command: String,
    /// `tmux` (default, sends a prompt) or `shell` (runs the command directly).
    #[serde(default)]
    kind: String,
    /// A shell command that must exit 0 for the schedule to fire.
    #[serde(default)]
    when: String,
    /// Maximum number of fires before auto-disable.
    #[serde(default)]
    max_runs: Option<i64>,
    /// ISO local datetime: fire once at this time, then done.
    #[serde(default)]
    once: String,
    /// ISO local datetime: no fire after this.
    #[serde(default)]
    until: String,
}

struct ScheduleWrite {
    worker: String,
    title: String,
    expr: String,
    enabled: bool,
    command: String,
    kind: String,
    when: String,
    max_runs: Option<i64>,
    once: String,
    until: String,
}

#[derive(Debug, Deserialize)]
struct ColumnSpec {
    id: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    position: Option<i64>,
    #[serde(default)]
    gate: Option<Value>,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ScopeSpec {
    /// `global`, a group name, or a worker name.
    name: String,
    /// `global`, `group`, or `worker`.
    level: String,
    /// Key-value env vars to set at this scope.
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    /// Skin JSON to set at this scope.
    #[serde(default)]
    skin: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct FileSpec {
    /// Absolute destination path (a container path on the cloud, a real path
    /// locally). Relative paths are refused — the destination must be explicit.
    path: String,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
struct GroupSpec {
    name: String,
    #[serde(default)]
    department: String,
    #[serde(default)]
    goal: String,
}

#[derive(Debug, Deserialize, Default)]
struct WorkerSpec {
    name: String,
    #[serde(default)]
    dir: String,
    /// Group names -> CC_TAGS (comma-joined). amux's group membership.
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    desc: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    provider: String,
    /// First-run task steered to the worker ONLY when it is newly created — a
    /// re-apply of an existing worker never re-steers (AMUX-2977 co-design).
    #[serde(default)]
    prompt: String,
}

/// A board column's label, position, gate and mode, as `statuses` keeps them.
type ColumnFields = (Option<String>, Option<i64>, Option<String>, Option<String>);
/// A column to write: its id, then its fields.
type ColumnWrite = (String, Option<String>, Option<i64>, Option<String>, Option<String>);
/// Env settings to write at one scope: its level, its name, the pairs.
type ScopeEnvWrite = (String, String, Vec<(String, String)>);

// ---- GET /api/env/schema ---------------------------------------------------

async fn schema() -> Response {
    Json(json!({
        "applied_now": ["view", "resources", "factories", "groups", "workers", "files",
                        "schedules", "cards", "messages", "worker.prompt",
                        "columns", "global", "skins", "scope"],
        "view_shape": {"home": "factories (a tab), or \"app: <name>\"", "tabs": ["factories", "apps", "files"], "theme": "amux-light", "dark_mode": false, "name": "shown on the sign-in page", "tagline": "", "color": "#b93f2c"},
        "resources_shape": {"worker_model": "sonnet", "helper_model": "haiku", "card_max_usd": 5, "boxes_usd_per_day": 20},
        "factories_shape": [{"name": "Close", "template": "close", "rhythm": "nightly | weekdays | weekly | monthly | on request", "approvals": "hold | never", "samples": false, "brief": "(instead of a template)"}],
        "files_shape": [{"path": "/abs/path/doc.md", "content": "literal file content"}],
        "schedules_shape": [{"worker": "backend-dev", "title": "nightly", "expr": "daily at 02:00", "enabled": false, "command": "the prompt", "kind": "tmux", "when": "", "max_runs": null, "once": "", "until": ""}],
        "cards_shape": [{"worker": "backend-dev", "title": "First issue", "desc": "...", "status": "backlog", "type": "code", "epic": ""}],
        "messages_shape": [{"to": "backend-dev (worker name, group, or \"human\")", "from": "(worker name or \"human\"/\"owner\", default owner)", "text": "the message body"}],
        "columns_shape": [{"id": "review", "label": "In Review", "position": 3, "gate": ["evidence required"], "mode": "explicit"}],
        "global_shape": {"AMUX_HELPER_MODEL": "haiku", "AMUX_WORKER_MODEL_DEFAULT": "sonnet"},
        "skins_shape": {"global": {"bg": "#fff"}, "group": {"ops": {"bg": "#111"}}, "worker": {"backend-dev": {"bg": "#222"}}},
        "scope_shape": [{"name": "ops", "level": "group", "env": {"AMUX_DISPATCH_BACKLOG_WHEN_IDLE": "1"}, "skin": {"bg": "#000"}}],
        "worker_prompt": "a `prompt` string on each worker: steered as the first task, on create only",
        "example": {
            "groups": [{"name": "engineering", "department": "Engineering", "goal": "Ship the platform"}],
            "workers": [{
                "name": "backend-dev", "dir": "/path/to/repo", "groups": ["engineering"],
                "desc": "Backend API work", "model": "sonnet", "provider": "claude"
            }],
            "columns": [{"id": "review", "label": "In Review", "position": 3}],
            "scope": [{"name": "engineering", "level": "group", "env": {"AMUX_DISPATCH_BACKLOG_WHEN_IDLE": "1"}}],
        },
        "idempotent": "a group is its name, a worker is its env file, a column is its id, a scope is (level,name). Re-applying converges, never duplicates.",
        "content_type": "text/yaml | application/x-yaml | application/json",
    }))
    .into_response()
}

// ---- POST /api/env/apply ---------------------------------------------------

#[derive(Deserialize)]
struct ApplyQ {
    #[serde(default)]
    dry_run: u8,
}

async fn export(State(state): State<AppState>, headers: HeaderMap) -> Response {
    // A signed-in member of one group has no business reading every worker's setup.
    if super::org::local_member_scope(&headers).is_some_and(|s| !matches!(s, super::org::MemberScope::Global)) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "the whole environment is the owner's to read"}))).into_response();
    }
    let home = crate::config::amux_home();
    match super::env_view::as_yaml(&super::env_view::export(&state, &home)) {
        Ok(y) => ([(axum::http::header::CONTENT_TYPE, "text/yaml; charset=utf-8")], y).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn factory_templates() -> Response {
    ([(axum::http::header::CONTENT_TYPE, "application/json")], super::env_view::TEMPLATES).into_response()
}

async fn apply(
    State(state): State<AppState>,
    Query(q): Query<ApplyQ>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // One document here writes files, launch settings and prompts for any
    // worker, so it is the owner's alone, a dry run included, and a worker's
    // name in a header is never the owner (mixpeek-security, 2026-12-18).
    if !super::connectors::owner_request(&headers, "env_apply") {
        tracing::warn!(target: "env_apply", measured = true, n_considered = 1, verdict = "env_apply_refused",
            "an environment apply from something other than the owner was refused before it was read");
        return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "owner_only",
            "error": "only the owner applies an environment; use Settings, or send the owner credential with no X-Amux-Session"}))).into_response();
    }
    let dry = q.dry_run != 0;
    let ct = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(is_json) = spec_is_json(ct) else {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, Json(json!({
            "error": "send the environment as application/json, text/yaml or application/x-yaml"}))).into_response();
    };
    let raw = String::from_utf8_lossy(&body);
    // JSON is a subset of YAML for serde_yaml, but honor an explicit JSON type.
    let spec: EnvSpec = if is_json {
        match serde_json::from_str(&raw) {
            Ok(s) => s,
            Err(e) => return bad(format!("invalid JSON: {e}")),
        }
    } else {
        match serde_yaml::from_str(&raw) {
            Ok(s) => s,
            Err(e) => return bad(format!("invalid YAML: {e}")),
        }
    };

    let home = crate::config::amux_home();
    let sessions_dir = home.join("sessions");

    let mut report = super::env_view::plan(&state, &home, spec.view.as_ref(), spec.resources.as_ref(), &spec.factories);

    // ---- workers: an env file per worker (idempotent write) ----------------
    // Validate first so a dry-run reports the same refusals an apply would hit.
    let mut worker_writes: Vec<(std::path::PathBuf, String, String, &str, String)> = vec![];
    // (name, prompt) for workers created THIS apply — steered once, on create.
    let mut worker_prompts: Vec<(String, String)> = vec![];
    for w in &spec.workers {
        let name = sanitize(&w.name);
        if name.is_empty() {
            report.push(json!({"kind": "worker", "name": w.name, "action": "error", "detail": "invalid name"}));
            continue;
        }
        // NOTE: the worker's `dir` is NOT required to pre-exist. Applying an env
        // is a BOOTSTRAP — "redeploy this vertical from a YAML" — so the workdir
        // is CREATED on apply (below), not demanded. The old is_dir() error ran
        // BEFORE the files loop that seeds docs UNDER that dir, so a single apply
        // skipped every worker and a second apply created them (amux-cloud, cloud
        // round-trip). Only a create FAILURE at apply time is an error now.
        let path = sessions_dir.join(format!("{name}.env"));
        let existed = path.exists();
        let action = if existed { "update" } else { "create" };
        let content = render_worker_env(w);
        // "unchanged" if the file already holds this exact config (minus the
        // volatile `# updated:` header line) — so a re-apply reports honestly.
        let action = if existed && same_env_body(&path, &content) {
            "unchanged"
        } else {
            action
        };
        report.push(
            json!({"kind": "worker", "name": name, "action": action, "groups": w.groups,
            "prompt": !w.prompt.trim().is_empty(), "dir": w.dir}),
        );
        if !dry && action != "unchanged" {
            worker_writes.push((path, content, name.clone(), action, w.dir.clone()));
        }
        // Steer the first-run prompt ONLY when the worker is newly created —
        // never on update/unchanged, or a re-apply would re-interrupt a running
        // lane. Reported (bool) in dry-run so the plan is visible.
        if !dry && action == "create" && !w.prompt.trim().is_empty() {
            worker_prompts.push((name.clone(), w.prompt.clone()));
        }
    }

    // ---- groups: group_config upsert ---------------------------------------
    let groups_for_write: Vec<(String, String, String)> = spec
        .groups
        .iter()
        .map(|g| {
            (
                g.name.trim().to_string(),
                g.department.clone(),
                g.goal.clone(),
            )
        })
        .filter(|(n, _, _)| !n.is_empty())
        .collect();
    // For the report, read current group_config so we can say create/update/unchanged.
    let existing_groups: std::collections::HashMap<String, (String, String)> = state
        .store
        .read()
        .ok()
        .map(|conn| {
            let mut m = std::collections::HashMap::new();
            if let Ok(mut st) = conn.prepare("SELECT name, department, goal FROM group_config") {
                if let Ok(rows) = st.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                    ))
                }) {
                    for row in rows.flatten() {
                        m.insert(row.0, row.1);
                    }
                }
            }
            m
        })
        .unwrap_or_default();
    for (name, dept, goal) in &groups_for_write {
        let action = match existing_groups.get(name) {
            Some((d, g)) if d == dept && g == goal => "unchanged",
            Some(_) => "update",
            None => "create",
        };
        report.push(json!({"kind": "group", "name": name, "action": action}));
    }

    // ---- files: seed docs (idempotent write to an absolute path) -----------
    // Validated up front so a dry-run reports the same create/update/unchanged
    // an apply would produce (the shape amux-cloud's accounting.yaml round-trips).
    let mut file_writes: Vec<(std::path::PathBuf, String)> = vec![];
    let file_roots = file_roots(&spec.workers);
    for f in &spec.files {
        let p = f.path.trim();
        if p.is_empty() || !std::path::Path::new(p).is_absolute() {
            report.push(json!({"kind": "file", "path": f.path, "action": "error",
                "detail": "path must be absolute"}));
            continue;
        }
        let path = match seed_path(&file_roots, &home, p) {
            Ok(path) => path,
            Err(detail) => {
                tracing::warn!(target: "env_apply", measured = true, n_considered = 1, verdict = "env_apply_file_refused",
                    "an environment named a file outside the folders it declares, or inside the amux home; not written");
                report.push(json!({"kind": "file", "path": f.path, "action": "error", "detail": detail}));
                continue;
            }
        };
        let action = match std::fs::read_to_string(&path) {
            Ok(existing) if existing == f.content => "unchanged",
            Ok(_) => "update",
            Err(_) => "create",
        };
        report.push(json!({"kind": "file", "path": p, "action": action, "bytes": f.content.len()}));
        if !dry && action != "unchanged" {
            file_writes.push((path, f.content.clone()));
        }
    }

    // ---- schedules: one per (worker,title), idempotent by skip-if-exists ---
    // Existing (session,title) pairs, read once for the report. Re-apply of the
    // same spec converges (no duplicate schedules); editing an existing one's
    // expr is a follow-up (would need update-in-place, not v1).
    let existing_scheds: std::collections::HashSet<(String, String)> = state
        .store
        .read()
        .ok()
        .map(|conn| {
            crate::runtime_jobs::scheduler::list_schedules(&conn, None)
                .unwrap_or_default()
                .iter()
                .map(|s| {
                    (
                        s.str_field("session").to_string(),
                        s.str_field("title").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut sched_writes: Vec<ScheduleWrite> = vec![];
    for s in &spec.schedules {
        let (worker, title) = (s.worker.trim(), s.title.trim());
        if worker.is_empty() || title.is_empty() {
            report.push(json!({"kind": "schedule", "action": "error", "detail": "worker and title are required"}));
            continue;
        }
        let expr = s.expr.trim();
        if !expr.is_empty() {
            if let Err(e) = crate::runtime_jobs::scheduler::ScheduleExpr::parse(expr) {
                report.push(
                    json!({"kind": "schedule", "title": title, "action": "error",
                    "detail": format!("unparseable expr: {e}")}),
                );
                continue;
            }
        }
        let exists = existing_scheds.contains(&(worker.to_string(), title.to_string()));
        let action = if exists { "exists" } else { "create" };
        let kind = if s.kind.trim().is_empty() { "tmux" } else { s.kind.trim() };
        report.push(json!({"kind": "schedule", "worker": worker, "title": title,
            "action": action, "enabled": s.enabled, "sched_kind": kind}));
        if !dry && !exists {
            sched_writes.push(ScheduleWrite {
                worker: worker.to_string(),
                title: title.to_string(),
                expr: expr.to_string(),
                enabled: s.enabled,
                command: s.command.clone(),
                kind: kind.to_string(),
                when: s.when.trim().to_string(),
                max_runs: s.max_runs,
                once: s.once.trim().to_string(),
                until: s.until.trim().to_string(),
            });
        }
    }

    // ---- cards: initial board issues, idempotent by (worker,title) ---------
    let existing_cards: std::collections::HashSet<(String, String)> = state
        .store
        .read()
        .ok()
        .map(|conn| {
            let mut set = std::collections::HashSet::new();
            if let Ok(mut st) = conn.prepare(
                "SELECT session, title FROM issues WHERE deleted IS NULL AND COALESCE(archived,0)=0",
            ) {
                if let Ok(rows) = st.query_map([], |r| {
                    Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get::<_, String>(1)?))
                }) {
                    for row in rows.flatten() {
                        set.insert(row);
                    }
                }
            }
            set
        })
        .unwrap_or_default();
    let mut card_writes: Vec<(String, String, String, String, String, String)> = vec![];
    for c in &spec.cards {
        let (worker, title) = (c.worker.trim(), c.title.trim());
        if worker.is_empty() || title.is_empty() {
            report.push(json!({"kind": "card", "action": "error", "detail": "worker and title are required"}));
            continue;
        }
        let exists = existing_cards.contains(&(worker.to_string(), title.to_string()));
        let action = if exists { "exists" } else { "create" };
        report.push(json!({"kind": "card", "worker": worker, "title": title, "action": action}));
        if !dry && !exists {
            let status = if c.status.trim().is_empty() {
                "backlog".into()
            } else {
                c.status.trim().to_string()
            };
            let itype = if c.item_type.trim().is_empty() {
                "code".into()
            } else {
                c.item_type.trim().to_string()
            };
            card_writes.push((
                worker.to_string(),
                title.to_string(),
                c.desc.clone(),
                status,
                itype,
                c.epic.trim().to_string(),
            ));
        }
    }

    // ---- messages: seeded inbox — reported here, posted in the write phase.
    // A seeded message is a Messages post where its recipient reads it
    // (conversations::seed_post): owner to a worker in its thread, worker to
    // worker in their direct message, worker to the owner in its direct message
    // with them. Idempotent by (conversation, text), so a re-applied env does
    // not re-send. (It went through `_amux_messages` and the orchestrator's
    // command queue until the primitive integrity audit, 2026-11-26.)
    //
    // Recipients are RESOLVED up-front (read pass) so the report is HONEST: a
    // name that is neither "human", a lane nor a group is reported "skipped",
    // never a phantom "create" (ethos rule 4). Resolution reads the lanes
    // that exist before this apply writes any, and the write phase posts only
    // what the report said it would, so the two always agree.
    let msg_targets: Vec<Option<super::conversations::SeedTo>> = spec
        .messages
        .iter()
        .map(|m| {
            let to = m.to.trim();
            if to.is_empty() { None } else { super::conversations::seed_recipient(to) }
        })
        .collect();
    let msg_resolves: Vec<bool> = msg_targets.iter().map(Option::is_some).collect();
    // Workers THIS apply is creating (sanitized names). A message skipped
    // because its recipient is one of these is not a mystery — it is the
    // worker-model duality (D6, AC-353): the worker exists as a `.env` but is
    // not started, so it is not in `_amux_workers` yet. The actionable answer is
    // NOT to change resolution, it is a DIFFERENT primitive: a new worker's
    // kickoff task is its `prompt:` field (steered on create, delivered when the
    // lane starts — see worker_prompts above), while the `messages` stanza seeds
    // an inbox for recipients that exist NOW ("human", a group, a running lane).
    // So the skip redirects the author to the tool that actually does what they
    // meant, rather than reporting a bare "not found".
    let spec_worker_names: std::collections::HashSet<String> = spec
        .workers
        .iter()
        .map(|w| sanitize(&w.name))
        .filter(|n| !n.is_empty())
        .collect();
    for (m, resolves) in spec.messages.iter().zip(&msg_resolves) {
        let (to, text) = (m.to.trim(), m.text.trim());
        if to.is_empty() || text.is_empty() {
            report.push(
                json!({"kind": "message", "action": "error", "detail": "to and text are required"}),
            );
            continue;
        }
        if *resolves {
            report.push(json!({"kind": "message", "to": to, "action": "create"}));
        } else {
            let own_new_worker = spec_worker_names.contains(&sanitize(to));
            let detail = if own_new_worker {
                "recipient is a worker THIS env creates, which does not exist yet when messages are resolved. For a new worker's kickoff task, set its `prompt:` field — it is steered on create and delivered when the lane starts. The `messages` stanza writes to recipients that exist now (\"human\", a group, or a worker)."
            } else {
                "recipient not found: \"human\", a worker, or a group resolve"
            };
            report.push(
                json!({"kind": "message", "to": to, "action": "skipped", "detail": detail,
                "fix": if own_new_worker { "use worker.prompt" } else { "check recipient" }}),
            );
            // Log signal (every-fix-needs-a-log-signal): the NEXT dropped
            // env-apply message self-announces in server-rs.log, so a sweep
            // catches the worker-model gap without a human noticing first. The
            // own-new-worker case is named distinctly so a sweep can tell a
            // "should have used prompt:" author error from a genuine typo.
            if !dry {
                if own_new_worker {
                    tracing::warn!(target: "env_apply", to = %to,
                        "env-apply message skipped: recipient is a worker this env creates, not yet a lane — use its `prompt:` field for the kickoff (AC-353)");
                } else {
                    tracing::warn!(target: "env_apply", to = %to,
                        "env-apply message skipped: recipient is no worker, group or \"human\"");
                }
            }
        }
    }

    // ---- columns: board statuses (idempotent by id) ---------------------------
    let mut column_writes: Vec<ColumnWrite> = vec![];
    for c in &spec.columns {
        let id = c.id.trim();
        if id.is_empty() {
            report.push(json!({"kind": "column", "action": "error", "detail": "column needs an id"}));
            continue;
        }
        let current: Option<ColumnFields> = state
            .store
            .read()
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT label, position, gate, mode FROM statuses WHERE id=?1",
                    rusqlite::params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .ok()
            });
        let gate_str = c
            .gate
            .as_ref()
            .filter(|g| g.is_array())
            .map(|g| g.to_string());
        let action = if let Some((cur_label, cur_pos, cur_gate, cur_mode)) = &current {
            let label_ok = c.label.is_none() || c.label.as_deref() == cur_label.as_deref();
            let pos_ok = c.position.is_none() || c.position == *cur_pos;
            let gate_ok = gate_str.is_none() || gate_str.as_deref() == cur_gate.as_deref();
            let mode_ok = c.mode.is_none() || c.mode.as_deref() == cur_mode.as_deref();
            if label_ok && pos_ok && gate_ok && mode_ok {
                "unchanged"
            } else {
                "update"
            }
        } else {
            "create"
        };
        report.push(json!({"kind": "column", "id": id, "action": action}));
        if action != "unchanged" {
            column_writes.push((
                id.to_string(),
                c.label.clone(),
                c.position,
                gate_str.clone(),
                c.mode.clone(),
            ));
        }
    }

    // ---- global: server.env key=value pairs ---------------------------------
    let mut global_writes: Vec<(String, String)> = vec![];
    if let Some(g) = &spec.global {
        if let Some(obj) = g.as_object() {
            let global_env = crate::config::parse_env_file(&home.join("server.env"));
            for (k, v) in obj {
                let val = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let cur = global_env.get(k).cloned().unwrap_or_default();
                let action = if cur == val { "unchanged" } else { "update" };
                report.push(json!({"kind": "global", "key": k, "action": action}));
                if action != "unchanged" {
                    global_writes.push((k.clone(), val));
                }
            }
        }
    }

    // ---- skins: all three scope levels (global, group, worker) ---------------
    let mut skin_writes: Vec<(String, String)> = vec![];
    if let Some(skins) = &spec.skins {
        if let Some(obj) = skins.as_object() {
            for (level, v) in obj {
                let pairs: Vec<(String, Value)> = if level == "global" {
                    vec![("skin:global".to_string(), v.clone())]
                } else {
                    v.as_object()
                        .map(|m| {
                            m.iter()
                                .map(|(n, sv)| (format!("skin:{level}:{n}"), sv.clone()))
                                .collect()
                        })
                        .unwrap_or_default()
                };
                for (key, val) in pairs {
                    let want = val.to_string();
                    let have: Option<String> = state.store.read().ok().and_then(|c| {
                        c.query_row(
                            "SELECT value FROM prefs WHERE key=?1",
                            rusqlite::params![key],
                            |r| r.get::<_, String>(0),
                        )
                        .ok()
                    });
                    let action = if have.as_deref() == Some(want.as_str()) {
                        "unchanged"
                    } else {
                        "update"
                    };
                    report.push(json!({"kind": "skin", "key": key, "action": action}));
                    if action != "unchanged" {
                        skin_writes.push((key, want));
                    }
                }
            }
        }
    }

    // ---- scope: per-group and per-worker env vars and skins ------------------
    let mut scope_env_writes: Vec<ScopeEnvWrite> = vec![];
    let mut scope_skin_writes: Vec<(String, String, String)> = vec![];
    for s in &spec.scope {
        let level = s.level.trim();
        let name = s.name.trim();
        if !matches!(level, "global" | "group" | "worker") {
            report.push(json!({"kind": "scope", "name": name, "action": "error",
                "detail": "level must be global, group, or worker"}));
            continue;
        }
        if !s.env.is_empty() {
            let path = match level {
                "global" => home.join("amux.env"),
                "group" => home.join("env").join(format!("{name}.env")),
                _ => home.join("sessions").join(format!("{name}.env")),
            };
            let current = crate::config::parse_env_file(&path);
            let mut changes: Vec<(String, String)> = vec![];
            for (k, v) in &s.env {
                let cur = current.get(k).cloned().unwrap_or_default();
                if cur != *v {
                    changes.push((k.clone(), v.clone()));
                }
            }
            let action = if changes.is_empty() {
                "unchanged"
            } else {
                "update"
            };
            report.push(json!({"kind": "scope_env", "level": level, "name": name,
                "action": action, "keys": s.env.keys().collect::<Vec<_>>()}));
            if !changes.is_empty() {
                scope_env_writes.push((level.to_string(), name.to_string(), changes));
            }
        }
        if let Some(skin) = &s.skin {
            let key = if level == "global" {
                "skin:global".to_string()
            } else {
                format!("skin:{level}:{name}")
            };
            let want = skin.to_string();
            let have: Option<String> = state.store.read().ok().and_then(|c| {
                c.query_row(
                    "SELECT value FROM prefs WHERE key=?1",
                    rusqlite::params![key],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            });
            let action = if have.as_deref() == Some(want.as_str()) {
                "unchanged"
            } else {
                "update"
            };
            report.push(json!({"kind": "scope_skin", "level": level, "name": name, "action": action}));
            if action != "unchanged" {
                scope_skin_writes.push((key, want, format!("scope:{level}:{name}")));
            }
        }
    }

    // ---- policies: read-only, reported but not written -----------------------
    if !spec.policies.is_empty() {
        report.push(json!({"kind": "policies", "action": "not-applied",
            "detail": "policies live in boundaries.toml (repo) and capability-policy.toml; edit those files directly",
            "count": spec.policies.len()}));
    }

    if dry {
        return Json(json!({"dry_run": true, "report": report})).into_response();
    }

    // ---- APPLY (writes) ----------------------------------------------------
    let ident: Vec<(String, String)> = ["authorization", "cookie", "x-amux-session", "x-amux-worker", "x-amux-worker-token"].iter()
        .filter_map(|h| headers.get(*h).and_then(|v| v.to_str().ok()).map(|v| (h.to_string(), v.to_string()))).collect();
    let mut errors = super::env_view::apply(&state, &home, &ident, spec.view.as_ref(), spec.resources.as_ref(), &spec.factories).await;
    for (path, content, name, _action, workdir) in worker_writes {
        // Create the worker's WORKDIR (the bootstrap — CC_DIR must exist for the
        // pane to boot into it). A failure here is the real, reportable error the
        // old pre-existence check was reaching for, but now it fires only when
        // creation genuinely can't happen (perms/invalid path), not on absence.
        if !workdir.trim().is_empty() {
            if let Err(e) = std::fs::create_dir_all(&workdir) {
                errors.push(json!({"kind": "worker", "name": name, "error": format!("could not create dir {workdir}: {e}")}));
            }
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = write_env_atomic(&path, &content) {
            errors.push(json!({"kind": "worker", "name": name, "error": e.to_string()}));
        }
    }
    // A worker create/delete changes the fleet registry — invalidate the cache
    // (the AMUX-2960 discipline) so the new workers show up immediately.
    super::sessions_legacy::invalidate_sessions_cache();

    // ---- worker prompts: steer the first-run task to NEW workers only ------
    // After the env files exist. Delivered at the worker's next turn boundary;
    // if its session is not up yet (provisioned separately) it queues and lands
    // when the worker starts. Only newly-created workers are here (see the loop).
    for (name, prompt) in &worker_prompts {
        let _ =
            crate::api::session_verbs::steer_enqueue(&state, name, prompt, "env-apply-prompt", "")
                .await;
    }

    // ---- files: write each seed doc to its absolute path -------------------
    for (path, content) in file_writes {
        // Resolved again: a folder created or linked since the check above.
        if let Err(detail) = seed_path(&file_roots, &home, &path.to_string_lossy()) {
            errors.push(json!({"kind": "file", "path": path.to_string_lossy(), "error": detail}));
            continue;
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(&path, content) {
            errors.push(
                json!({"kind": "file", "path": path.to_string_lossy(), "error": e.to_string()}),
            );
        }
    }

    if !groups_for_write.is_empty() {
        let gw = groups_for_write.clone();
        let _ = state
            .store
            .write_async(move |conn| {
                let now = chrono::Utc::now().timestamp();
                for (name, dept, goal) in &gw {
                    conn.execute(
                        "INSERT INTO group_config (name, department, goal, updated) VALUES (?1,?2,?3,?4) \
                         ON CONFLICT(name) DO UPDATE SET department=?2, goal=?3, updated=?4",
                        rusqlite::params![name, dept, goal, now],
                    )?;
                }
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await;
    }

    // ---- schedules: create the absent ones via the real scheduler path -----
    if !sched_writes.is_empty() {
        let writes = sched_writes;
        let res = state
            .store
            .write_async(move |conn| {
                use crate::runtime_jobs::scheduler as sch;
                let now = chrono::Local::now();
                let now_ts = chrono::Utc::now().timestamp();
                for w in &writes {
                    let already = sch::list_schedules(conn, Some(&w.worker))
                        .unwrap_or_default()
                        .iter()
                        .any(|s| s.str_field("title") == w.title);
                    if already {
                        continue;
                    }
                    let is_once = !w.once.is_empty();
                    let (sched_type, next_run) = if is_once {
                        ("once".to_string(), w.once.clone())
                    } else if w.expr.is_empty() {
                        ("once".to_string(), sch::fmt_minute(now))
                    } else {
                        match sch::ScheduleExpr::parse(&w.expr) {
                            Ok(p) => (
                                "recurring".to_string(),
                                p.next_run_after(now)
                                    .map(sch::fmt_minute)
                                    .unwrap_or_else(|| sch::fmt_minute(now)),
                            ),
                            Err(_) => continue,
                        }
                    };
                    let mut m = serde_json::Map::new();
                    m.insert("title".into(), json!(w.title));
                    m.insert("session".into(), json!(w.worker));
                    m.insert("command".into(), json!(w.command));
                    m.insert("kind".into(), json!(w.kind));
                    m.insert("sched_type".into(), json!(sched_type));
                    let run_at = if is_once { w.once.clone() } else { sch::fmt_minute(now) };
                    m.insert("run_at".into(), json!(run_at));
                    m.insert("next_run".into(), json!(next_run));
                    m.insert("last_run".into(), Value::Null);
                    m.insert("enabled".into(), json!(w.enabled as i64));
                    m.insert("run_count".into(), json!(0));
                    m.insert(
                        "schedule_expr".into(),
                        if w.expr.is_empty() { Value::Null } else { json!(w.expr) },
                    );
                    if !w.when.is_empty() {
                        m.insert("when".into(), json!(w.when));
                    }
                    if let Some(max) = w.max_runs {
                        m.insert("max_runs".into(), json!(max));
                    }
                    if !w.until.is_empty() {
                        m.insert("until".into(), json!(w.until));
                    }
                    m.insert("watch".into(), json!(0));
                    m.insert("watch_timeout".into(), json!(120));
                    m.insert("done_action".into(), json!("disable"));
                    m.insert("trigger_cooldown".into(), json!(120));
                    m.insert("created".into(), json!(now_ts));
                    m.insert("updated".into(), json!(now_ts));
                    m.insert("deleted".into(), Value::Null);
                    let id = sch::mint_schedule_id(conn)?;
                    m.insert("id".into(), json!(id));
                    sch::insert_schedule(conn, &sch::DurableSchedule::from_map(m))?;
                }
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await;
        if let Err(e) = res {
            errors.push(json!({"kind": "schedule", "error": e.to_string()}));
        }
    }

    // ---- cards: create the absent initial board issues ---------------------
    if !card_writes.is_empty() {
        let cards = card_writes;
        let res = state
            .store
            .write_async(move |conn| {
                let now = chrono::Utc::now().timestamp();
                for (worker, title, desc, status, itype, epic) in &cards {
                    // Re-check inside the write so a concurrent apply cannot
                    // both create the same (worker,title).
                    let exists: bool = conn
                        .query_row(
                            "SELECT 1 FROM issues WHERE session=?1 AND title=?2 \
                             AND deleted IS NULL AND COALESCE(archived,0)=0 LIMIT 1",
                            rusqlite::params![worker, title],
                            |_| Ok(true),
                        )
                        .optional()?
                        .unwrap_or(false);
                    if exists {
                        continue;
                    }
                    let new = crate::db::board_store::NewIssue {
                        acceptance_criteria: None,
                        next_action: None,
                        title: title.clone(),
                        desc: desc.clone(),
                        status: status.clone(),
                        session: Some(worker.clone()),
                        item_type: itype.clone(),
                        creator: "env-apply".into(),
                        owner_type: "agent".into(),
                        due: None,
                        due_time: None,
                        reviewer: None,
                        shepherd: None,
                        gate: vec![],
                        depends_on: vec![],
                        tags: vec![],
                        // Not an ask: this producer files ordinary cards.
                        ask_type: None,
                        ask_question: None,
                        ask_unblocks: None,
                        ask_actor: None,
                        // AF-367: seeded by a fleet-config apply, not authored by anyone.
                        source: Some("config".into()),
                        requested_by: None,
                        callback_session: None,
                        callback_prompt: None,
                    };
                    let row = crate::db::board_store::create_issue(conn, &new, now)?;
                    if !epic.is_empty() {
                        conn.execute(
                            "UPDATE issues SET epic=?1 WHERE id=?2",
                            rusqlite::params![epic, row.id],
                        )?;
                    }
                }
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await;
        if let Err(e) = res {
            errors.push(json!({"kind": "card", "error": e.to_string()}));
        }
    }

    // ---- messages: posted in Messages, idempotent by (conversation, text)
    for (m, target) in spec.messages.iter().zip(msg_targets) {
        let (Some(target), text) = (target, m.text.trim()) else { continue };
        if text.is_empty() {
            continue;
        }
        for (conv, outcome) in super::conversations::seed_post(&state, &m.from, &target, text).await {
            if let Err(e) = outcome {
                tracing::warn!(target: "env_apply", conv = %conv, error = %e, verdict = "env_apply_message_refused",
                    "env-apply message was not posted");
                errors.push(json!({"kind": "message", "conv": conv, "error": e}));
            }
        }
    }

    // ---- columns: upsert board statuses --------------------------------------
    if !column_writes.is_empty() {
        let cols = column_writes;
        let res = state
            .store
            .write_async(move |conn| {
                for (id, label, position, gate, mode) in &cols {
                    conn.execute(
                        "INSERT INTO statuses (id, label, position, is_builtin) VALUES (?1, ?2, ?3, 0) \
                         ON CONFLICT(id) DO NOTHING",
                        rusqlite::params![id, label, position],
                    )?;
                    if let Some(l) = label {
                        conn.execute(
                            "UPDATE statuses SET label=?1 WHERE id=?2",
                            rusqlite::params![l, id],
                        )?;
                    }
                    if let Some(p) = position {
                        conn.execute(
                            "UPDATE statuses SET position=?1 WHERE id=?2",
                            rusqlite::params![p, id],
                        )?;
                    }
                    if let Some(g) = gate {
                        conn.execute(
                            "UPDATE statuses SET gate=?1, gate_custom=1 WHERE id=?2",
                            rusqlite::params![g, id],
                        )?;
                    }
                    if let Some(m) = mode {
                        conn.execute(
                            "UPDATE statuses SET mode=?1 WHERE id=?2",
                            rusqlite::params![m, id],
                        )?;
                    }
                }
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await;
        if let Err(e) = res {
            errors.push(json!({"kind": "column", "error": e.to_string()}));
        }
    }

    // ---- global: merge into server.env --------------------------------------
    if !global_writes.is_empty() {
        let path = home.join("server.env");
        let updates: Vec<(String, Option<String>)> = global_writes.into_iter().map(|(k, v)| (k, Some(v))).collect();
        if let Err(e) = crate::api::session_verbs::EnvFile::merge_plain(&path, &updates) {
            errors.push(json!({"kind": "global", "error": e.to_string()}));
        }
    }

    // ---- skins: write to prefs ----------------------------------------------
    if !skin_writes.is_empty() {
        let skins = skin_writes;
        let res = state
            .store
            .write_async(move |conn| {
                for (key, want) in &skins {
                    conn.execute(
                        "INSERT INTO prefs (key, value) VALUES (?1, ?2) \
                         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                        rusqlite::params![key, want],
                    )?;
                }
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await;
        if let Err(e) = res {
            errors.push(json!({"kind": "skin", "error": e.to_string()}));
        }
    }

    // ---- scope env: merge into the right env file ---------------------------
    for (level, name, changes) in &scope_env_writes {
        let path = match level.as_str() {
            "global" => home.join("amux.env"),
            "group" => {
                let p = home.join("env");
                if let Err(e) = std::fs::create_dir_all(&p) {
                    tracing::warn!(target: "env_apply", path = %p.display(), error = %e, "scope env dir create failed");
                }
                p.join(format!("{name}.env"))
            }
            _ => home.join("sessions").join(format!("{name}.env")),
        };
        let opts: Vec<(String, Option<String>)> = changes.iter().map(|(k, v)| (k.clone(), Some(v.clone()))).collect();
        if let Err(e) = crate::api::session_verbs::EnvFile::merge_plain(&path, &opts) {
            errors.push(json!({"kind": "scope_env", "level": level, "name": name, "error": e.to_string()}));
        }
    }

    // ---- scope skins: write to prefs ----------------------------------------
    if !scope_skin_writes.is_empty() {
        let skins = scope_skin_writes;
        let res = state
            .store
            .write_async(move |conn| {
                for (key, want, _tag) in &skins {
                    conn.execute(
                        "INSERT INTO prefs (key, value) VALUES (?1, ?2) \
                         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                        rusqlite::params![key, want],
                    )?;
                }
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await;
        if let Err(e) = res {
            errors.push(json!({"kind": "scope_skin", "error": e.to_string()}));
        }
    }

    Json(json!({
        "applied": true,
        "report": report,
        "errors": errors,
    }))
    .into_response()
}

// ---- helpers ---------------------------------------------------------------

/// Is the document JSON (true) or YAML (false)? None for any other type. The
/// form types a web page can send across sites without a preflight are refused.
fn spec_is_json(content_type: &str) -> Option<bool> {
    match content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "application/json" => Some(true),
        "text/yaml" | "application/x-yaml" => Some(false),
        _ => None,
    }
}

/// The folders a document may seed files in: the `dir` of each worker it
/// declares, with links resolved. The filesystem root is no folder of anyone's.
fn file_roots(workers: &[WorkerSpec]) -> Vec<std::path::PathBuf> {
    workers.iter()
        .map(|w| std::path::Path::new(w.dir.trim()))
        .filter(|d| d.is_absolute())
        .map(super::fs::resolve_nonstrict)
        .filter(|d| d.parent().is_some())
        .collect()
}

/// Where a seeded file really lands, links resolved, or why it is refused: it
/// must be inside a folder this document declares and outside the amux home,
/// and never on the file routes' own sensitive list.
fn seed_path(roots: &[std::path::PathBuf], home: &std::path::Path, p: &str) -> Result<std::path::PathBuf, String> {
    let path = super::fs::resolve_nonstrict(std::path::Path::new(p));
    let folded = |p: &std::path::Path| std::path::PathBuf::from(super::fs::fold_macos_path(p));
    let at = folded(&path);
    if at.starts_with(folded(&super::fs::resolve_nonstrict(home))) || !super::fs::is_path_allowed(&path) {
        return Err("an environment may not write inside the amux home or to a protected path".into());
    }
    if !roots.iter().any(|r| path.starts_with(r) && path != *r) {
        return Err("the file must be inside the `dir` of a worker this environment declares".into());
    }
    Ok(path)
}

fn bad(msg: String) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response()
}

fn sanitize(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// The env-file body a worker spec produces (K="V" lines, no volatile header).
fn render_worker_env(w: &WorkerSpec) -> String {
    let mut pairs: Vec<(&str, String)> = vec![];
    if !w.dir.is_empty() {
        pairs.push(("CC_DIR", w.dir.clone()));
    }
    if !w.groups.is_empty() {
        pairs.push(("CC_TAGS", w.groups.join(",")));
    }
    if !w.desc.is_empty() {
        pairs.push(("CC_DESC", w.desc.clone()));
    }
    let provider = if w.provider.is_empty() {
        "claude".to_string()
    } else {
        w.provider.clone()
    };
    if provider != "claude" {
        pairs.push(("CC_PROVIDER", provider.clone()));
    }
    if !w.model.is_empty() {
        // Model wiring is provider-shaped. Agent CLIs (claude/codex/gemini) take
        // `--model X` as a flag so it rides in CC_FLAGS. Ollama is launched via
        // `codex --oss --local-provider ollama --model <model>`; the model name
        // lives in CC_MODEL and session_verbs.rs builds the `--model` flag from
        // it, so we keep writing CC_MODEL here rather than injecting into CC_FLAGS.
        if provider == "ollama" {
            pairs.push(("CC_MODEL", w.model.clone()));
        } else {
            pairs.push(("CC_FLAGS", format!("--model {}", w.model)));
        }
    }
    pairs
        .iter()
        .map(|(k, v)| format!("{k}=\"{v}\""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// True if the existing env file's body (ignoring the `# updated:` header)
/// already equals `content` — so a re-apply reports "unchanged", not "update".
fn same_env_body(path: &std::path::Path, content: &str) -> bool {
    let Ok(existing) = std::fs::read_to_string(path) else {
        return false;
    };
    let strip = |s: &str| -> String {
        s.lines()
            .filter(|l| !l.trim_start().starts_with("# updated:"))
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    strip(&existing) == strip(content)
}

/// Write the env file the same way create_session_legacy does: `# updated:`
/// header, 0600, atomic rename.
fn write_env_atomic(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let out = format!(
        "# updated: {}\n{}\n",
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.6f"),
        body
    );
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("env"),
        std::process::id()
    ));
    {
        let mut f = std::fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(out.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::sessions_legacy::worker_model_env;

    /// mixpeek-security, 2026-12-18: a seeded file lands only in a folder the
    /// same document declares, after links, and never in the amux home.
    #[test]
    fn a_seeded_file_stays_in_a_declared_folder_and_out_of_the_amux_home() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let (work, home, other) = (base.join("work"), base.join("work/.amux"), base.join("other"));
        for p in [&work, &home, &other] { std::fs::create_dir_all(p).unwrap(); }
        std::os::unix::fs::symlink(&other, work.join("link")).unwrap();
        let spec = |dir: &str| serde_json::from_value::<WorkerSpec>(json!({"name": "w", "dir": dir})).unwrap();
        let roots = file_roots(&[spec(work.to_str().unwrap()), spec("/"), spec("relative"), spec("")]);
        assert_eq!(roots, vec![work.clone()], "the root, a relative folder and no folder declare nothing");
        let ok = |p: std::path::PathBuf| seed_path(&roots, &home, p.to_str().unwrap()).is_ok();
        assert!(ok(work.join("docs/new/a.md")), "a folder not made yet");
        for p in [other.join("a.md"), work.join("../other/a.md"), work.join("link/a.md"), home.join("server.env"),
            work.join(".AMUX/server.env"), work.clone(), base.join("workshop/a.md")] {
            assert!(!ok(p.clone()), "{}", p.display());
        }
        assert!(seed_path(&[], &home, work.join("a.md").to_str().unwrap()).is_err(), "nothing declared");
    }

    #[test]
    fn only_a_json_or_yaml_document_is_read() {
        assert_eq!(spec_is_json("application/json; charset=utf-8"), Some(true));
        assert_eq!(spec_is_json("text/yaml"), Some(false));
        assert_eq!(spec_is_json("application/x-yaml"), Some(false));
        for t in ["", "text/plain", "application/x-www-form-urlencoded", "multipart/form-data", "text/plain; a=json"] {
            assert_eq!(spec_is_json(t), None, "{t}");
        }
    }

    /// Neither no proof nor a worker's name is the owner, an admin worker's
    /// name and a dry run included, and the answer comes before the body is read.
    #[tokio::test]
    async fn an_environment_is_applied_by_the_owner_alone() {
        use crate::api::human_proof::{test_override, Mode, OWNER_PROOF_HEADER};
        use tower::ServiceExt;
        let d = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(d.path());
        std::fs::create_dir_all(d.path().join("sessions")).unwrap();
        std::fs::write(d.path().join("sessions/boss.env"), "CC_TAGS=admin\n").unwrap();
        let _o = test_override::set(Mode::Report, true);
        let work = std::fs::canonicalize(d.path()).unwrap().parent().unwrap().join(format!("w-{}", ulid::Ulid::new()));
        let app = routes().with_state(crate::api::standing_approvals::tests::test_state());
        let send = |owner: bool, who: Option<&str>, q: &str, ct: &str, body: String| {
            let mut b = axum::http::Request::builder().method("POST").uri(format!("/apply{q}")).header("content-type", ct);
            if owner { b = b.header(OWNER_PROOF_HEADER, "1"); }
            if let Some(w) = who { b = b.header("x-amux-session", w); }
            let app = app.clone();
            async move { app.oneshot(b.body(axum::body::Body::from(body)).unwrap()).await.unwrap().status() }
        };
        for q in ["", "?dry_run=1"] {
            for (owner, who) in [(false, None), (false, Some("boss")), (true, Some("boss"))] {
                assert_eq!(send(owner, who, q, "application/json", "not json".into()).await, StatusCode::FORBIDDEN, "{who:?} {q}");
            }
        }
        assert_eq!(send(true, None, "", "text/plain", "{}".into()).await, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let spec = json!({"workers": [{"name": "seeded", "dir": work}], "files": [
            {"path": work.join("a.md"), "content": "in"}, {"path": d.path().join("server.env"), "content": "out"}]});
        assert_eq!(send(true, None, "", "application/json", spec.to_string()).await, StatusCode::OK);
        assert_eq!(std::fs::read_to_string(work.join("a.md")).unwrap(), "in");
        assert!(!d.path().join("server.env").exists(), "never inside the amux home");
        std::fs::remove_dir_all(&work).unwrap();
    }

    // Pull the value of a CC_ key out of render_worker_env's `K="V"` body.
    fn env_val(body: &str, key: &str) -> String {
        for line in body.lines() {
            if let Some(rest) = line.strip_prefix(&format!("{key}=\"")) {
                return rest.trim_end_matches('"').to_string();
            }
        }
        String::new()
    }

    /// AF-58 (AMUX-3182 review, amux-frustrations): 0d809ff's commit message and
    /// worker_model_env's own doc-comment claim it "cannot drift from
    /// env_config::render", but nothing enforced that: both functions were
    /// private and the property was two comments agreeing (ethos rule 6: grep
    /// for the thing the docstring promises). This makes the promise a CHECK:
    /// the create path (worker_model_env) and the env-apply path
    /// (render_worker_env) must produce the SAME provider-shaped model wiring.
    ///
    /// Scoped to the inputs both routes accept: no explicit flags and no
    /// create-only default model, because render_worker_env has neither concept.
    /// That single remaining divergence (ollama + explicit CC_FLAGS carrying
    /// --model) is deliberately NOT asserted here; it is caught at launch by
    /// the ollama start-arm WARN (session_verbs.rs), which the review confirmed
    /// is load-bearing for exactly that shape.
    #[test]
    fn create_path_and_render_agree_on_provider_model_wiring() {
        for (provider, model) in [
            ("ollama", "qwen3.8:27b"),
            ("ollama", "qwen2.5vl:7b"),
            ("codex", "gpt-5.5"),
            ("claude", "opus"),
            ("gemini", "gemini-2.5-pro"),
            ("ollama", ""),
            ("claude", ""),
        ] {
            let spec = WorkerSpec {
                provider: provider.to_string(),
                model: model.to_string(),
                ..Default::default()
            };
            let rendered = render_worker_env(&spec);
            let render_cc_model = env_val(&rendered, "CC_MODEL");
            let render_cc_flags = env_val(&rendered, "CC_FLAGS");

            // Same inputs, no explicit flags, no default, the subset
            // render_worker_env is limited to.
            let (create_cc_flags, create_cc_model, _) = worker_model_env(provider, model, "", "");

            assert_eq!(
                render_cc_model, create_cc_model,
                "CC_MODEL disagrees for {provider}/{model:?}: render={render_cc_model:?} create={create_cc_model:?}"
            );
            assert_eq!(
                render_cc_flags, create_cc_flags,
                "CC_FLAGS disagrees for {provider}/{model:?}: render={render_cc_flags:?} create={create_cc_flags:?}"
            );
        }
        // Positive control: the routes MUST diverge if worker_model_env's ollama
        // branch is lost. Simulate that drift by asking the create helper for the
        // claude-shaped wiring of an ollama model, which pins --model in CC_FLAGS,
        // which is exactly what render does NOT do for ollama. If this ever
        // matched, the agreement assertions above would be vacuous.
        let (drift_flags, drift_model, _) = worker_model_env("claude", "qwen3.8:27b", "", "");
        let ollama_render = render_worker_env(&WorkerSpec {
            provider: "ollama".into(),
            model: "qwen3.8:27b".into(),
            ..Default::default()
        });
        assert_ne!(
            drift_flags,
            env_val(&ollama_render, "CC_FLAGS"),
            "control: claude-shaped wiring must differ from ollama render CC_FLAGS"
        );
        assert!(
            drift_model.is_empty(),
            "control: claude path yields no CC_MODEL"
        );
    }
}
