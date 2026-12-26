//! Named clearance signals (AMUX-5237).
//!
//! A card can wait on a NAMED signal, and any lane can raise that signal with
//! one call. Raising it records who raised it and when, clears the wait on
//! every card parked on that name, and wakes each owning lane through the
//! normal steering queue with a short message naming the signal, the raiser
//! and the note.
//!
//! WHY THIS EXISTS. Two measured stalls in the 2026-09-26 fleet review
//! (docs/fleet-stall-review-2026-09-26.md, finding 4):
//!
//! - gs-3-bucket-objects waited on mvs-infra's "30-minute clearance" by
//!   regex-polling mvs-infra's peek history, and the regex fired a false
//!   positive. A pane is prose and a clearance is a fact; scraping one for the
//!   other has no correct implementation.
//! - mixpeek-frustrations held ~145 cards for a peer approval that
//!   mixpeek-general had already given, in prose, in a message nothing parsed.
//!
//! Both are the same shape: a lane that genuinely cannot proceed until another
//! actor does something, and no durable place for "it is done" to land.
//!
//! THE WAIT IS STORED IN `blocked_on`, AS `signal:<name>`. No new column. The
//! field already means "this card is waiting for something", and every
//! consumer that matters already honours it: board-drive pickup and backlog
//! drain skip it, `ready` excludes it, a blocked `doing` card is parked to
//! backlog so it stops holding WIP. A second field would have needed every one
//! of those consumers taught about it, and the one that was missed would have
//! dispatched a waiting card. The only consumer that must treat it differently
//! is blocker recovery, which exists to talk a lane OUT of free-text peer
//! waits; a named signal has its own clearing mechanism, so recovery skips it
//! (see `board_drive::blocker_recoveries_with_policy`).
//!
//! THE WAIT IS ALWAYS ON THE WAITER'S OWN CARD. Workers must not create
//! cross-worker `depends_on` edges (docs/worker-owned-board-contract.md), and
//! this does not reopen that door: a worker may park only its own card on a
//! signal (enforced in `board::patch_item`). The raiser names a SIGNAL, never a
//! card, so raising cannot touch any card nobody chose to park on that name.
//!
//! A signal is for an event another actor produces (a clearance, an approval,
//! an external window closing). It is not a way to wait on missing
//! implementation you could build yourself; the board contract still says to
//! own that.

use super::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::db::board_store as bs;
use crate::db::{PendingEvent, WriteOutcome};
use amux_core::revision::{EntityType, MutationKind};

/// The `blocked_on` prefix that marks a named signal wait.
pub(crate) const SIGNAL_PREFIX: &str = "signal:";

/// Kill switch for the wake message (worker > group > global, process env
/// wins). Default ON. Scoped to the RECIPIENT lane: the owner of a lane that
/// should not be woken turns it off there. Clearing the wait is not gated:
/// that is the meaning of raising the signal, and a wait that a raise cannot
/// clear would leave the card parked forever.
pub(crate) const WAKE_KEY: &str = "AMUX_SIGNAL_WAKE";

/// The steering guard wake messages carry. Non-empty on purpose: it makes the
/// wake an AUTOMATED producer, so the steering chokepoint refuses it into a
/// paused or isolated lane exactly as it refuses every other automation.
pub(crate) const WAKE_GUARD: &str = "signal-wake";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_signals))
        .route("/{name}", get(get_signal).post(raise_signal))
}

pub fn subscription_routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_subscriptions).post(create_subscription))
        .route(
            "/{id}",
            get(get_subscription)
                .patch(update_subscription)
                .delete(delete_subscription),
        )
        .route("/emit", axum::routing::post(emit_custom_signal))
        .route("/fires", get(list_fires))
        .route("/catalog", get(event_catalog))
        .route("/events", get(recent_events))
}

/// A signal name: 1-64 chars of `[a-z0-9._-]`, starting with a letter or
/// digit. Lowercase only, so `MVS-Reflip-Clear` and `mvs-reflip-clear` cannot
/// be two signals that each think the other was never raised.
pub(crate) fn valid_signal_name(name: &str) -> bool {
    let n = name.len();
    (1..=64).contains(&n)
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// Normalise a caller-supplied name: trimmed and lowercased. Validation runs
/// on the result, so the canonical form is the only one ever stored.
pub(crate) fn normalize_signal_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// What a `blocked_on` value says about signals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SignalWait {
    /// Ordinary free-text block (or empty): not a signal wait.
    NotASignal,
    /// Starts with `signal:` but the name is unusable. Refused at write time,
    /// because a malformed name is a wait no raise could ever clear.
    Invalid(String),
    /// A well-formed wait on this canonical name.
    Valid(String),
}

pub(crate) fn parse_signal_wait(blocked_on: &str) -> SignalWait {
    let t = blocked_on.trim();
    let Some(rest) = t
        .get(..SIGNAL_PREFIX.len())
        .filter(|p| p.eq_ignore_ascii_case(SIGNAL_PREFIX))
        .map(|_| &t[SIGNAL_PREFIX.len()..])
    else {
        return SignalWait::NotASignal;
    };
    let name = normalize_signal_name(rest);
    if valid_signal_name(&name) {
        SignalWait::Valid(name)
    } else {
        SignalWait::Invalid(name)
    }
}

/// The signal a card is waiting on, if its `blocked_on` is a valid signal wait.
pub(crate) fn signal_wait_name(blocked_on: Option<&str>) -> Option<String> {
    match parse_signal_wait(blocked_on.unwrap_or("")) {
        SignalWait::Valid(name) => Some(name),
        _ => None,
    }
}

/// The own-card rule, pure. `caller` is the verified worker lane ("" for the
/// owner or a verified local member, who may park any card). A worker may
/// park only a card on its own board.
pub(crate) fn wait_owner_refusal(caller: &str, card_session: Option<&str>) -> Option<Value> {
    if caller.is_empty() || card_session == Some(caller) {
        return None;
    }
    Some(json!({
        "error": "a worker may wait on a signal only on its OWN card",
        "code": "signal_wait_not_own_card",
        "caller": caller,
        "card_owner": card_session,
        "how_to_fix": "park the card on your own board that needs the signal (amux signal wait <your-card> <name>). \
                       Waiting on another worker's card is the cross-worker dependency edge the board contract forbids.",
    }))
}

/// The wake message a lane receives. Short on purpose: it has to be read
/// mid-flight by a lane that was parked, and it names the three facts that
/// lane needs (which signal, who, what they said) plus the cards it frees.
pub(crate) fn wake_message(
    signal: &str,
    raiser: &str,
    raised_at_iso: &str,
    note: &str,
    cards: &[(String, String)],
) -> String {
    let who = if raiser.is_empty() {
        "the owner"
    } else {
        raiser
    };
    let note_line = if note.trim().is_empty() {
        "No note was given.".to_string()
    } else {
        format!("Note: {}", note.trim())
    };
    let list = cards
        .iter()
        .map(|(id, title)| format!("- {id}: {title}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "[amux signal] `{signal}` was raised by {who} at {raised_at_iso}.\n{note_line}\n\n\
         The wait on {n} of your card(s) is cleared (blocked_on emptied):\n{list}\n\n\
         Pick the work back up (amux board doing <ID>). If this raise is not the event you were \
         waiting for, park the card again with amux signal wait <ID> {signal}.",
        n = cards.len(),
    )
}

/// Resolve [`WAKE_KEY`] for one recipient lane. Same ladder as
/// `board_drive::dispatch_backlog_when_idle_in`: process env wins, then
/// worker > group > global scope files, default ON.
pub(crate) fn wake_enabled_in(home: &std::path::Path, lane: &str, process: Option<&str>) -> bool {
    fn is_off(v: &str) -> bool {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    }
    if let Some(v) = process.filter(|v| !v.trim().is_empty()) {
        return !is_off(v);
    }
    crate::api::session_verbs::scoped_setting_in(home, lane, WAKE_KEY)
        .as_deref()
        .map(|v| !is_off(v))
        .unwrap_or(true)
}

fn wake_enabled(lane: &str) -> bool {
    let process = crate::environment::process(WAKE_KEY);
    wake_enabled_in(&crate::api::session_verbs::home(), lane, process.as_deref())
}

/// The emitter of an event whose caller showed no identity and no owner bearer.
const UNATTRIBUTED_EMITTER: &str = "unattributed";

fn actor_of(headers: &HeaderMap) -> String {
    super::org::local_member_actor(headers)
        .map(str::to_string)
        .unwrap_or_else(|| crate::api::groups::hdr_worker(headers))
        .trim()
        .chars()
        .take(64)
        .collect()
}

fn reply(code: StatusCode, v: Value) -> Response {
    (code, Json(v)).into_response()
}

fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| ts.to_string())
}

pub(crate) fn ensure_signal_table(conn: &Connection) -> rusqlite::Result<()> {
    // The migration creates it; this keeps a store opened by an older binary's
    // test fixture (or a DB restored from before 0088) from 500ing the verb.
    conn.execute_batch(include_str!("../../migrations/0089_board_signals.sql"))
}

/// Cards currently parked on `name`: live (not deleted, archived or terminal).
fn waiting_cards(conn: &Connection, name: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM issues WHERE lower(trim(blocked_on)) = ?1 AND deleted IS NULL \
         AND COALESCE(archived,0)=0 AND status NOT IN ('done','verified','discarded') \
         ORDER BY id",
    )?;
    let rows = stmt.query_map([format!("{SIGNAL_PREFIX}{name}")], |r| {
        r.get::<_, String>(0)
    })?;
    rows.collect()
}

/// Every live signal wait, grouped by name.
fn all_waits(conn: &Connection) -> rusqlite::Result<BTreeMap<String, Vec<Value>>> {
    let mut stmt = conn.prepare(
        "SELECT id, COALESCE(session,''), title, blocked_on FROM issues \
         WHERE lower(trim(blocked_on)) LIKE 'signal:%' AND deleted IS NULL \
         AND COALESCE(archived,0)=0 AND status NOT IN ('done','verified','discarded') ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in rows {
        let (id, session, title, blocked) = row?;
        if let Some(name) = signal_wait_name(Some(&blocked)) {
            out.entry(name)
                .or_default()
                .push(json!({"card": id, "session": session, "title": title}));
        }
    }
    Ok(out)
}

fn raise_rows(conn: &Connection, name: Option<&str>, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let sql =
        "SELECT id, name, raised_by, raised_at, COALESCE(note,''), cleared FROM board_signals \
               WHERE (?1 IS NULL OR name = ?1) ORDER BY raised_at DESC, id DESC LIMIT ?2";
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(rusqlite::params![name, limit], |r| {
        let cleared: String = r.get(5)?;
        let raised_at: i64 = r.get(3)?;
        Ok(json!({
            "id": r.get::<_, i64>(0)?,
            "name": r.get::<_, String>(1)?,
            "raised_by": r.get::<_, String>(2)?,
            "raised_at": raised_at,
            "raised_at_iso": iso(raised_at),
            "note": r.get::<_, String>(4)?,
            "cleared": serde_json::from_str::<Value>(&cleared).unwrap_or(Value::Null),
        }))
    })?;
    rows.collect()
}

#[derive(serde::Deserialize, Default)]
pub struct ListQuery {
    limit: Option<i64>,
}

/// `GET /api/signals` — recent raises (newest first) and every live wait.
async fn list_signals(State(state): State<AppState>, Query(q): Query<ListQuery>) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 1000);
    let res = state
        .store
        .read_async(move |conn| {
            ensure_signal_table(conn)?;
            let total: i64 =
                conn.query_row("SELECT COUNT(*) FROM board_signals", [], |r| r.get(0))?;
            Ok((raise_rows(conn, None, limit)?, total, all_waits(conn)?))
        })
        .await;
    match res {
        Ok((raises, total, waits)) => reply(
            StatusCode::OK,
            // `raises_total` is the population `raises` was cut from, so a
            // capped list says it is capped.
            json!({"raises": raises, "raises_total": total, "limit": limit, "waits": waits}),
        ),
        Err(e) => reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": e.to_string()}),
        ),
    }
}

/// `GET /api/signals/{name}` — the raise history for one name and the cards
/// currently waiting on it. `amux signal wait` reads this to warn when the
/// signal was already raised (the event may have happened before the wait).
async fn get_signal(State(state): State<AppState>, Path(raw): Path<String>) -> Response {
    let name = normalize_signal_name(&raw);
    if !valid_signal_name(&name) {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid signal name", "name": raw, "rule": "1-64 chars of [a-z0-9._-], starting with a letter or digit"}),
        );
    }
    let n = name.clone();
    let res = state
        .store
        .read_async(move |conn| {
            ensure_signal_table(conn)?;
            let raises = raise_rows(conn, Some(&n), 20)?;
            let waits = all_waits(conn)?.remove(&n).unwrap_or_default();
            Ok((raises, waits))
        })
        .await;
    match res {
        Ok((raises, waits)) => reply(
            StatusCode::OK,
            json!({"name": name, "last_raised": raises.first().cloned(), "raises": raises, "waiting": waits}),
        ),
        Err(e) => reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": e.to_string()}),
        ),
    }
}

/// What the raise transaction produced, for the delivery step after it.
struct Raised {
    id: i64,
    at: i64,
    /// (card id, title, owning lane)
    cleared: Vec<(String, String, String)>,
}

/// `POST /api/signals/{name}` with `{"note": "..."}` — raise the signal.
async fn raise_signal(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let name = normalize_signal_name(&raw);
    if !valid_signal_name(&name) {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid signal name", "name": raw, "rule": "1-64 chars of [a-z0-9._-], starting with a letter or digit"}),
        );
    }
    let note: String = body
        .as_ref()
        .and_then(|Json(b)| b.get("note"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(2000)
        .collect();
    let raiser = actor_of(&headers);
    let raised = match raise_in_store(&state.store, &name, &raiser, &note).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(target: "amux::signals", signal = %name, raiser = %raiser,
                verdict = "signal_raise_failed", error = %e, "signal raise could not be recorded");
            return reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            );
        }
    };

    // Group the freed cards by lane: one wake per lane per raise, never one
    // per card, so a lane with ten parked cards gets one message.
    let mut by_lane: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (id, title, lane) in &raised.cleared {
        by_lane
            .entry(lane.clone())
            .or_default()
            .push((id.clone(), title.clone()));
    }
    let at_iso = iso(raised.at);
    let mut woken = Vec::new();
    for (lane, cards) in &by_lane {
        let verdict: String = if lane.is_empty() {
            "no_owner".into()
        } else if lane == &raiser {
            // The raiser already knows; waking it would spend a turn on news.
            "raiser_is_owner".into()
        } else if !wake_enabled(lane) {
            "wake_disabled".into()
        } else {
            let text = wake_message(&name, &raiser, &at_iso, &note, cards);
            // Stable id per (raise, lane): a retried delivery or a re-run of
            // this handler for the same raise cannot queue a second copy.
            let stable = format!("signal-wake:{}:{lane}", raised.id);
            match crate::api::session_verbs::steer_enqueue_idempotent(
                &state, lane, &text, WAKE_GUARD, &raiser, &stable,
            )
            .await
            {
                Ok(_) => "queued".into(),
                Err(reason) => format!("refused:{reason}"),
            }
        };
        tracing::info!(target: "amux::signals", signal = %name, raise_id = raised.id,
            lane = %lane, cards = cards.len(), verdict = %verdict, measured = true,
            n_considered = cards.len(), "signal wake");
        woken.push(json!({
            "session": lane,
            "cards": cards.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "delivery": verdict,
        }));
    }
    tracing::info!(target: "amux::signals", signal = %name, raise_id = raised.id,
        raiser = %raiser, cleared = raised.cleared.len(), lanes = by_lane.len(),
        verdict = if raised.cleared.is_empty() { "raised_no_waiters" } else { "raised_and_cleared" },
        measured = true, n_considered = raised.cleared.len(), "signal raised");
    reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "id": raised.id,
            "name": name,
            "raised_by": if raiser.is_empty() { Value::Null } else { json!(raiser) },
            "raised_at": raised.at,
            "raised_at_iso": at_iso,
            "note": note,
            "cleared": raised.cleared.iter().map(|(id, _, lane)| json!({"card": id, "session": lane})).collect::<Vec<_>>(),
            "woken": woken,
        }),
    )
}

/// The raise transaction: record the raise, then clear every card parked on
/// the name, in ONE write so a card cannot be cleared by a raise that was
/// never recorded (or recorded by one that cleared nothing it should have).
async fn raise_in_store(
    store: &crate::db::SharedStore,
    name: &str,
    raiser: &str,
    note: &str,
) -> anyhow::Result<Raised> {
    let slot: Arc<Mutex<Option<Raised>>> = Arc::new(Mutex::new(None));
    let slot_w = slot.clone();
    let (name_w, raiser_w, note_w) = (name.to_string(), raiser.to_string(), note.to_string());
    store
        .write_async(move |conn| {
            ensure_signal_table(conn)?;
            let now = chrono::Utc::now().timestamp();
            let stamp = chrono::Local::now().format("%H:%M").to_string();
            let who = if raiser_w.is_empty() { "api-anonymous" } else { raiser_w.as_str() };
            let mut events = Vec::new();
            let mut cleared = Vec::new();
            for id in waiting_cards(conn, &name_w)? {
                let Some(mut row) = bs::get_issue(conn, &id)? else { continue };
                row.blocked_on = None;
                row.updated = now;
                row.rev += 1;
                row.version += 1;
                let note_part = if note_w.is_empty() { String::new() } else { format!(": {note_w}") };
                row.log = Some(bs::append_log(
                    row.log.as_deref(),
                    &stamp,
                    &format!("signal {name_w} raised by {who}{note_part}; wait cleared"),
                ));
                bs::save_patched(conn, &mut row)?;
                events.push(PendingEvent {
                    entity_type: EntityType::Task,
                    entity_id: row.id.clone(),
                    mutation: MutationKind::Updated,
                    payload: Some(row.snapshot()),
                });
                cleared.push((row.id.clone(), row.title.clone(), row.session.clone().unwrap_or_default()));
            }
            let cleared_json = json!(cleared
                .iter()
                .map(|(id, _, lane)| json!({"card": id, "session": lane}))
                .collect::<Vec<_>>())
            .to_string();
            conn.execute(
                "INSERT INTO board_signals (name, raised_by, raised_at, note, cleared) VALUES (?1,?2,?3,?4,?5)",
                rusqlite::params![name_w, who, now, note_w, cleared_json],
            )?;
            let id = conn.last_insert_rowid();
            *slot_w.lock().unwrap_or_else(|p| p.into_inner()) = Some(Raised { id, at: now, cleared });
            Ok(WriteOutcome { applied: true, events })
        })
        .await?;
    let raised = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    raised.ok_or_else(|| anyhow::anyhow!("signal raise wrote nothing"))
}

// ---------------------------------------------------------------------------
// Signal subscriptions: event-driven worker coordination
// ---------------------------------------------------------------------------

pub(crate) fn ensure_subscription_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(include_str!(
        "../../migrations/0130_signal_subscriptions.sql"
    ))?;
    super::event_subs::ensure_columns(conn)
}

/// A new subscription. Either the engine's own fields (`pattern` and
/// `action`), or `criteria` in plain words, which the server compiles into a
/// pattern and a filter against the event catalog (`event_subs::compile`).
/// `dry_run` compiles and backtests without saving.
#[derive(serde::Deserialize, Clone, Debug, Default)]
struct NewSubscription {
    #[serde(default)]
    name: String,
    #[serde(default)]
    pattern: String,
    #[serde(default)]
    source_filter: String,
    #[serde(default)]
    session_filter: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    action_target: String,
    #[serde(default)]
    action_template: String,
    #[serde(default = "default_dedupe")]
    dedupe_window_s: i64,
    #[serde(default)]
    criteria: String,
    #[serde(default)]
    filter: Value,
    #[serde(default)]
    judge: bool,
    #[serde(default)]
    dedupe_key: String,
    #[serde(default)]
    dry_run: bool,
}

fn default_dedupe() -> i64 {
    300
}

fn valid_action(a: &str) -> bool {
    matches!(a, "send" | "board" | "schedule" | "shell" | "notify")
}

pub(crate) fn glob_matches(pattern: &str, text: &str) -> bool {
    let pat = pattern.to_ascii_lowercase();
    let txt = text.to_ascii_lowercase();
    if pat == "*" {
        return true;
    }
    if let Some(prefix) = pat.strip_suffix(".*") {
        return txt.starts_with(prefix) || txt == prefix;
    }
    if let Some(prefix) = pat.strip_suffix('*') {
        return txt.starts_with(prefix);
    }
    pat == txt
}

const SUB_COLS: &str = "id, name, pattern, source_filter, session_filter, action, action_target, \
     action_template, created_by, created_at, enabled, dedupe_window_s, last_fired_at, \
     fire_count, criteria, filter, owner, judge, dedupe_key, notify_post";

fn sub_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let filter: String = r.get(15)?;
    Ok(json!({
        "id": r.get::<_, i64>(0)?,
        "name": r.get::<_, String>(1)?,
        "pattern": r.get::<_, String>(2)?,
        "source_filter": r.get::<_, String>(3)?,
        "session_filter": r.get::<_, String>(4)?,
        "action": r.get::<_, String>(5)?,
        "action_target": r.get::<_, String>(6)?,
        "action_template": r.get::<_, String>(7)?,
        "created_by": r.get::<_, String>(8)?,
        "created_at": r.get::<_, i64>(9)?,
        "enabled": r.get::<_, i64>(10)? != 0,
        "dedupe_window_s": r.get::<_, i64>(11)?,
        "last_fired_at": r.get::<_, Option<i64>>(12)?,
        "fire_count": r.get::<_, i64>(13)?,
        "criteria": r.get::<_, String>(14)?,
        "filter": serde_json::from_str::<Value>(&filter).unwrap_or(json!({})),
        "owner": r.get::<_, String>(16)?,
        "judge": r.get::<_, i64>(17)? != 0,
        "dedupe_key": r.get::<_, String>(18)?,
        "notify_post": r.get::<_, Option<i64>>(19)?,
    }))
}

fn sub_row_to_json(conn: &Connection, id: i64) -> rusqlite::Result<Option<Value>> {
    conn.query_row(&format!("SELECT {SUB_COLS} FROM signal_subscriptions WHERE id = ?1"), [id], sub_from_row)
        .optional()
}

fn all_sub_rows(conn: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(&format!("SELECT {SUB_COLS} FROM signal_subscriptions ORDER BY id"))?;
    let rows = stmt.query_map([], sub_from_row)?;
    rows.collect()
}

use rusqlite::OptionalExtension as _;

#[derive(serde::Deserialize, Default)]
struct SubListQuery {
    owner: Option<String>,
}

async fn list_subscriptions(State(state): State<AppState>, Query(q): Query<SubListQuery>) -> Response {
    let res = state
        .store
        .read_async(move |conn| {
            ensure_subscription_tables(conn)?;
            Ok(all_sub_rows(conn)?)
        })
        .await;
    match res {
        Ok(mut subs) => {
            if let Some(o) = q.owner.filter(|o| !o.is_empty()) {
                subs.retain(|s| s["owner"].as_str() == Some(o.as_str()));
            }
            reply(StatusCode::OK, json!({"subscriptions": subs, "count": subs.len()}))
        }
        Err(e) => reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}

async fn get_subscription(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let res = state
        .store
        .read_async(move |conn| {
            ensure_subscription_tables(conn)?;
            Ok(sub_row_to_json(conn, id)?)
        })
        .await;
    match res {
        Ok(Some(sub)) => reply(StatusCode::OK, sub),
        Ok(None) => reply(StatusCode::NOT_FOUND, json!({"error": "subscription not found"})),
        Err(e) => reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}

/// A short unique-enough name from plain words: the first few words, slugged.
fn name_from(criteria: &str) -> String {
    let words: Vec<String> = criteria
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(6)
        .map(str::to_ascii_lowercase)
        .collect();
    let base = if words.is_empty() { "subscription".to_string() } else { words.join("-") };
    format!("{base}-{}", chrono::Utc::now().timestamp() % 100_000)
}

/// Who may make which subscription. The owner (no worker header): anything.
/// A worker: no `shell` (a shell command run by the server on every match is
/// the owner's to set up), and `send` only to itself.
fn refusal_for(creator: &str, action: &str, target: &str) -> Option<String> {
    if creator.is_empty() {
        return None;
    }
    if action == "shell" {
        return Some("only the owner can make a shell subscription".into());
    }
    if action == "send" && target != creator {
        return Some(format!("a worker's send subscription goes to itself ({creator}), not {target}"));
    }
    None
}

/// The steering guard of a subscription's send when the subscription is the
/// owner's, or the target worker's own (it subscribed itself). That is standing
/// configuration of the worker, like a schedule on it, so it reaches an
/// isolated worker as owner input ([`super::session_verbs::is_owner_configured_guard`]).
/// PR #584 (2026-12-24): the owner asked an isolated customer worker to draft
/// held replies to one customer's email; the worker subscribed itself, and all
/// 9 fires were refused as automation, so the customer's mail sat unanswered.
/// Outbound mail stays held for the owner's approval either way.
pub(crate) const OWN_SEND_GUARD: &str = "sub:own";

/// Whether a subscription is the owner's or its target's own. Same test as
/// [`send_sender`], which makes these sends speak as the harness.
pub(crate) fn own_subscription(owner: &str, target: &str) -> bool {
    owner.is_empty() || owner == "owner" || owner == target
}

/// Why a subscription could never deliver, or `None`. A peer's send into an
/// isolated worker is refused at every fire ([`super::session_verbs::isolation_refusal`]),
/// so it was accepted with "Subscribed" and then dropped every event it matched
/// (a worker's subscription #2, 2026-12-23: its events never reached it). The
/// owner's subscription, or the worker's own, is delivered ([`OWN_SEND_GUARD`]).
pub(crate) fn undeliverable_reason(action: &str, target: &str, target_isolated: bool, creator: &str) -> Option<String> {
    (action == "send" && target_isolated && !own_subscription(creator, target)).then(|| format!(
        "{target} is an isolated worker: amux delivers only the owner's subscriptions, or {target}'s own, into it, \
         so this one would match and send nothing. Use action notify (the owner gets it in Messages with a push), \
         have {target} subscribe itself, or turn off {target}'s isolation."
    ))
}

fn undeliverable(action: &str, target: &str, creator: &str) -> Option<String> {
    let why = undeliverable_reason(action, target, super::session_verbs::session_is_isolated(target), creator)?;
    tracing::warn!(target: "amux::signals", action, session = target, measured = true, n_considered = 1,
        verdict = "subscription_target_isolated_refused", "{why}");
    Some(why)
}

async fn create_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut body): Json<NewSubscription>,
) -> Response {
    let creator = actor_of(&headers);
    let mut compiled_view = Value::Null;
    if body.pattern.trim().is_empty() && !body.criteria.trim().is_empty() {
        let Some(client) = super::board_intake::model_client() else {
            return reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": "no helper model is configured to read the criteria; give pattern and filter instead"}));
        };
        let catalog = match state.store.read_async(|conn| Ok(super::event_subs::catalog(conn, 7)?)).await {
            Ok(c) => c,
            Err(e) => return reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
        };
        match super::event_subs::compile(client, body.criteria.clone(), catalog).await {
            Ok(c) => {
                tracing::info!(target: "amux::signals", criteria = %body.criteria, pattern = %c.pattern, filter = %c.filter,
                    judge = c.judge, measured = true, n_considered = 1, verdict = "subscription_compiled",
                    "plain words compiled to an event subscription");
                compiled_view = json!({"pattern": c.pattern, "filter": c.filter, "summary": c.summary, "judge": c.judge, "dedupe_key": c.dedupe_key});
                body.pattern = c.pattern;
                if body.filter.is_null() {
                    body.filter = c.filter;
                }
                body.judge = body.judge || c.judge;
                if body.dedupe_key.is_empty() {
                    body.dedupe_key = c.dedupe_key;
                }
            }
            Err(e) => {
                tracing::warn!(target: "amux::signals", criteria = %body.criteria, error = %e, verdict = "subscription_compile_failed",
                    "plain words did not compile to an event subscription");
                return reply(StatusCode::UNPROCESSABLE_ENTITY, json!({"error": e, "criteria": body.criteria}));
            }
        }
    }
    if body.pattern.trim().is_empty() {
        return reply(StatusCode::BAD_REQUEST, json!({"error": "pattern is required (or criteria in plain words)"}));
    }
    if body.action.is_empty() {
        // The owner is told; a worker wakes itself.
        body.action = if creator.is_empty() { "notify".into() } else { "send".into() };
    }
    if body.action_target.trim().is_empty() {
        body.action_target = if creator.is_empty() { "owner".into() } else { creator.clone() };
    }
    if body.name.trim().is_empty() {
        body.name = name_from(if body.criteria.is_empty() { &body.pattern } else { &body.criteria });
    }
    if !valid_action(&body.action) {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "action must be one of: send, board, schedule, shell, notify", "got": body.action}),
        );
    }
    if let Some(why) = refusal_for(&creator, &body.action, body.action_target.trim()) {
        return reply(StatusCode::FORBIDDEN, json!({"error": why}));
    }
    if let Some(why) = undeliverable(&body.action, body.action_target.trim(), &creator) {
        return reply(StatusCode::UNPROCESSABLE_ENTITY, json!({"error": why, "code": "target_isolated"}));
    }
    let filter = if body.filter.is_null() { json!({}) } else { body.filter.clone() };
    let (pattern, f2) = (body.pattern.trim().to_string(), filter.clone());
    let backtest = state
        .store
        .read_async(move |conn| Ok(super::event_subs::backtest(conn, &pattern, &f2, 7)?))
        .await
        .unwrap_or_else(|e| json!({"measured": false, "why_unmeasured": e.to_string()}));
    if body.dry_run {
        return reply(StatusCode::OK, json!({
            "dry_run": true, "compiled": compiled_view, "pattern": body.pattern.trim(), "filter": filter,
            "action": body.action, "action_target": body.action_target.trim(), "backtest": backtest,
        }));
    }
    let now = chrono::Utc::now().timestamp();
    let b = body.clone();
    let owner = if creator.is_empty() { "owner".to_string() } else { creator.clone() };
    let filter_s = filter.to_string();
    let slot: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
    let slot_w = slot.clone();
    let res = state
        .store
        .write_async(move |conn| {
            ensure_subscription_tables(conn)?;
            conn.execute(
                "INSERT INTO signal_subscriptions \
                 (name, pattern, source_filter, session_filter, action, action_target, \
                  action_template, created_by, created_at, dedupe_window_s, criteria, filter, owner, judge, dedupe_key) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                rusqlite::params![
                    b.name.trim(),
                    b.pattern.trim(),
                    b.source_filter.trim(),
                    b.session_filter.trim(),
                    b.action,
                    b.action_target.trim(),
                    b.action_template,
                    creator,
                    now,
                    b.dedupe_window_s.max(0),
                    b.criteria.trim(),
                    filter_s,
                    owner,
                    b.judge as i64,
                    b.dedupe_key.trim(),
                ],
            )?;
            *slot_w.lock().unwrap() = Some(conn.last_insert_rowid());
            Ok(WriteOutcome {
                applied: true,
                events: vec![],
            })
        })
        .await;
    match res {
        Ok(_) => {
            let id = slot.lock().unwrap().unwrap();
            let sub = state
                .store
                .read_async(move |conn| Ok(sub_row_to_json(conn, id)?))
                .await
                .ok()
                .flatten();
            let mut sub = sub.unwrap_or(json!({"id": id}));
            if let Some(o) = sub.as_object_mut() {
                o.insert("compiled".into(), compiled_view);
                o.insert("backtest".into(), backtest);
            }
            tracing::info!(target: "amux::signals", subscription = %body.name, pattern = %body.pattern, action = %body.action,
                owner = %sub["owner"], measured = true, n_considered = 1, verdict = "subscription_created", "event subscription created");
            reply(StatusCode::CREATED, sub)
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("UNIQUE") {
                reply(
                    StatusCode::CONFLICT,
                    json!({"error": "a subscription with that name already exists", "name": body.name}),
                )
            } else {
                reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": msg}))
            }
        }
    }
}

/// A worker may change or delete only a subscription it made, and an edit is
/// held to the same rule as a create ([`refusal_for`]). Without this, PATCH
/// re-opened what create refuses: a worker could point an owner's shell
/// subscription at a command of its own, which the server then runs outside
/// that worker's guard, or turn any send toward another worker. The owner (no
/// worker header) is unchanged. `None` means go ahead.
async fn worker_edit_refusal(
    state: &AppState,
    id: i64,
    caller: &str,
    new_target: Option<String>,
) -> Option<Response> {
    if caller.is_empty() {
        return None;
    }
    let row = state
        .store
        .read_async(move |conn| {
            ensure_subscription_tables(conn)?;
            Ok(conn
                .query_row(
                    "SELECT created_by, action, action_target FROM signal_subscriptions WHERE id = ?1",
                    [id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                )
                .optional()?)
        })
        .await;
    let (created_by, action, target) = match row {
        Ok(Some(r)) => r,
        // Not found (or unreadable): let the handler give its own answer.
        _ => return None,
    };
    let why = if created_by != caller {
        Some(format!("subscription {id} belongs to {}, not {caller}",
            if created_by.is_empty() { "the owner" } else { created_by.as_str() }))
    } else {
        let target = new_target.map(|t| t.trim().to_string()).unwrap_or(target);
        refusal_for(caller, &action, &target)
    }?;
    tracing::warn!(target: "amux::signals", subscription_id = id, caller, measured = true, n_considered = 1,
        verdict = "subscription_edit_refused", "{why}");
    Some(reply(StatusCode::FORBIDDEN, json!({"error": why})))
}

async fn update_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    let caller = actor_of(&headers);
    let new_target = body.get("action_target").and_then(|v| v.as_str()).map(str::to_string);
    if let Some(r) = worker_edit_refusal(&state, id, &caller, new_target.clone()).await {
        return r;
    }
    let new_action = body.get("action").and_then(|v| v.as_str()).map(str::to_string);
    if new_action.is_some() || new_target.is_some() {
        let current = state.store.read_async(move |conn| {
            ensure_subscription_tables(conn)?;
            Ok(conn.query_row("SELECT action, action_target, COALESCE(NULLIF(owner, ''), created_by) FROM signal_subscriptions WHERE id = ?1", [id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).optional()?)
        }).await;
        if let Ok(Some((action, target, owner))) = current {
            let action = new_action.unwrap_or(action);
            let target = new_target.map(|t| t.trim().to_string()).unwrap_or(target);
            if let Some(why) = undeliverable(&action, &target, &owner) {
                return reply(StatusCode::UNPROCESSABLE_ENTITY, json!({"error": why, "code": "target_isolated"}));
            }
        }
    }
    let res = state
        .store
        .write_async(move |conn| {
            ensure_subscription_tables(conn)?;
            let exists: bool = conn
                .query_row(
                    "SELECT 1 FROM signal_subscriptions WHERE id = ?1",
                    [id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !exists {
                return Ok(WriteOutcome {
                    applied: false,
                    events: vec![],
                });
            }
            let mut sets = Vec::new();
            let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![];
            let mut idx = 1;
            macro_rules! maybe_set {
                ($field:expr, $col:expr, $ty:ty) => {
                    if let Some(v) = body.get($field) {
                        if let Some(val) = v.as_str().map(|s| s.to_string()) {
                            sets.push(format!("{} = ?{idx}", $col));
                            params.push(Box::new(val));
                            idx += 1;
                        }
                    }
                };
            }
            maybe_set!("pattern", "pattern", String);
            maybe_set!("source_filter", "source_filter", String);
            maybe_set!("session_filter", "session_filter", String);
            maybe_set!("action_target", "action_target", String);
            maybe_set!("action_template", "action_template", String);
            maybe_set!("dedupe_key", "dedupe_key", String);
            if let Some(f) = body.get("filter").filter(|f| f.is_object()) {
                sets.push(format!("filter = ?{idx}"));
                params.push(Box::new(f.to_string()));
                idx += 1;
            }
            for (key, col) in [("enabled", "enabled"), ("judge", "judge")] {
                if let Some(v) = body.get(key) {
                    let on = match v {
                        Value::Bool(b) => *b,
                        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                        _ => true,
                    };
                    sets.push(format!("{col} = ?{idx}"));
                    params.push(Box::new(if on { 1i64 } else { 0 }));
                    idx += 1;
                }
            }
            if let Some(v) = body.get("dedupe_window_s") {
                if let Some(n) = v.as_i64() {
                    sets.push(format!("dedupe_window_s = ?{idx}"));
                    params.push(Box::new(n.max(0)));
                    idx += 1;
                }
            }
            let _ = idx;
            if sets.is_empty() {
                return Ok(WriteOutcome {
                    applied: false,
                    events: vec![],
                });
            }
            params.push(Box::new(id));
            let sql = format!(
                "UPDATE signal_subscriptions SET {} WHERE id = ?{}",
                sets.join(", "),
                params.len()
            );
            let param_refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            conn.execute(&sql, param_refs.as_slice())?;
            Ok(WriteOutcome {
                applied: true,
                events: vec![],
            })
        })
        .await;
    match res {
        Ok(wo) if wo.applied => {
            let sub = state
                .store
                .read_async(move |conn| Ok(sub_row_to_json(conn, id)?))
                .await
                .ok()
                .flatten();
            reply(StatusCode::OK, sub.unwrap_or(json!({"ok": true})))
        }
        Ok(_) => reply(StatusCode::NOT_FOUND, json!({"error": "subscription not found or no changes"})),
        Err(e) => reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}


async fn delete_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if let Some(r) = worker_edit_refusal(&state, id, &actor_of(&headers), None).await {
        return r;
    }
    let res = state
        .store
        .write_async(move |conn| {
            ensure_subscription_tables(conn)?;
            // Its fires reference it (signal_fires.subscription_id), so a
            // subscription that ever fired could not be deleted: "FOREIGN KEY
            // constraint failed" on #4, live 2026-11-11. They go with it.
            let fires = conn.execute("DELETE FROM signal_fires WHERE subscription_id = ?1", [id])?;
            let n = conn.execute("DELETE FROM signal_subscriptions WHERE id = ?1", [id])?;
            if n > 0 {
                tracing::info!(target: "amux::signals", subscription_id = id, fires_removed = fires, measured = true,
                    n_considered = 1, verdict = "subscription_deleted", "event subscription deleted with its fire history");
            }
            Ok(WriteOutcome {
                applied: n > 0,
                events: vec![],
            })
        })
        .await;
    match res {
        Ok(wo) if wo.applied => reply(StatusCode::OK, json!({"ok": true, "deleted": id})),
        Ok(_) => reply(StatusCode::NOT_FOUND, json!({"error": "subscription not found"})),
        Err(e) => reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}


#[derive(serde::Deserialize)]
struct EmitBody {
    #[serde(rename = "type")]
    event_type: String,
    #[serde(default)]
    session: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    data: Value,
}

/// Emit an event, then run the dispatcher over the ledger right away so the
/// reply can say which subscriptions this event fired. The dispatcher is the
/// one that fires (runtime_jobs::event_dispatch); this only does not wait for
/// its next tick.
async fn emit_custom_signal(
    State(state): State<AppState>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
    Json(body): Json<EmitBody>,
) -> Response {
    if body.event_type.trim().is_empty() {
        return reply(StatusCode::BAD_REQUEST, json!({"error": "type is required"}));
    }
    let emitter = actor_of(&headers);
    // Dropping the worker header does not make a caller the owner
    // (amux-security, 2026-11-23): with no worker or member identity and no
    // owner bearer it emits as UNATTRIBUTED_EMITTER, so the rules below keep it
    // from naming a source or session and from firing anyone's subscriptions.
    let emitter = if emitter.is_empty()
        && state.auth_token.is_some()
        && !super::auth::has_owner_token(&state, &headers, &uri)
    {
        UNATTRIBUTED_EMITTER.to_string()
    } else {
        emitter
    };
    // A worker or member emits as itself (amux-security, 2026-11-19): it may
    // not name another source or session, so it cannot pass its text off as
    // email.received, deploy.wake or another lane's event. The owner, with no
    // worker header, keeps naming both freely.
    if !emitter.is_empty() {
        for (field, named) in [("source", &body.source), ("session", &body.session)] {
            if !named.is_empty() && named != &emitter {
                tracing::warn!(target: "amux::signals", emitter = %emitter, field, named = %named, event_type = %body.event_type,
                    measured = true, n_considered = 1, verdict = "emit_impersonation_refused",
                    "a worker tried to emit an event as someone else");
                return reply(StatusCode::FORBIDDEN, json!({
                    "error": format!("a worker emits as itself: {field} must be empty or {emitter}"),
                    "code": "emit_as_self",
                }));
            }
        }
    }
    let source = if body.source.is_empty() {
        emitter.clone()
    } else {
        body.source.clone()
    };
    let session = if body.session.is_empty() {
        emitter.clone()
    } else {
        body.session.clone()
    };
    // Who emitted it travels with the event, so dispatch can keep a worker's
    // event to that worker's own subscriptions.
    let mut data = body.data.clone();
    if !emitter.is_empty() {
        if !data.is_object() {
            data = if data.is_null() { json!({}) } else { json!({ "value": data }) };
        }
        data[EMITTED_BY] = json!(emitter);
    }
    static EMITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let idem = format!("emit:{}:{}:{}", std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
        EMITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    crate::api::session_verbs::emit_event_store(
        &state.store,
        &session,
        &body.event_type,
        Some(data),
        Some(idem.clone()),
        &source,
    )
    .await;
    let id = state
        .store
        .read_async(move |conn| Ok(conn.query_row("SELECT id FROM session_events WHERE idem = ?1", [&idem], |r| r.get::<_, i64>(0)).optional()?))
        .await
        .ok()
        .flatten();
    let fires = crate::runtime_jobs::event_dispatch::drain_including(&state, id).await;
    let mine = id.and_then(|i| fires.get(&i).cloned()).unwrap_or_default();
    reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "type": body.event_type,
            "session": session,
            "source": source,
            "event_id": id,
            "subscriptions_fired": mine,
        }),
    )
}

#[derive(serde::Deserialize, Default)]
struct CatalogQuery {
    days: Option<i64>,
}

/// Every event type a subscription can listen to (event_subs::catalog).
async fn event_catalog(State(state): State<AppState>, Query(q): Query<CatalogQuery>) -> Response {
    let days = q.days.unwrap_or(7).clamp(1, 90);
    match super::event_subs::catalog_served(&state, days).await {
        Ok(v) => reply(StatusCode::OK, v),
        Err(e) => reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"measured": false, "why_unmeasured": e})),
    }
}

#[derive(serde::Deserialize, Default)]
struct RecentQuery {
    pattern: Option<String>,
    after: Option<i64>,
    limit: Option<i64>,
}

/// Events after `after` whose type matches `pattern`, for `amux events tail`.
async fn recent_events(State(state): State<AppState>, Query(q): Query<RecentQuery>) -> Response {
    let pattern = q.pattern.unwrap_or_else(|| "*".into());
    let (after, limit) = (q.after.unwrap_or(0), q.limit.unwrap_or(50).clamp(1, 500));
    match state.store.read_async(move |conn| Ok(super::event_subs::recent(conn, &pattern, after, limit)?)).await {
        Ok(rows) => {
            let last = rows.last().and_then(|r| r["id"].as_i64()).unwrap_or(after);
            reply(StatusCode::OK, json!({"events": rows, "count": rows.len(), "last_id": last}))
        }
        Err(e) => reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}

#[derive(serde::Deserialize, Default)]
struct FiresQuery {
    limit: Option<i64>,
    subscription_id: Option<i64>,
}

async fn list_fires(State(state): State<AppState>, Query(q): Query<FiresQuery>) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let sub_id = q.subscription_id;
    let res = state
        .store
        .read_async(move |conn| {
            ensure_subscription_tables(conn)?;
            fn map_fire(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
                let fired_at: i64 = r.get(5)?;
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "subscription_id": r.get::<_, i64>(1)?,
                    "subscription_name": r.get::<_, String>(2)?,
                    "event_type": r.get::<_, String>(3)?,
                    "event_data": serde_json::from_str::<Value>(&r.get::<_, String>(4).unwrap_or_default()).unwrap_or(Value::Null),
                    "fired_at": fired_at,
                    "fired_at_iso": iso(fired_at),
                    "action": r.get::<_, String>(6)?,
                    "action_target": r.get::<_, String>(7)?,
                    "outcome": r.get::<_, String>(8)?,
                }))
            }
            let (sql, p1, p2): (&str, i64, i64) = if let Some(sid) = sub_id {
                (
                    "SELECT f.id, f.subscription_id, s.name, f.event_type, f.event_data, f.fired_at, \
                     f.action, f.action_target, f.outcome \
                     FROM signal_fires f JOIN signal_subscriptions s ON s.id = f.subscription_id \
                     WHERE f.subscription_id = ?1 ORDER BY f.fired_at DESC LIMIT ?2",
                    sid, limit,
                )
            } else {
                (
                    "SELECT f.id, f.subscription_id, s.name, f.event_type, f.event_data, f.fired_at, \
                     f.action, f.action_target, f.outcome \
                     FROM signal_fires f JOIN signal_subscriptions s ON s.id = f.subscription_id \
                     ORDER BY f.fired_at DESC LIMIT ?2",
                    0, limit,
                )
            };
            let mut stmt = conn.prepare(sql)?;
            let rows: Vec<Value> = stmt
                .query_map(rusqlite::params![p1, p2], map_fire)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await;
    match res {
        Ok(fires) => reply(StatusCode::OK, json!({"fires": fires, "count": fires.len()})),
        Err(e) => reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}


// ---------------------------------------------------------------------------
// Dispatcher: match events against subscriptions and fire actions
// ---------------------------------------------------------------------------

/// Fires one subscription may make in an hour. A subscription whose action
/// itself emits a matching event would otherwise loop.
pub(crate) const FIRES_PER_HOUR: i64 = 60;

/// An enabled subscription, loaded once per dispatcher batch.
#[derive(Clone, Debug)]
pub(crate) struct LiveSub {
    pub id: i64,
    pub name: String,
    pub pattern: String,
    pub source_filter: String,
    pub session_filter: String,
    pub action: String,
    pub action_target: String,
    pub action_template: String,
    pub dedupe_window_s: i64,
    pub last_fired_at: Option<i64>,
    pub criteria: String,
    pub filter: Value,
    pub judge: bool,
    pub dedupe_key: String,
    pub notify_post: Option<i64>,
    /// Who made it: "owner" for the human, else the worker. A send runs as them.
    pub owner: String,
}

pub(crate) fn load_live_subs(conn: &Connection) -> rusqlite::Result<Vec<LiveSub>> {
    ensure_subscription_tables(conn)?;
    let mut stmt = conn.prepare(
        "SELECT id, name, pattern, source_filter, session_filter, action, action_target, action_template, \
         dedupe_window_s, last_fired_at, criteria, filter, judge, dedupe_key, notify_post, owner \
         FROM signal_subscriptions WHERE enabled = 1 ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        let filter: String = r.get(11)?;
        Ok(LiveSub {
            id: r.get(0)?,
            name: r.get(1)?,
            pattern: r.get(2)?,
            source_filter: r.get(3)?,
            session_filter: r.get(4)?,
            action: r.get(5)?,
            action_target: r.get(6)?,
            action_template: r.get(7)?,
            dedupe_window_s: r.get(8)?,
            last_fired_at: r.get(9)?,
            criteria: r.get(10)?,
            filter: serde_json::from_str(&filter).unwrap_or(json!({})),
            judge: r.get::<_, i64>(12)? != 0,
            dedupe_key: r.get(13)?,
            notify_post: r.get(14)?,
            owner: r.get::<_, Option<String>>(15)?.unwrap_or_default(),
        })
    })?;
    rows.collect()
}

/// Whether `sub` wants this event, before dedupe: type, source and session
/// globs, then the filter over the event view.
pub(crate) fn sub_matches(sub: &LiveSub, event_type: &str, session: &str, source: &str, ev: &Value) -> bool {
    glob_matches(&sub.pattern, event_type)
        && (sub.source_filter.is_empty() || glob_matches(&sub.source_filter, source))
        && session_filter_matches(&sub.session_filter, session)
        && super::event_subs::filter_matches(&sub.filter, ev)
}

/// A session filter is one glob or a comma-separated list of them (the
/// schedule editor's `trigger_sessions` is written "backend, ts-gke"). Empty
/// matches every session.
pub(crate) fn session_filter_matches(filter: &str, session: &str) -> bool {
    let mut globs = filter.split(',').map(str::trim).filter(|g| !g.is_empty()).peekable();
    globs.peek().is_none() || globs.any(|g| glob_matches(g, session))
}

fn render_template(template: &str, event_type: &str, data: &Value) -> String {
    if template.is_empty() {
        return format!("[signal] {event_type}: {data}");
    }
    let mut out = template.replace("{{type}}", event_type);
    if let Some(obj) = data.as_object() {
        for (k, v) in obj {
            let placeholder = format!("{{{{{k}}}}}");
            let val = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            out = out.replace(&placeholder, &val);
        }
    }
    out = out.replace("{{data}}", &data.to_string());
    out
}

/// The notice for a fire when the subscription has no template: what
/// happened, for whom, and where, in one readable line.
fn default_text(sub: &LiveSub, event_type: &str, ev: &Value) -> String {
    // The wake is all a woken worker has to act on, so it carries the event's
    // fields, the common ones first. A fixed list used to stop at reason,
    // worker, title and url, so an email.received wake read only
    // "email.received": no sender, no subject, no message id (live,
    // 2026-11-12).
    const FIRST: [&str; 7] = ["reason", "provider", "worker", "session", "title", "status", "url"];
    const SKIP: [&str; 2] = ["type", "source"];
    let scalar = |v: &Value| match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Array(a) if !a.is_empty() && a.iter().all(|x| x.is_string()) => {
            Some(a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
        }
        _ => None,
    };
    let clip = |s: String| if s.chars().count() > 200 { format!("{}…", s.chars().take(200).collect::<String>()) } else { s };
    let mut parts = vec![event_type.to_string()];
    let obj = ev.as_object().cloned().unwrap_or_default();
    for k in FIRST {
        if let Some(v) = obj.get(k).and_then(scalar) {
            parts.push(format!("{k}: {}", clip(v)));
        }
    }
    for (k, v) in &obj {
        if FIRST.contains(&k.as_str()) || SKIP.contains(&k.as_str()) {
            continue;
        }
        if let Some(v) = scalar(v) {
            parts.push(format!("{k}: {}", clip(v)));
        }
    }
    let mut body = parts.join(" · ");
    if body.chars().count() > 1500 {
        body = format!("{}…", body.chars().take(1500).collect::<String>());
    }
    // A blank line: a single newline runs the two together in a Messages post.
    let head = if sub.criteria.is_empty() { String::new() } else { format!("{}\n\n", sub.criteria) };
    format!("{head}{body}")
}

/// One event through every live subscription. `subs` is the batch's list and
/// is updated in place (last fire time, thread root), so a burst inside one
/// batch dedupes the same as one spread over several.
/// The data key naming the worker that emitted an event through
/// POST /api/subscriptions/emit. Harness-emitted events never carry it.
pub(crate) const EMITTED_BY: &str = "_emitted_by";

/// Whether a worker-emitted event may fire `sub`: only a subscription that
/// worker made, or one that sends to that worker. The owner's subscriptions
/// and other lanes' never take a worker's event as theirs.
pub(crate) fn worker_event_reaches(sub: &LiveSub, emitted_by: &str) -> bool {
    sub.owner == emitted_by || (sub.action == "send" && sub.action_target == emitted_by)
}

pub(crate) async fn dispatch_one(
    state: &AppState,
    subs: &mut [LiveSub],
    event_id: Option<i64>,
    event_type: &str,
    session: &str,
    source: &str,
    data: &Value,
) -> Vec<Value> {
    let ev = super::event_subs::event_view(event_type, session, source, data);
    let now = chrono::Utc::now().timestamp();
    let mut fired = Vec::new();
    let emitted_by = data.get(EMITTED_BY).and_then(Value::as_str).unwrap_or("");
    for sub in subs.iter_mut() {
        if !sub_matches(sub, event_type, session, source, &ev) {
            continue;
        }
        if !emitted_by.is_empty() && !worker_event_reaches(sub, emitted_by) {
            tracing::info!(target: "amux::signals", subscription = %sub.name, emitted_by, event_type,
                measured = true, n_considered = 1, verdict = "worker_event_held_to_emitter",
                "a worker-emitted event did not fire a subscription that is not that worker's");
            continue;
        }
        let key = super::event_subs::fill(&sub.dedupe_key, &ev);
        let (sid, k2, window) = (sub.id, key.clone(), sub.dedupe_window_s);
        let recent = state
            .store
            .read_async(move |conn| {
                let last_same: Option<i64> = if k2.is_empty() {
                    None
                } else {
                    conn.query_row(
                        "SELECT MAX(fired_at) FROM signal_fires WHERE subscription_id = ?1 AND dedupe_key = ?2 AND outcome NOT LIKE 'judge_no%'",
                        rusqlite::params![sid, k2], |r| r.get(0))?
                };
                let hour: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM signal_fires WHERE subscription_id = ?1 AND fired_at > ?2 AND outcome NOT LIKE 'judge_no%'",
                    rusqlite::params![sid, now - 3600], |r| r.get(0))?;
                Ok((last_same, hour))
            })
            .await;
        let (last_same, hour) = recent.unwrap_or((None, 0));
        let last = if sub.dedupe_key.is_empty() { sub.last_fired_at } else { last_same };
        if window > 0 && last.is_some_and(|t| now - t < window) {
            continue;
        }
        if hour >= FIRES_PER_HOUR {
            tracing::warn!(target: "amux::signals", subscription = %sub.name, event_type, fires_last_hour = hour,
                measured = true, n_considered = 1, verdict = "subscription_rate_capped",
                "a subscription hit its hourly fire cap; this event did not fire it");
            continue;
        }
        if sub.judge {
            // A judge call takes the helper model 20-50 s. Awaited here it held
            // the whole dispatcher, so every subscription in the fleet waited on
            // one judged match (live, 2026-11-11: the cursor sat 85 s behind).
            // It runs on its own; the dispatcher moves on.
            let (st, mut s2, ev2, data2, et, key2) = (state.clone(), sub.clone(), ev.clone(), data.clone(), event_type.to_string(), key.clone());
            tokio::spawn(async move {
                let outcome = judge(&s2, &ev2, now).await;
                tracing::info!(target: "amux::signals", subscription = %s2.name, event_type = %et, verdict_judge = %outcome,
                    measured = true, n_considered = 1, verdict = "subscription_judged", "the helper model judged a match");
                if outcome == "judge_yes" {
                    act(&st, &mut s2, event_id, &et, &data2, &ev2, now, &key2).await;
                } else {
                    record_fire(&st, &s2, event_id, &et, &data2, now, "judge", &outcome, &key2).await;
                }
            });
            fired.push(json!({"subscription": sub.name, "action": "judge", "target": sub.action_target, "outcome": "judging"}));
            continue;
        }
        fired.push(act(state, sub, event_id, event_type, data, &ev, now, &key).await);
    }
    fired
}

/// A deploy of a worker's own commit reaches that worker as its deploy-wake.
/// A subscription sending the same `deploy.wake` to the same worker was a
/// second turn about one deploy (token audit, 12-14: subscription #10 woke
/// amux twice for each of its own deploys).
pub(crate) fn author_already_woken(event_type: &str, ev: &Value, target: &str) -> bool {
    event_type == "deploy.wake" && !target.is_empty() && ev.get("session").and_then(Value::as_str) == Some(target)
}

/// Run a subscription's action for one event and record the fire.
#[allow(clippy::too_many_arguments)]
async fn act(state: &AppState, sub: &mut LiveSub, event_id: Option<i64>, event_type: &str, data: &Value, ev: &Value,
    now: i64, key: &str) -> Value {
    let text = if sub.action_template.is_empty() {
        default_text(sub, event_type, ev)
    } else {
        super::event_subs::fill(&render_template(&sub.action_template, event_type, data), ev)
    };
    let outcome = match sub.action.as_str() {
        "send" if author_already_woken(event_type, ev, &sub.action_target) => {
            tracing::info!(target: "amux::signals", subscription = %sub.name, session = %sub.action_target, measured = true,
                n_considered = 1, verdict = "signal_send_skipped_author_woken",
                "a deploy of this worker's own commit already woke it with its deploy-wake; the subscription did not send it again");
            "skipped_author_already_woken".to_string()
        }
        "send" => {
            let guard = if own_subscription(&sub.owner, &sub.action_target) { OWN_SEND_GUARD } else { "signal-subscription" };
            execute_send_action(state, sub.id, &sub.action_target, &send_sender(&sub.owner, &sub.action_target), &text, guard).await
        }
        "board" => execute_board_action(state, &sub.action_target, event_type, &text).await,
        "schedule" => execute_schedule_action(state, &sub.action_target, ev).await,
        "shell" => execute_shell_action(&sub.owner, &sub.action_target, &text).await,
        "notify" => notify_owner(state, sub, &text, ev).await,
        _ => "unsupported_action".to_string(),
    };
    // A send the target refused reached nobody: the owner gets the event
    // instead, and it is not counted as a fire (record_fire). It used to be
    // logged and counted, so nobody knew (2026-12-23).
    let outcome = if sub.action == "send" && outcome.starts_with("refused:") {
        let why = outcome.trim_start_matches("refused:");
        let notice = format!("**{}** could not reach {}: {why}\n\nThe event it was sending:\n\n{text}", sub.name, sub.action_target);
        let told = notify_owner(state, sub, &notice, ev).await;
        tracing::warn!(target: "amux::signals", subscription = %sub.name, session = %sub.action_target, reason = %why,
            told = %told, measured = true, n_considered = 1, verdict = "subscription_send_refused_owner_told",
            "a subscription's send was refused; the owner was sent the event instead");
        format!("{outcome};owner_told:{told}")
    } else {
        outcome
    };
    sub.last_fired_at = Some(now);
    let (action, target) = (sub.action.clone(), sub.action_target.clone());
    record_fire(state, sub, event_id, event_type, data, now, &action, &outcome, key).await;
    tracing::info!(target: "amux::signals",
        subscription = %sub.name, event_type, action = %action,
        target = %target, outcome = %outcome, event_id = ?event_id,
        measured = true, n_considered = 1, verdict = "subscription_fired", "subscription fired");
    json!({"subscription": sub.name, "action": action, "target": target, "outcome": outcome})
}

/// Post `text` to the owner (Messages, with a push) in the subscription's own
/// thread, saving the thread for the next one.
async fn notify_owner(state: &AppState, sub: &mut LiveSub, text: &str, ev: &Value) -> String {
    let (outcome, root) = super::event_subs::notify(state, &sub.name, sub.notify_post, text, ev).await;
    if root != sub.notify_post {
        sub.notify_post = root;
        let (sid, r) = (sub.id, root);
        if let Err(e) = state.store.write_async(move |conn| {
            conn.execute("UPDATE signal_subscriptions SET notify_post = ?1 WHERE id = ?2", rusqlite::params![r, sid])?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await {
            tracing::warn!(target: "amux::signals", subscription = %sub.name, error = %e, verdict = "subscription_thread_unsaved",
                "the notice thread was not saved; the next fire starts a new one");
        }
    }
    outcome
}

/// Whether a fire counts in `fire_count`: a judge's no and a refused send
/// delivered nothing.
pub(crate) fn fire_counts(outcome: &str) -> bool {
    !outcome.starts_with("judge_no") && !outcome.starts_with("refused:")
}

async fn judge(sub: &LiveSub, ev: &Value, now: i64) -> String {
    if !super::event_subs::judge_allowed(sub.id, now) {
        tracing::warn!(target: "amux::signals", subscription = %sub.name, verdict = "subscription_judge_capped",
            measured = true, n_considered = 1, "judge calls for this subscription hit the hourly cap; the event was not judged");
        return "judge_no:capped".into();
    }
    let Some(client) = super::board_intake::model_client() else {
        return "judge_no:no_model".into();
    };
    let prompt = super::session_verbs::redact_prompt_secrets(&super::event_subs::judge_prompt(&sub.criteria, ev));
    let model = super::model_helper::resolve_model(None);
    match tokio::task::spawn_blocking(move || client.complete(&model, &prompt)).await {
        Ok(Ok(out)) if super::event_subs::judge_says_yes(&out) => "judge_yes".into(),
        Ok(Ok(_)) => "judge_no".into(),
        Ok(Err(e)) => format!("judge_no:error:{}", e.chars().take(120).collect::<String>()),
        Err(e) => format!("judge_no:error:{e}"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn record_fire(state: &AppState, sub: &LiveSub, event_id: Option<i64>, event_type: &str, data: &Value,
    now: i64, action: &str, outcome: &str, key: &str) {
    let (sub_id, et, data_s, action, target, outcome, key) = (sub.id, event_type.to_string(), data.to_string(),
        action.to_string(), sub.action_target.clone(), outcome.to_string(), key.to_string());
    let counts = fire_counts(&outcome);
    let _ = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO signal_fires (subscription_id, event_type, event_data, fired_at, action, action_target, outcome, event_id, dedupe_key) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                rusqlite::params![sub_id, et, data_s, now, action, target, outcome, event_id, key],
            )?;
            if counts {
                conn.execute(
                    "UPDATE signal_subscriptions SET last_fired_at = ?1, fire_count = fire_count + 1 WHERE id = ?2",
                    rusqlite::params![now, sub_id],
                )?;
            }
            Ok(WriteOutcome { applied: true, events: vec![] })
        })
        .await;
}

/// Who a subscription's send speaks as. It used to be a fixed "signal-dispatcher",
/// which the steering gate read as a worker in no group, so every send was refused
/// with worker_group_boundary (gtm-engine's #15 refused 20 of 20 on 2026-11-13).
/// The owner's subscriptions, and a worker's wake to itself, are harness input; a
/// worker's send to another worker carries that worker's name, so the same group
/// rules hold as if it had sent the message itself.
pub(crate) fn send_sender(owner: &str, target: &str) -> String {
    if owner.is_empty() || owner == "owner" || owner == target {
        "harness:signal-subscription".to_string()
    } else {
        owner.to_string()
    }
}

/// Fold a subscription's event into a subscription message already waiting
/// for `target`, so a worker gets ONE message listing every event, not one
/// turn per event. Any subscription's waiting row is extended, not only this
/// one's: two subscriptions matching the same email used to wake gtm-engine
/// twice (#15 and #56, 2026-12-14). An event whose text is already in the row
/// is not appended again. Only a row no delivery has claimed is extended; the
/// claim re-checks the text, so a delivery holding the older snapshot retries
/// with the merged one. Returns the row id it extended (or already held the
/// text), or None when there is nothing to fold into.
pub(crate) fn coalesce_signal_send(conn: &Connection, _sub_id: i64, target: &str, sender: &str, text: &str) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    // Same sender only: the sender is who the steering gate checks, so a
    // worker's subscription never rides in the owner's message or the reverse.
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT id, text FROM steering_queue WHERE session=?1 AND id GLOB ?2 AND COALESCE(sender,'')=?3 \
             AND delivering_since IS NULL ORDER BY queued_at DESC, id DESC LIMIT 1",
            rusqlite::params![target, format!("signal-sub:*:{target}:*"), sender],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, queued)) = row else { return Ok(None) };
    // A WHOLE event already waiting (another subscription matched it) is not
    // repeated. Compare blocks, never substrings: a shorter event whose text sits
    // inside an earlier one is a different event (land review, 12-14).
    if queued.split("\n\n---\n\n").any(|b| b.trim() == text.trim()) {
        return Ok(Some(id));
    }
    let n = conn.execute(
        "UPDATE steering_queue SET text = text || ?1 WHERE id=?2 AND delivering_since IS NULL",
        rusqlite::params![format!("\n\n---\n\n{text}"), id],
    )?;
    Ok((n > 0).then_some(id))
}

/// How long a new subscription message waits before it is delivered, so the
/// events of a burst (a batch of email, a deploy and its follow-ups) fold into
/// it and reach the worker as one turn. `AMUX_SIGNAL_SETTLE_S`, default 45; 0
/// delivers at once.
pub(crate) fn signal_settle_s() -> f64 {
    crate::environment::process("AMUX_SIGNAL_SETTLE_S").and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(45.0).max(0.0)
}

async fn execute_send_action(state: &AppState, sub_id: i64, target: &str, sender: &str, text: &str, guard: &str) -> String {
    let home = crate::config::amux_home();
    let sessions_dir = home.join("sessions");
    if !sessions_dir.join(format!("{target}.env")).exists() {
        return format!("target_not_found:{target}");
    }
    let (t, body, from) = (target.to_string(), text.to_string(), sender.to_string());
    let folded = state
        .store
        .write_async(move |conn| {
            let id = coalesce_signal_send(conn, sub_id, &t, &from, &body)?;
            Ok(crate::db::WriteOutcome { applied: id.is_some(), events: vec![] })
        })
        .await
        .map(|r| r.applied)
        .unwrap_or(false);
    if folded {
        tracing::info!(target: "amux::signals", subscription_id = sub_id, session = target, measured = true, n_considered = 1,
            verdict = "signal_send_coalesced", "folded the event into the message already waiting for this worker");
        return "coalesced".to_string();
    }
    let row_id = format!("signal-sub:{}:{}:{}", sub_id, target, chrono::Utc::now().timestamp_millis());
    match crate::api::session_verbs::steer_enqueue_idempotent(
        state,
        target,
        text,
        guard,
        sender,
        &row_id,
    )
    .await
    {
        // Steering hands it to the worker at its next turn boundary; until
        // then it is queued, and saying "delivered" claimed more than happened
        // (live, 2026-11-11: a busy lane's wake sat in steering_queue).
        Ok(_) => {
            let settle = signal_settle_s();
            if settle > 0.0 {
                let at = chrono::Utc::now().timestamp() as f64 + settle;
                let rid = row_id.clone();
                let held = state.store.write_async(move |conn| {
                    let n = conn.execute("UPDATE steering_queue SET deliver_at=?1 WHERE id=?2 AND delivering_since IS NULL", rusqlite::params![at, rid])?;
                    Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
                }).await;
                if let Err(e) = held {
                    tracing::warn!(target: "amux::signals", subscription_id = sub_id, session = target, error = %e,
                        verdict = "signal_settle_unset", "the subscription message goes at once: its settle time was not stored");
                }
            }
            "queued".to_string()
        }
        Err(reason) => format!("refused:{reason}"),
    }
}

async fn execute_board_action(
    state: &AppState,
    target: &str,
    event_type: &str,
    text: &str,
) -> String {
    let title: String = format!("[signal] {event_type}").chars().take(200).collect();
    let desc = text.to_string();
    let session = target.to_string();
    let slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let slot_w = slot.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let row = bs::create_issue(
                conn,
                &bs::NewIssue {
                    title,
                    desc,
                    status: "todo".into(),
                    session: Some(session),
                    item_type: "signal".into(),
                    creator: "signal-dispatcher".into(),
                    owner_type: "agent".into(),
                    acceptance_criteria: None,
                    next_action: None,
                    due: None,
                    due_time: None,
                    reviewer: None,
                    shepherd: None,
                    gate: vec![],
                    depends_on: vec![],
                    tags: vec![],
                    ask_type: None,
                    ask_question: None,
                    ask_unblocks: None,
                    ask_actor: None,
                    source: Some("signal-subscription".into()),
                    requested_by: None,
                    callback_session: None,
                    callback_prompt: None,
                },
                chrono::Utc::now().timestamp(),
            )?;
            let id = row.id.clone();
            let snap = row.snapshot();
            *slot_w.lock().unwrap() = Some(id.clone());
            Ok(WriteOutcome {
                applied: true,
                events: vec![PendingEvent {
                    entity_type: EntityType::Task,
                    entity_id: id,
                    mutation: MutationKind::Created,
                    payload: Some(snap),
                }],
            })
        })
        .await;
    match res {
        Ok(_) => {
            let id = slot.lock().unwrap().clone().unwrap_or_default();
            format!("card_created:{id}")
        }
        Err(e) => format!("failed:{e}"),
    }
}

/// The header the schedule action's run request carries, for attribution
/// only. It decides nothing: any HTTP caller can send it.
pub(crate) const DISPATCHER_SESSION: &str = "signal-dispatcher";

/// Marks a run request as the event dispatcher's own. It is a request
/// EXTENSION, set only on the in-process request below; no HTTP client can
/// put one on a request, so `run_now` reads the body's `event` only when it
/// is present.
#[derive(Clone, Copy, Debug)]
pub struct SignalDispatch;

/// Run a schedule for one event. The event view travels in the body
/// (`{"event": ...}`), so the run sees what fired it: a prompt schedule gets it
/// appended to its prompt, a shell schedule as AMUX_EVENT. It used to POST an
/// empty body, so a schedule fired by an event could not tell which one.
async fn execute_schedule_action(state: &AppState, schedule_id: &str, ev: &Value) -> String {
    let url = format!("/api/schedules/{schedule_id}/run");
    let event_type = ev.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    let mut builder = axum::http::Request::builder()
        .method("POST")
        .uri(&url)
        .header("content-type", "application/json")
        .header("x-amux-session", DISPATCHER_SESSION);
    // The server calling itself presents its own owner token. Without it the
    // auth middleware answered 401 on any server with a token set, so no
    // schedule trigger ever ran in production (prod probe 2026-12-09:
    // SCHED-3490 matched, outcome http_401); the tests run with no token.
    if let Some(token) = &state.auth_token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let req = builder.body(axum::body::Body::from(json!({ "event": ev }).to_string()));
    match req {
        Ok(mut r) => {
            r.extensions_mut().insert(SignalDispatch);
            let app = crate::api::router(state.clone());
            match tower::ServiceExt::oneshot(app, r).await {
                Ok(resp) => {
                    let st = resp.status();
                    if st.is_success() {
                        tracing::info!(target: "amux::signals", schedule = %schedule_id, event_type = %event_type,
                            measured = true, n_considered = 1, verdict = "schedule_fired_by_event",
                            "an event ran a schedule and handed it the event");
                        "triggered".to_string()
                    } else {
                        tracing::warn!(target: "amux::signals", schedule = %schedule_id, event_type = %event_type,
                            status = st.as_u16(), measured = true, n_considered = 1, verdict = "schedule_event_run_refused",
                            "an event matched a schedule's trigger and the run was refused");
                        format!("http_{}", st.as_u16())
                    }
                }
                Err(e) => format!("dispatch_error:{e}"),
            }
        }
        Err(e) => format!("request_build_error:{e}"),
    }
}

async fn execute_shell_action(owner: &str, command: &str, _text: &str) -> String {
    let command = match super::customer_isolation::server_command(owner, command, None) {
        Ok(c) => c,
        Err(why) => return format!("refused:{why}"),
    };
    match tokio::process::Command::new("bash")
        .arg("-c")
        .arg(command)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await
    {
        Ok(output) => {
            let code = output.status.code().unwrap_or(-1);
            if code == 0 {
                "ok".to_string()
            } else {
                let stderr: String = String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .take(200)
                    .collect();
                format!("exit_{code}:{stderr}")
            }
        }
        Err(e) => format!("spawn_error:{e}"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // A subscription sending into an isolated worker said
    // "Subscribed", then every fire was refused, logged and counted as a fire.
    #[test]
    fn a_send_into_an_isolated_worker_is_refused_at_creation_and_never_counted() {
        let why = undeliverable_reason("send", "isolated-lane", true, "peer").expect("refused");
        assert!(why.contains("isolated-lane is an isolated worker") && why.contains("action notify"), "{why}");
        assert!(undeliverable_reason("send", "gtm", false, "peer").is_none(), "a worker that is not isolated still gets sends");
        for action in ["notify", "board", "schedule", "shell"] {
            assert!(undeliverable_reason(action, "isolated-lane", true, "peer").is_none(), "{action} does not type into the worker");
        }
        // PR #584: the owner's subscription, or the worker's own, is standing
        // configuration of that worker and reaches it, like a schedule does.
        for own in ["", "owner", "isolated-lane"] {
            assert!(undeliverable_reason("send", "isolated-lane", true, own).is_none(), "{own:?} subscription is delivered");
            assert!(own_subscription(own, "isolated-lane"));
        }
        assert!(!own_subscription("peer", "isolated-lane"));
        assert!(crate::api::session_verbs::is_owner_configured_guard(OWN_SEND_GUARD), "the own-send guard passes the isolation gate");
        assert!(!crate::api::session_verbs::is_owner_configured_guard("signal-subscription"), "a peer's send stays automation");
        assert!(!fire_counts("refused:target is an isolated (raw-agent) worker"));
        assert!(!fire_counts("judge_no"));
        assert!(fire_counts("queued") && fire_counts("coalesced") && fire_counts("posted:12:push=1"));
    }

    #[test]
    fn a_deploy_wake_is_not_sent_again_to_its_own_author() {
        let ev = json!({"type": "deploy.wake", "session": "amux"});
        assert!(author_already_woken("deploy.wake", &ev, "amux"));
        assert!(!author_already_woken("deploy.wake", &ev, "amux-app"), "another worker's deploy still sends");
        assert!(!author_already_woken("email.received", &ev, "amux"));
    }

    // gtm-engine's #15 (email.received -> send to gtm-engine) was refused 20 of 20
    // times as worker_group_boundary: the send went out as "signal-dispatcher", a
    // name in no group. Run the real steering gate on what each kind of
    // subscription now sends as.
    // The always-on agent's inbox batches: events that arrive while a worker
    // is busy reach it as one message at its next turn, not one turn each.
    // Live, 2026-11-14: subscription #10 sent amux 57 deploy wakes, each a turn.
    #[test]
    fn a_waiting_subscription_message_absorbs_the_next_event() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE steering_queue (id TEXT PRIMARY KEY, session TEXT NOT NULL, text TEXT NOT NULL, \
            queued_at REAL NOT NULL, delivering_since REAL, sender TEXT);
            INSERT INTO steering_queue VALUES ('signal-sub:10:amux:1','amux','build A',2,NULL,'h');
            INSERT INTO steering_queue VALUES ('signal-sub:12:amux:1','amux','a peer sub',3,NULL,'gtm-engine');
            INSERT INTO steering_queue VALUES ('signal-sub:10:w2:1','w2','build A',1,1.0,'h');").unwrap();
        let text = |id: &str| c.query_row("SELECT text FROM steering_queue WHERE id=?1", [id], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(coalesce_signal_send(&c, 10, "amux", "h", "build B").unwrap().as_deref(), Some("signal-sub:10:amux:1"));
        // 2026-12-14: two subscriptions on one email woke gtm-engine twice. Another
        // subscription with the same sender folds into the same message.
        assert_eq!(coalesce_signal_send(&c, 11, "amux", "h", "email X").unwrap().as_deref(), Some("signal-sub:10:amux:1"));
        // The same event from a second subscription is not repeated.
        assert_eq!(coalesce_signal_send(&c, 15, "amux", "h", "email X").unwrap().as_deref(), Some("signal-sub:10:amux:1"));
        // A shorter event whose text is inside a waiting one is still its own event.
        assert_eq!(coalesce_signal_send(&c, 15, "amux", "h", "email").unwrap().as_deref(), Some("signal-sub:10:amux:1"));
        assert_eq!(text("signal-sub:10:amux:1"), "build A\n\n---\n\nbuild B\n\n---\n\nemail X\n\n---\n\nemail");
        assert_eq!(text("signal-sub:12:amux:1"), "a peer sub", "a message from another sender is left alone");
        assert_eq!(coalesce_signal_send(&c, 10, "w2", "h", "build B").unwrap(), None,
            "a message a delivery already claimed is never extended");
        assert_eq!(coalesce_signal_send(&c, 10, "w3", "h", "build B").unwrap(), None, "nothing waiting: enqueue fresh");
    }

    #[test]
    fn a_subscription_send_speaks_as_its_owner() {
        for (owner, target) in [("owner", "w1"), ("", "w1"), ("gtm-engine", "gtm-engine")] {
            let sender = send_sender(owner, target);
            assert_eq!(sender, "harness:signal-subscription", "{owner} -> {target}");
            assert!(crate::api::session_verbs::queued_peer_input_refusal(&sender, target).is_none(),
                "the steering gate lets {owner}'s subscription reach {target}");
        }
        // A worker waking a different worker sends as itself, so its groups decide.
        assert_eq!(send_sender("gtm-engine", "amux"), "gtm-engine");
    }

    #[test]
    fn a_wake_carries_the_fields_a_worker_acts_on() {
        let sub = LiveSub {
            id: 1, name: "mail".into(), pattern: "email.received".into(), source_filter: String::new(),
            session_filter: String::new(), action: "send".into(), action_target: "w".into(),
            action_template: String::new(), dedupe_window_s: 0, last_fired_at: None,
            criteria: "a customer emails me".into(), filter: Value::Null, judge: false,
            dedupe_key: String::new(), notify_post: None, owner: "owner".into(),
        };
        let ev = json!({"type": "email.received", "source": "email", "session": "",
            "from": "Alan <alan@acme.com>", "subject": "Invoice 42", "message_id": "<m1@acme.com>",
            "bulk": false, "labels": ["INBOX", "UNREAD"], "snippet": "x".repeat(400)});
        let t = default_text(&sub, "email.received", &ev);
        assert!(t.starts_with("a customer emails me\n\nemail.received"), "{t}");
        for want in ["from: Alan <alan@acme.com>", "subject: Invoice 42", "message_id: <m1@acme.com>", "bulk: false", "labels: INBOX, UNREAD"] {
            assert!(t.contains(want), "{want} missing from {t}");
        }
        assert!(!t.contains("source: email"), "noise fields stay out: {t}");
        assert!(t.contains(&format!("snippet: {}…", "x".repeat(200))), "a long field is clipped: {t}");
    }

    #[test]
    fn names_are_lowercase_slugs() {
        assert!(valid_signal_name("mvs-reflip-clear"));
        assert!(valid_signal_name("gs3.approval_2"));
        assert!(!valid_signal_name(""));
        assert!(!valid_signal_name("-leading-dash"));
        assert!(!valid_signal_name("has space"));
        assert!(!valid_signal_name("Upper"));
        assert!(!valid_signal_name(&"a".repeat(65)));
        assert_eq!(
            normalize_signal_name("  MVS-Reflip-Clear "),
            "mvs-reflip-clear"
        );
    }

    /// The pre-fix shape of `blocked_on` is free text, and it must stay
    /// exactly that: only the explicit prefix turns a block into a signal wait.
    #[test]
    fn only_the_prefix_makes_a_signal_wait() {
        assert_eq!(
            parse_signal_wait("waiting on the KubeRay answer"),
            SignalWait::NotASignal
        );
        assert_eq!(
            parse_signal_wait("mvs-infra 30-minute clearance"),
            SignalWait::NotASignal
        );
        assert_eq!(parse_signal_wait(""), SignalWait::NotASignal);
        assert_eq!(
            parse_signal_wait("signal:mvs-reflip-clear"),
            SignalWait::Valid("mvs-reflip-clear".into())
        );
        assert_eq!(
            parse_signal_wait(" Signal: MVS-Reflip-Clear "),
            SignalWait::Valid("mvs-reflip-clear".into())
        );
        assert!(matches!(
            parse_signal_wait("signal:"),
            SignalWait::Invalid(_)
        ));
        assert!(matches!(
            parse_signal_wait("signal:two words"),
            SignalWait::Invalid(_)
        ));
        assert_eq!(signal_wait_name(Some("signal:x")), Some("x".into()));
        assert_eq!(signal_wait_name(None), None);
    }

    #[test]
    fn a_worker_may_park_only_its_own_card() {
        assert!(
            wait_owner_refusal("", Some("backend")).is_none(),
            "owner may park any card"
        );
        assert!(wait_owner_refusal("gs-3", Some("gs-3")).is_none());
        let refused = wait_owner_refusal("gs-3", Some("mvs-infra")).expect("refused");
        assert_eq!(refused["code"], "signal_wait_not_own_card");
        assert!(
            wait_owner_refusal("gs-3", None).is_some(),
            "an unowned card is not yours"
        );
    }

    #[test]
    fn the_wake_names_signal_raiser_note_and_cards() {
        let m = wake_message(
            "mvs-reflip-clear",
            "mvs-infra",
            "2026-09-26T14:02:11Z",
            "shards 3-7 are back, 30 min soak passed",
            &[("GS-12".into(), "promote bucket objects".into())],
        );
        assert!(m.contains("`mvs-reflip-clear`"));
        assert!(m.contains("raised by mvs-infra at 2026-09-26T14:02:11Z"));
        assert!(m.contains("Note: shards 3-7 are back"));
        assert!(m.contains("- GS-12: promote bucket objects"));
        assert!(!m.contains('\u{2014}'), "no em-dashes in produced text");
        let bare = wake_message("x", "", "t", "  ", &[]);
        assert!(bare.contains("raised by the owner"));
        assert!(bare.contains("No note was given."));
    }

    #[test]
    fn the_wake_switch_resolves_worker_over_global_and_defaults_on() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        assert!(wake_enabled_in(home, "lane-a", None), "default ON");
        std::fs::write(home.join("amux.env"), "AMUX_SIGNAL_WAKE=0\n").unwrap();
        assert!(!wake_enabled_in(home, "lane-a", None), "global off");
        std::fs::write(home.join("sessions/lane-a.env"), "AMUX_SIGNAL_WAKE=1\n").unwrap();
        assert!(wake_enabled_in(home, "lane-a", None), "worker beats global");
        assert!(
            !wake_enabled_in(home, "lane-a", Some("off")),
            "process env wins"
        );
    }

    pub(crate) fn fixture() -> (AppState, crate::db::SharedStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            Arc::new(crate::db::Store::open(&dir.path().join("signals.db")).expect("open store"));
        crate::test_tempdirs::keep(dir);
        let state = AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "signals-test".into(),
            auth_token: None,
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        (state, store)
    }

    pub(crate) fn seed(
        store: &crate::db::SharedStore,
        session: &str,
        status: &str,
        blocked_on: Option<&str>,
    ) -> String {
        let slot = Arc::new(Mutex::new(None));
        let slot_w = slot.clone();
        let (session, status, blocked) = (
            session.to_string(),
            status.to_string(),
            blocked_on.map(str::to_string),
        );
        store
            .write(move |conn| {
                let mut row = bs::create_issue(
                    conn,
                    &bs::NewIssue {
                        acceptance_criteria: None,
                        next_action: None,
                        title: format!("card for {session}"),
                        desc: "fixture".into(),
                        status,
                        session: Some(session),
                        item_type: "code".into(),
                        creator: "test".into(),
                        owner_type: "agent".into(),
                        due: None,
                        due_time: None,
                        reviewer: None,
                        shepherd: None,
                        gate: vec![],
                        depends_on: vec![],
                        tags: vec![],
                        ask_type: None,
                        ask_question: None,
                        ask_unblocks: None,
                        ask_actor: None,
                        source: Some("test".into()),
                        requested_by: None,
                        callback_session: None,
                        callback_prompt: None,
                    },
                    1_700_000_000,
                )?;
                row.blocked_on = blocked;
                bs::save_patched(conn, &mut row)?;
                *slot_w.lock().unwrap() = Some(row.id);
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .expect("seed");
        let id = slot.lock().unwrap().clone().unwrap();
        id
    }

    pub(crate) fn row(store: &crate::db::SharedStore, id: &str) -> bs::IssueRow {
        bs::get_issue(&store.read().unwrap(), id).unwrap().unwrap()
    }

    async fn patch(
        state: &AppState,
        id: &str,
        caller: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut h = HeaderMap::new();
        if let Some(c) = caller {
            h.insert("x-amux-session", c.parse().unwrap());
        }
        let resp = crate::api::board::patch_item(
            State(state.clone()),
            Path(id.to_string()),
            h,
            Json(body),
        )
        .await;
        let code = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// The wait goes through the ordinary board PATCH, so the rules live there:
    /// own card only, a valid name, and the canonical spelling is what is stored.
    #[tokio::test]
    async fn a_signal_wait_is_own_card_only_valid_and_canonical() {
        let (state, store) = fixture();
        let mine = seed(&store, "gs-3-bucket-objects", "backlog", None);
        let theirs = seed(&store, "mvs-infra", "backlog", None);

        let (code, body) = patch(
            &state,
            &theirs,
            Some("gs-3-bucket-objects"),
            json!({"blocked_on": "signal:mvs-reflip-clear"}),
        )
        .await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "signal_wait_not_own_card");
        assert_eq!(
            row(&store, &theirs).blocked_on,
            None,
            "refused write stored nothing"
        );

        let (code, body) = patch(
            &state,
            &mine,
            Some("gs-3-bucket-objects"),
            json!({"blocked_on": "signal:not valid"}),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "invalid_signal_name");

        let (code, body) = patch(
            &state,
            &mine,
            Some("gs-3-bucket-objects"),
            json!({"blocked_on": " Signal:MVS-Reflip-Clear "}),
        )
        .await;
        assert!(code.is_success(), "{code} {body}");
        assert_eq!(
            row(&store, &mine).blocked_on.as_deref(),
            Some("signal:mvs-reflip-clear")
        );

        // The owner (no worker header) may park any card; free text is untouched.
        let (code, _) = patch(
            &state,
            &theirs,
            None,
            json!({"blocked_on": "waiting on KubeRay"}),
        )
        .await;
        assert!(code.is_success());
        assert_eq!(
            row(&store, &theirs).blocked_on.as_deref(),
            Some("waiting on KubeRay")
        );
    }

    /// End to end over the store: only live cards parked on THIS name clear;
    /// free-text blocks, other names and terminal cards are untouched, and the
    /// raise is recorded with its raiser, note and cleared set.
    #[tokio::test]
    async fn a_raise_clears_exactly_the_live_waiters_and_records_itself() {
        let (state, store) = fixture();
        let waiting = seed(
            &store,
            "gs-3-bucket-objects",
            "backlog",
            Some("signal:mvs-reflip-clear"),
        );
        let waiting2 = seed(
            &store,
            "mixpeek-frustrations",
            "todo",
            Some("signal:mvs-reflip-clear"),
        );
        let other = seed(
            &store,
            "gs-3-bucket-objects",
            "backlog",
            Some("signal:another"),
        );
        let prose = seed(
            &store,
            "gs-3-bucket-objects",
            "backlog",
            Some("mvs-reflip-clear from mvs-infra"),
        );
        let closed = seed(
            &store,
            "gs-3-bucket-objects",
            "done",
            Some("signal:mvs-reflip-clear"),
        );

        let resp = raise_signal(
            State(state.clone()),
            Path("MVS-Reflip-Clear".into()),
            {
                let mut h = HeaderMap::new();
                h.insert("x-amux-session", "mvs-infra".parse().unwrap());
                h
            },
            Some(Json(json!({"note": "30 min soak passed"}))),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["name"], "mvs-reflip-clear");
        assert_eq!(body["raised_by"], "mvs-infra");
        assert_eq!(body["cleared"].as_array().unwrap().len(), 2, "{body}");
        // Two lanes, one wake entry each. No env file exists in the test home,
        // so the steering chokepoint refuses delivery; the verdict SAYS so
        // rather than claiming a wake that did not happen.
        let woken = body["woken"].as_array().unwrap();
        assert_eq!(woken.len(), 2, "{body}");
        for w in woken {
            let d = w["delivery"].as_str().unwrap();
            assert!(
                d == "queued" || d == "wake_disabled" || d.starts_with("refused:"),
                "every lane gets a stated delivery verdict: {w}"
            );
        }

        assert_eq!(row(&store, &waiting).blocked_on, None);
        assert_eq!(row(&store, &waiting2).blocked_on, None);
        assert!(row(&store, &waiting)
            .log
            .unwrap_or_default()
            .contains("signal mvs-reflip-clear raised by mvs-infra: 30 min soak passed"));
        assert_eq!(
            row(&store, &other).blocked_on.as_deref(),
            Some("signal:another")
        );
        assert_eq!(
            row(&store, &prose).blocked_on.as_deref(),
            Some("mvs-reflip-clear from mvs-infra")
        );
        assert_eq!(
            row(&store, &closed).blocked_on.as_deref(),
            Some("signal:mvs-reflip-clear")
        );

        // A second raise finds nobody waiting: no clears, no wakes, so a raise
        // repeated in a loop can never re-wake anyone.
        let again = raise_in_store(&store, "mvs-reflip-clear", "mvs-infra", "")
            .await
            .unwrap();
        assert!(again.cleared.is_empty());

        let conn = store.read().unwrap();
        let rows = raise_rows(&conn, Some("mvs-reflip-clear"), 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["note"], "30 min soak passed");
        assert_eq!(rows[1]["raised_by"], "mvs-infra");
        assert_eq!(
            all_waits(&conn).unwrap().get("another").map(Vec::len),
            Some(1)
        );
    }
}

#[cfg(test)]
mod subscription_edit_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn call(app: &axum::Router, method: &str, uri: &str, worker: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(uri).header("content-type", "application/json");
        if let Some(w) = worker {
            b = b.header("x-amux-session", w);
        }
        let res = app.clone().oneshot(b.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let st = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Create refuses a worker a shell subscription and a send to anyone but
    /// itself; PATCH and DELETE used to take no caller at all, so a worker
    /// could retarget the owner's shell subscription or turn its own send
    /// toward another worker. The owner keeps every edit.
    #[tokio::test]
    async fn a_worker_edits_only_its_own_subscription_and_within_the_create_rule() {
        let (state, _store) = super::tests::fixture();
        let app = super::subscription_routes().with_state(state);
        let (st, owner_sub) = call(&app, "POST", "/", None,
            json!({"name": "owner-shell", "pattern": "board.*", "action": "shell", "action_target": "true"})).await;
        assert_eq!(st, StatusCode::CREATED, "{owner_sub}");
        let (st, own) = call(&app, "POST", "/", Some("lane-a"),
            json!({"name": "lane-a-send", "pattern": "board.*", "action": "send", "action_target": "lane-a"})).await;
        assert_eq!(st, StatusCode::CREATED, "{own}");
        let (o, a) = (owner_sub["id"].as_i64().unwrap(), own["id"].as_i64().unwrap());

        for (method, id, body) in [
            ("PATCH", o, json!({"action_target": "echo changed"})),
            ("DELETE", o, json!({})),
            ("PATCH", a, json!({"action_target": "lane-b"})),
        ] {
            let (st, v) = call(&app, method, &format!("/{id}"), Some("lane-a"), body.clone()).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{method} {id} {body} as lane-a: {v}");
        }
        let (st, v) = call(&app, "GET", &format!("/{o}"), None, json!({})).await;
        assert_eq!((st, v["action_target"].as_str()), (StatusCode::OK, Some("true")), "refused edit stored nothing: {v}");

        let (st, v) = call(&app, "PATCH", &format!("/{a}"), Some("lane-a"), json!({"pattern": "board.moved"})).await;
        assert_eq!(st, StatusCode::OK, "a worker edits its own: {v}");
        let (st, v) = call(&app, "PATCH", &format!("/{o}"), None, json!({"action_target": "true # owner"})).await;
        assert_eq!(st, StatusCode::OK, "the owner edits any: {v}");
        let (st, _) = call(&app, "DELETE", &format!("/{a}"), Some("lane-a"), json!({})).await;
        assert_eq!(st, StatusCode::OK, "a worker deletes its own");
    }
}
