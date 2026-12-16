//! A schedule that fires on an event (AMUX-2756; the owner, 2026-12-08: "Make
//! sure we can subscribe to linkedin activity in amux schedulers").
//!
//! `trigger_on` is an event type glob (`linkedin.*`,
//! `linkedin.message_received`). It is backed by ONE managed row in
//! `signal_subscriptions`, the engine every other event subscription uses
//! (api/signals.rs): action `schedule`, target the schedule id, name and
//! `created_by` both `schedule:<id>` so the row reads as the schedule's, owner
//! the schedule's creator. No second matcher, no second dispatcher, no second
//! dedupe: the subscription engine's filter, judge, cooldown and hourly cap
//! all apply as they do to any subscription.
//!
//! The schedule row keeps what it always stored: `trigger_on` (the pattern),
//! `trigger_cooldown` (the subscription's dedupe window, seconds) and
//! `trigger_sessions` (its session filter, globs separated by commas). The
//! filter and the plain-words criteria live on the subscription, the one
//! place that reads them, and GET shows them under `trigger`.
//!
//! The subscription is kept in step inside the SAME write as the schedule:
//! create arms it, PATCH updates it (enabled follows the schedule), delete
//! removes it with its fire history. A schedule whose `trigger_on` is cleared
//! loses its subscription.
//!
//! The event reaches the run: the dispatcher POSTs `{"event": <view>}` to
//! `/api/schedules/<id>/run`, which reads only that field and only from the
//! dispatcher. A prompt schedule gets `[event <type>]` and compact JSON
//! appended to its prompt; a shell schedule gets AMUX_EVENT and
//! AMUX_EVENT_TYPE.
//!
//! Verdicts: schedule_trigger_armed, schedule_trigger_disarmed,
//! schedule_trigger_refused, and schedule_fired_by_event (signals.rs).

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::{json, Value};

use super::AppState;
use crate::runtime_jobs::scheduler::DurableSchedule;

/// The dedupe key a schedule trigger gets unless criteria compile one: the
/// same item of the same type is one occurrence, so the cooldown stops a
/// repeat of it, and two different LinkedIn messages read in one pass both
/// run the schedule. An event with no `key` falls back to a plain window.
pub(crate) const DEFAULT_DEDUPE_KEY: &str = "{{type}}|{{key}}";

/// The prompt's event block is capped near this many bytes of JSON.
pub(crate) const PROMPT_EVENT_CAP: usize = 2048;

/// The in-memory key that carries an event on a schedule being run. It is
/// not a column (update_schedule writes a fixed column list), so it never
/// reaches the store.
pub(crate) const EVENT_KEY: &str = "_event";

pub(crate) fn sub_name(schedule_id: &str) -> String {
    format!("schedule:{schedule_id}")
}

/// What the request said about the trigger, checked and compiled before the
/// write. `None` fields leave the subscription's stored value alone.
#[derive(Debug, Clone, Default)]
pub(crate) struct Resolved {
    /// The pattern compiled from criteria, used when `trigger_on` was not given.
    pub pattern: Option<String>,
    pub filter: Option<Value>,
    pub criteria: Option<String>,
    pub judge: Option<bool>,
    pub dedupe_key: Option<String>,
    /// What the helper model compiled, for the response.
    pub compiled: Option<Value>,
}

fn refusal(status: StatusCode, field: &str, problem: String) -> Response {
    tracing::warn!(target: "amux::scheduler", field, problem = %problem, measured = true, n_considered = 1,
        verdict = "schedule_trigger_refused", "a schedule's event trigger was refused");
    (
        status,
        Json(json!({
            "error": format!("{field}: {problem}"),
            "code": "schedule_trigger_invalid",
            "field": field,
            "catalog": "/api/subscriptions/catalog",
        })),
    )
        .into_response()
}

/// An event type glob: lowercase letters, digits, `.`, `_`, `-`, and `*`.
pub(crate) fn pattern_problem(p: &str) -> Option<String> {
    if p.len() > 128 {
        return Some("longer than 128 characters".into());
    }
    if let Some(c) = p.chars().find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-' | '*'))) {
        return Some(format!("{p:?} is not an event type glob (bad character {c:?}); use a type such as linkedin.message_received or a prefix such as linkedin.*"));
    }
    None
}

/// Check the trigger fields of a create or PATCH body, and compile plain-words
/// criteria once, the way POST /api/subscriptions does.
pub(crate) async fn resolve(
    state: &AppState,
    trigger_on: Option<&str>,
    filter: Option<&Value>,
    criteria: Option<&str>,
) -> Result<Resolved, Response> {
    let on = trigger_on.map(str::trim).filter(|s| !s.is_empty());
    if let Some(p) = on {
        if let Some(why) = pattern_problem(p) {
            return Err(refusal(StatusCode::BAD_REQUEST, "trigger_on", why));
        }
    }
    let mut out = Resolved::default();
    if let Some(f) = filter {
        if let Some(why) = super::event_subs::filter_problem(f) {
            return Err(refusal(StatusCode::BAD_REQUEST, "trigger_filter", why));
        }
        out.filter = Some(if f.is_null() { json!({}) } else { f.clone() });
    }
    let Some(words) = criteria.map(str::trim) else { return Ok(out) };
    out.criteria = Some(words.to_string());
    if words.is_empty() {
        // Clearing the words clears what they compiled to.
        out.judge = Some(false);
        out.filter.get_or_insert_with(|| json!({}));
        return Ok(out);
    }
    if out.filter.is_some() {
        // The caller wrote the filter; the words stay as the trigger's label.
        return Ok(out);
    }
    let Some(client) = super::board_intake::model_client() else {
        return Err(refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "trigger_criteria",
            "no helper model is configured to read the criteria; give trigger_filter instead".into(),
        ));
    };
    let catalog = match state.store.read_async(|conn| Ok(super::event_subs::catalog(conn, 7)?)).await {
        Ok(c) => c,
        Err(e) => return Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "trigger_criteria", e.to_string())),
    };
    // With trigger_on, the words choose among that pattern's types only.
    let catalog = match on {
        Some(p) => {
            let mut c = catalog;
            if let Some(types) = c["types"].as_array_mut() {
                types.retain(|t| super::signals::glob_matches(p, t["type"].as_str().unwrap_or("")));
            }
            c
        }
        None => catalog,
    };
    match super::event_subs::compile(client, words.to_string(), catalog).await {
        Ok(c) => {
            tracing::info!(target: "amux::scheduler", criteria = %words, pattern = %c.pattern, filter = %c.filter,
                judge = c.judge, measured = true, n_considered = 1, verdict = "schedule_trigger_compiled",
                "a schedule's trigger criteria compiled to a pattern and a filter");
            out.compiled = Some(json!({"pattern": c.pattern, "filter": c.filter, "summary": c.summary, "judge": c.judge}));
            if on.is_none() {
                out.pattern = Some(c.pattern);
            }
            out.filter = Some(c.filter);
            out.judge = Some(c.judge);
            if !c.dedupe_key.is_empty() {
                out.dedupe_key = Some(c.dedupe_key);
            }
            Ok(out)
        }
        Err(e) => Err(refusal(StatusCode::BAD_REQUEST, "trigger_criteria", e)),
    }
}

/// What [`sync`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Synced {
    None,
    Armed(i64),
    Updated(i64),
    Disarmed(i64),
}

impl Synced {
    pub(crate) fn log(self, schedule_id: &str, pattern: &str) {
        match self {
            Synced::Armed(sub) => tracing::info!(target: "amux::scheduler", schedule = %schedule_id, subscription_id = sub,
                pattern = %pattern, measured = true, n_considered = 1, verdict = "schedule_trigger_armed",
                "a schedule now fires on events"),
            Synced::Disarmed(sub) => tracing::info!(target: "amux::scheduler", schedule = %schedule_id, subscription_id = sub,
                measured = true, n_considered = 1, verdict = "schedule_trigger_disarmed",
                "a schedule's event trigger was removed with its subscription"),
            Synced::Updated(_) | Synced::None => {}
        }
    }
}

/// Keep the schedule's managed subscription in step with the row `s` as it now
/// stands. Runs inside the schedule's own write transaction.
pub(crate) fn sync(conn: &Connection, s: &DurableSchedule, r: &Resolved) -> rusqlite::Result<Synced> {
    super::signals::ensure_subscription_tables(conn)?;
    let name = sub_name(s.id());
    let existing: Option<i64> = conn
        .query_row("SELECT id FROM signal_subscriptions WHERE name = ?1", [&name], |row| row.get(0))
        .optional()?;
    let pattern = s.str_field("trigger_on").trim().to_string();
    if pattern.is_empty() || s.is_deleted() {
        let Some(id) = existing else { return Ok(Synced::None) };
        conn.execute("DELETE FROM signal_fires WHERE subscription_id = ?1", [id])?;
        conn.execute("DELETE FROM signal_subscriptions WHERE id = ?1", [id])?;
        return Ok(Synced::Disarmed(id));
    }
    let enabled = i64::from(s.i64_field("enabled", 1) != 0);
    let cooldown = s.i64_field("trigger_cooldown", 120).max(0);
    let sessions = s.str_field("trigger_sessions").trim().to_string();
    match existing {
        Some(id) => {
            conn.execute(
                "UPDATE signal_subscriptions SET pattern = ?1, session_filter = ?2, dedupe_window_s = ?3, enabled = ?4, \
                 action = 'schedule', action_target = ?5, owner = ?7 WHERE id = ?6",
                // The owner too, so a row armed while it was stored as
                // "worker:<name>" is corrected on its schedule's next edit.
                rusqlite::params![pattern, sessions, cooldown, enabled, s.id(), id, subscription_owner(s.str_field("created_by"))],
            )?;
            if let Some(f) = &r.filter {
                conn.execute("UPDATE signal_subscriptions SET filter = ?1 WHERE id = ?2", rusqlite::params![f.to_string(), id])?;
            }
            if let Some(c) = &r.criteria {
                conn.execute("UPDATE signal_subscriptions SET criteria = ?1 WHERE id = ?2", rusqlite::params![c, id])?;
            }
            if let Some(j) = r.judge {
                conn.execute("UPDATE signal_subscriptions SET judge = ?1 WHERE id = ?2", rusqlite::params![i64::from(j), id])?;
            }
            if let Some(k) = &r.dedupe_key {
                conn.execute("UPDATE signal_subscriptions SET dedupe_key = ?1 WHERE id = ?2", rusqlite::params![k, id])?;
            }
            Ok(Synced::Updated(id))
        }
        None => {
            let owner = subscription_owner(s.str_field("created_by"));
            conn.execute(
                "INSERT INTO signal_subscriptions \
                 (name, pattern, source_filter, session_filter, action, action_target, action_template, created_by, \
                  created_at, enabled, dedupe_window_s, criteria, filter, owner, judge, dedupe_key) \
                 VALUES (?1, ?2, '', ?3, 'schedule', ?4, '', ?1, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                rusqlite::params![
                    name,
                    pattern,
                    sessions,
                    s.id(),
                    chrono::Utc::now().timestamp(),
                    enabled,
                    cooldown,
                    r.criteria.clone().unwrap_or_default(),
                    r.filter.clone().unwrap_or(json!({})).to_string(),
                    owner,
                    i64::from(r.judge.unwrap_or(false)),
                    r.dedupe_key.clone().unwrap_or_else(|| DEFAULT_DEDUPE_KEY.to_string()),
                ],
            )?;
            Ok(Synced::Armed(conn.last_insert_rowid()))
        }
    }
}

/// The trigger as GET shows it: the subscription that backs it, or null.
pub(crate) fn view(conn: &Connection, schedule_id: &str) -> Value {
    let row = conn
        .query_row(
            "SELECT id, pattern, filter, criteria, session_filter, dedupe_window_s, enabled, fire_count, last_fired_at, judge \
             FROM signal_subscriptions WHERE name = ?1",
            [sub_name(schedule_id)],
            |r| {
                let filter: String = r.get(2)?;
                Ok(json!({
                    "subscription_id": r.get::<_, i64>(0)?,
                    "on": r.get::<_, String>(1)?,
                    "filter": serde_json::from_str::<Value>(&filter).unwrap_or(json!({})),
                    "criteria": r.get::<_, String>(3)?,
                    "sessions": r.get::<_, String>(4)?,
                    "cooldown_s": r.get::<_, i64>(5)?,
                    "enabled": r.get::<_, i64>(6)? != 0,
                    "fire_count": r.get::<_, i64>(7)?,
                    "last_fired_at": r.get::<_, Option<i64>>(8)?,
                    "judge": r.get::<_, i64>(9)? != 0,
                    "fires": format!("/api/subscriptions/fires?subscription_id={}", r.get::<_, i64>(0)?),
                }))
            },
        )
        .optional();
    match row {
        Ok(Some(v)) => v,
        // No table yet (nothing was ever armed) reads the same as no trigger.
        _ => Value::Null,
    }
}

/// Every managed trigger, keyed by schedule id, for the list.
pub(crate) fn views(conn: &Connection) -> std::collections::HashMap<String, Value> {
    let mut out = std::collections::HashMap::new();
    let ids: Vec<String> = conn
        .prepare("SELECT name FROM signal_subscriptions WHERE name LIKE 'schedule:%'")
        .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0))?.collect())
        .unwrap_or_default();
    for name in ids {
        if let Some(id) = name.strip_prefix("schedule:") {
            out.insert(id.to_string(), view(conn, id));
        }
    }
    out
}

/// The block a prompt schedule's text gets: `[event <type>]` and the event as
/// compact JSON, cut near [`PROMPT_EVENT_CAP`] bytes on a char boundary.
pub(crate) fn prompt_block(ev: &Value) -> String {
    let t = ev.get("type").and_then(Value::as_str).unwrap_or("event");
    let mut j = ev.to_string();
    if j.len() > PROMPT_EVENT_CAP {
        let mut cut = PROMPT_EVENT_CAP;
        while !j.is_char_boundary(cut) {
            cut -= 1;
        }
        j.truncate(cut);
        j.push_str("…(truncated)");
    }
    format!("[event {t}]\n{j}")
}

/// The event a run carries, if it was fired by one.
pub(crate) fn event_of(s: &DurableSchedule) -> Option<&Value> {
    s.raw().get(EVENT_KEY).filter(|v| v.is_object())
}

/// The owner a schedule's subscription is stored under, in the form every other
/// subscription uses: the bare worker name, or "owner". A schedule's
/// created_by is "worker:<name>" (schedule_authority::creator_of), and that
/// prefix kept a worker's own emitted events from firing its own schedule:
/// signals::worker_event_reaches compares the owner with the bare emitter name
/// (prod probe 2026-12-09: verdict=worker_event_held_to_emitter for
/// schedule:SCHED-3490 created by amux).
pub(crate) fn subscription_owner(created_by: &str) -> String {
    let c = created_by.trim();
    match c.strip_prefix("worker:").unwrap_or(c) {
        "" => "owner".to_string(),
        o => o.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_schedules_subscription_is_owned_by_the_bare_worker_name() {
        use super::subscription_owner;
        assert_eq!(subscription_owner("worker:amux"), "amux", "the form worker_event_reaches compares");
        assert_eq!(subscription_owner("gtm-engine"), "gtm-engine");
        assert_eq!(subscription_owner(""), "owner");
        assert_eq!(subscription_owner("worker:"), "owner");
        // The worker's own emitted event reaches the subscription it owns.
        let emitter = "amux";
        assert_eq!(subscription_owner("worker:amux"), emitter);
    }

    use super::*;

    #[test]
    fn a_pattern_is_an_event_type_glob() {
        assert!(pattern_problem("linkedin.*").is_none());
        assert!(pattern_problem("linkedin.message_received").is_none());
        assert!(pattern_problem("LinkedIn messages").is_some());
        assert!(pattern_problem("a;rm -rf").is_some());
    }

    #[test]
    fn trigger_sessions_is_a_comma_list_of_globs() {
        use crate::api::signals::session_filter_matches as m;
        assert!(m("", "anyone"));
        assert!(m("backend, ts-gke", "ts-gke"));
        assert!(m("backend, mvs-*", "mvs-infra"));
        assert!(!m("backend, ts-gke", "frontstage"));
    }

    #[test]
    fn the_prompt_block_names_the_type_and_is_capped() {
        let ev = json!({"type": "linkedin.message_received", "from_name": "Raj Das"});
        let b = prompt_block(&ev);
        assert!(b.starts_with("[event linkedin.message_received]\n{"), "{b}");
        assert!(b.contains("Raj Das"));
        let big = json!({"type": "x", "snippet": "é".repeat(5000)});
        let b = prompt_block(&big);
        assert!(b.len() < PROMPT_EVENT_CAP + 64, "{}", b.len());
        assert!(b.ends_with("…(truncated)"));
    }
}
