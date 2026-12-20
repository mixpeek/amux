//! Cards wait on the outside only for money or outreach (owner, 2026-12-20).
//!
//! "it keeps making cards blocked by outside dependencies. this should not be
//! the case for anything that doesnt require money or external communication
//! ... this should be a global configuration". And: "i dont want it to ask me
//! for anything i want it to use discretion".
//!
//! Measured on summon-project the same day: 15 cards the worker parked itself
//! (12 doing -> backlog, 3 todo -> backlog), each with a `source_ref` trigger
//! naming something outside ("An actual authorized mobile device", "An
//! approved private cloud model endpoint"). The board gave each a 14-day
//! revisit and nobody looked again.
//!
//! The rule: a worker card may sit in backlog, needsyou or blocked on an
//! outside trigger only with a `blocked_reason` from `AMUX_BOARD_BLOCK_REASONS`
//! (worker > group > global scope, default `money,outreach`). Everything else
//! the worker finishes on its own judgment. Internal `depends_on` chains and a
//! plain planned backlog card (no trigger) are untouched, and the owner's own
//! writes are never refused. Pure computation: no model call.

use crate::api::AppState;
use crate::db::board_store::{self as bs, IssueRow};
use amux_core::board::TaskStatus;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

pub(crate) const KEY: &str = "AMUX_BOARD_BLOCK_REASONS";
pub(crate) const DEFAULT: &str = "money,outreach";
/// The note the reconcile leaves; also how it recognises its own past work.
pub(crate) const NOTE_TAG: &str = "[block-reasons]";

/// The allowed reasons from a raw setting value. Unset means the default; an
/// explicit empty value means no reason is allowed.
pub(crate) fn parse_reasons(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or(DEFAULT)
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The reasons in force for `session` (worker > group > global > process).
pub(crate) fn allowed_for(session: &str) -> Vec<String> {
    parse_reasons(crate::environment::resolve(crate::environment::Scope::Lane(session), KEY).as_deref())
}

/// A trigger that names an outside condition: a sentence, and not autofix's
/// dedupe signature (which shares the column, AMUX-3686).
pub(crate) fn outside_trigger(source_ref: Option<&str>) -> Option<&str> {
    source_ref
        .map(str::trim)
        .filter(|t| !t.starts_with("autofix:") && t.split_whitespace().count() >= 3)
        .filter(|t| !names_a_card(t))
}

/// A trigger that names another card ("Resume when MR-157 lands") waits on
/// work on the board, an internal dependency written as prose.
fn names_a_card(t: &str) -> bool {
    t.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).any(|w| {
        let Some((pre, num)) = w.split_once('-') else { return false };
        (2..=6).contains(&pre.len())
            && pre.chars().all(|c| c.is_ascii_uppercase())
            && !num.is_empty()
            && num.chars().all(|c| c.is_ascii_digit())
    })
}

/// Is this card parked on something outside the worker? Parked status, an
/// outside trigger, and no internal dependency it is really waiting for.
pub(crate) fn waits_outside(status: &str, source_ref: Option<&str>, depends_on: &[String]) -> bool {
    matches!(
        bs::parse_status(status),
        Some(TaskStatus::Backlog | TaskStatus::NeedsYou | TaskStatus::Blocked)
    ) && depends_on.is_empty()
        && outside_trigger(source_ref).is_some()
}

/// What the caller brought to one write.
pub(crate) struct Policy {
    /// The owner (dashboard, owner bearer, a Chat worker) is never refused.
    pub owner: bool,
    pub allowed: Vec<String>,
    pub reason: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The write does not park the card on the outside (or does not change an
    /// existing park).
    NotAPark,
    OwnerExempt,
    Allowed(String),
    Refused,
}

pub(crate) fn judge(p: &Policy, before: &IssueRow, after: &IssueRow) -> Verdict {
    if !waits_outside(&after.status, after.source_ref.as_deref(), &after.depends_on) {
        return Verdict::NotAPark;
    }
    let unchanged = waits_outside(&before.status, before.source_ref.as_deref(), &before.depends_on)
        && before.status == after.status
        && before.source_ref == after.source_ref;
    if unchanged {
        return Verdict::NotAPark;
    }
    if p.owner {
        return Verdict::OwnerExempt;
    }
    match p.reason.as_deref().map(|r| r.trim().to_ascii_lowercase()) {
        Some(r) if p.allowed.contains(&r) => Verdict::Allowed(r),
        _ => Verdict::Refused,
    }
}

pub(crate) fn refusal(id: &str, allowed: &[String], trigger: &str) -> Value {
    json!({
        "error": "this card may not wait on something outside you",
        "code": "block_reason_not_allowed",
        "item": id,
        "trigger": trigger,
        "allowed_reasons": allowed,
        "setting": KEY,
        "how_to_fix": {
            "do": "Use your discretion and finish it yourself: provision or build what is missing, use a test fixture or a substitute, pick a reasonable default, or close the card with the reason it cannot be done. Do not ask the owner.",
            "money_or_outreach": "If the step truly spends money or contacts someone outside, send it through amux order (within the limit) or the held-send queue, then park with blocked_reason set to one of allowed_reasons and move on.",
            "configure": format!("{KEY} at the worker, group or global scope (Scope tab) lists the allowed reasons; default {DEFAULT}."),
        },
        "note": "nothing in this request was applied",
    })
}

/// The worker-context paragraph, composed from the setting in force.
pub(crate) fn context_section(name: &str) -> String {
    let allowed = allowed_for(name);
    let list = if allowed.is_empty() { "none".to_string() } else { allowed.join(", ") };
    format!(
        "# Cards that wait on the outside\n\n\
         A card may wait on something outside you only for these reasons ({KEY}): {list}. For \
         anything else, use your discretion and finish it: build what is missing, use a test \
         fixture or a substitute, pick a reasonable default, or close the card with a reason. Do \
         not ask the owner. A money step goes through `amux order` and an outreach draft through \
         the held-send queue; park only that card, with `blocked_reason`, and move on."
    )
}

/// One card the reconcile looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardVerdict {
    pub id: String,
    pub session: String,
    pub verdict: &'static str,
}

/// The last `blocked_reason` an accepted park recorded on the card's log.
fn recorded_reason(log: Option<&str>) -> Option<String> {
    let log = log?;
    let at = log.rfind("blocked_reason: ")?;
    let rest = &log[at + "blocked_reason: ".len()..];
    let word: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
    (!word.is_empty()).then(|| word.to_ascii_lowercase())
}

/// Move every worker card parked on a disallowed outside trigger back to todo,
/// with a note naming the rule. `allowed` resolves the setting per worker (a
/// seam so tests need no scope files). Idempotent: a moved card is in todo and
/// no longer a candidate. Owner cards (owner_type human, or no worker) and
/// archived cards are never touched. Returns every verdict.
pub(crate) fn reconcile(
    conn: &rusqlite::Connection,
    now: i64,
    apply: bool,
    allowed: &dyn Fn(&str) -> Vec<String>,
) -> rusqlite::Result<(Vec<CardVerdict>, Vec<crate::db::PendingEvent>)> {
    let ids: Vec<String> = conn
        .prepare(
            "SELECT id FROM issues WHERE deleted IS NULL AND COALESCE(archived,0) = 0 \
             AND status IN ('backlog','needsyou','needs_you','blocked') \
             AND COALESCE(source_ref,'') <> '' ORDER BY id",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    let mut events = Vec::new();
    for id in ids {
        let Some(row) = bs::get_issue(conn, &id)? else { continue };
        let session = row.session.clone().unwrap_or_default();
        let verdict = if !waits_outside(&row.status, row.source_ref.as_deref(), &row.depends_on) {
            "kept_not_outside"
        } else if session.is_empty() || row.owner_type == "human" {
            "kept_owner_card"
        } else if recorded_reason(row.log.as_deref()).is_some_and(|r| allowed(&session).contains(&r)) {
            "kept_allowed_reason"
        } else if !apply {
            "would_move_to_todo"
        } else {
            let list = allowed(&session).join(", ");
            let note = format!(
                "{NOTE_TAG} Moved back to todo: this card waited on an outside condition ({}), and \
                 a card may wait on the outside only for {} ({KEY}). Use your discretion and finish \
                 it: build or provision what is missing, use a test fixture or a substitute, pick a \
                 reasonable default, or close it with a reason. Do not ask the owner.",
                outside_trigger(row.source_ref.as_deref()).unwrap_or(""),
                if list.is_empty() { "no reason".to_string() } else { list },
            );
            // Through the transition engine, so leases, waiting_on and the
            // card's own log move the way every other status change does.
            let opts = crate::db::advance::AdvanceOpts {
                expected_from: Some(row.status.clone()),
                skip_continuation: true,
                skip_todo_wip: true,
                log_line: Some(format!("block-reasons: {} -> todo ({KEY})", row.status)),
                ..Default::default()
            };
            match crate::db::advance::advance(conn, &row.id, "todo", "block-reasons", &opts)? {
                Ok(outcome) => {
                    events.extend(outcome.events);
                    let desc = if row.desc.trim().is_empty() { note } else { format!("{}\n\n{note}", row.desc.trim_end()) };
                    conn.execute(
                        "UPDATE issues SET \"desc\" = ?1, updated = ?2 WHERE id = ?3",
                        rusqlite::params![desc, now, row.id],
                    )?;
                    "moved_to_todo"
                }
                Err(refusal) => {
                    tracing::warn!(card = %row.id, ?refusal, measured = true, n_considered = 1,
                        verdict = "block_reasons_move_refused", "board block reasons: the transition engine refused the move");
                    "move_refused"
                }
            }
        };
        tracing::info!(card = %row.id, session = %session, verdict, measured = true, n_considered = 1,
            "board block reasons: reconcile verdict");
        out.push(CardVerdict { id: row.id, session, verdict });
    }
    Ok((out, events))
}

/// Summary JSON: counts per verdict and moves per worker.
pub(crate) fn summary(verdicts: &[CardVerdict], applied: bool) -> Value {
    let mut by_verdict = serde_json::Map::new();
    let mut moved = serde_json::Map::new();
    for v in verdicts {
        let n = by_verdict.get(v.verdict).and_then(Value::as_u64).unwrap_or(0);
        by_verdict.insert(v.verdict.into(), json!(n + 1));
        if matches!(v.verdict, "moved_to_todo" | "would_move_to_todo") {
            let n = moved.get(&v.session).and_then(Value::as_u64).unwrap_or(0);
            moved.insert(v.session.clone(), json!(n + 1));
        }
    }
    json!({
        "measured": true,
        "n_considered": verdicts.len(),
        "applied": applied,
        "setting": KEY,
        "by_verdict": by_verdict,
        "moved_per_worker": moved,
        "cards": verdicts.iter().filter(|v| v.verdict != "kept_not_outside")
            .map(|v| json!({"id": v.id, "session": v.session, "verdict": v.verdict})).collect::<Vec<_>>(),
    })
}

async fn run_reconcile(state: &AppState, apply: bool) -> Value {
    let now = crate::config::now_f64() as i64;
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let out = slot.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let (v, events) = reconcile(conn, now, apply, &allowed_for)?;
            let applied = apply && v.iter().any(|c| c.verdict == "moved_to_todo");
            *out.lock().unwrap_or_else(|p| p.into_inner()) = v;
            Ok(crate::db::WriteOutcome { applied, events })
        })
        .await;
    match res {
        Ok(_) => {
            let v = std::mem::take(&mut *slot.lock().unwrap_or_else(|p| p.into_inner()));
            let s = summary(&v, apply);
            tracing::info!(n_considered = v.len(), measured = true, applied = apply,
                moved = %s["moved_per_worker"], verdict = "board_block_reasons_reconciled",
                "board block reasons: reconcile pass");
            s
        }
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0,
                verdict = "board_block_reasons_unmeasured", "board block reasons: reconcile could not run");
            json!({"measured": false, "n_considered": 0, "why_unmeasured": e.to_string()})
        }
    }
}

/// GET /api/board/block-reasons: what the reconcile would move (dry run).
pub(crate) async fn report(State(state): State<AppState>) -> Response {
    Json(run_reconcile(&state, false).await).into_response()
}

#[derive(serde::Deserialize)]
pub(crate) struct RunQ {
    #[serde(default)]
    dry: Option<String>,
}

/// POST /api/board/block-reasons: apply the reconcile. The owner's call; a
/// worker that is not the owner's Chat is refused.
pub(crate) async fn run(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<RunQ>) -> Response {
    let caller = headers.get("x-amux-session").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !caller.is_empty() && !crate::api::session_verbs::chat_speaks_for_owner(caller) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "the owner runs this reconcile", "code": "owner_only"})))
            .into_response();
    }
    let apply = !matches!(q.dry.as_deref(), Some("1" | "true"));
    Json(run_reconcile(&state, apply).await).into_response()
}

/// Once per home: apply the reconcile at startup, then leave a marker so a
/// restart does not repeat it (the gate keeps new parks honest after that).
pub(crate) async fn startup_once(state: AppState) {
    let marker = crate::config::amux_home().join("state/board-block-reasons-reconciled");
    if marker.exists() {
        tracing::info!(measured = true, n_considered = 0, verdict = "board_block_reasons_already_reconciled",
            "board block reasons: startup reconcile already ran");
        return;
    }
    let s = run_reconcile(&state, true).await;
    if s["measured"].as_bool() == Some(true) {
        if let Some(dir) = marker.parent() {
            if let Err(e) = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&marker, s.to_string())) {
                tracing::warn!(error = %e, verdict = "board_block_reasons_marker_unwritten", measured = true,
                    n_considered = 1, "board block reasons: marker not written; the pass will repeat");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(status: &str, trigger: Option<&str>, deps: &[&str]) -> IssueRow {
        IssueRow {
            id: "T-1".into(),
            status: status.into(),
            source_ref: trigger.map(Into::into),
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            session: Some("w".into()),
            owner_type: "agent".into(),
            ..IssueRow::default()
        }
    }
    const OUTSIDE: &str = "An actual authorized mobile device";
    fn worker(reason: Option<&str>) -> Policy {
        Policy { owner: false, allowed: parse_reasons(None), reason: reason.map(Into::into) }
    }

    #[test]
    fn a_worker_park_on_the_outside_is_refused_without_an_allowed_reason() {
        let (b, a) = (row("doing", None, &[]), row("backlog", Some(OUTSIDE), &[]));
        assert_eq!(judge(&worker(None), &b, &a), Verdict::Refused);
        assert_eq!(judge(&worker(Some("hardware")), &b, &a), Verdict::Refused);
        let ny = row("needsyou", Some(OUTSIDE), &[]);
        assert_eq!(judge(&worker(None), &b, &ny), Verdict::Refused);
    }

    #[test]
    fn money_and_outreach_are_allowed_by_default() {
        let (b, a) = (row("doing", None, &[]), row("backlog", Some(OUTSIDE), &[]));
        assert_eq!(judge(&worker(Some("money")), &b, &a), Verdict::Allowed("money".into()));
        assert_eq!(judge(&worker(Some(" Outreach ")), &b, &a), Verdict::Allowed("outreach".into()));
    }

    #[test]
    fn the_owner_is_never_refused() {
        let (b, a) = (row("doing", None, &[]), row("backlog", Some(OUTSIDE), &[]));
        let p = Policy { owner: true, allowed: vec![], reason: None };
        assert_eq!(judge(&p, &b, &a), Verdict::OwnerExempt);
    }

    #[test]
    fn internal_dependencies_and_plain_backlog_are_not_parks() {
        let b = row("doing", None, &[]);
        assert_eq!(judge(&worker(None), &b, &row("backlog", Some(OUTSIDE), &["SP-1156"])), Verdict::NotAPark);
        assert_eq!(judge(&worker(None), &b, &row("backlog", None, &[])), Verdict::NotAPark);
        assert_eq!(judge(&worker(None), &b, &row("backlog", Some("MSG-123"), &[])), Verdict::NotAPark);
        assert_eq!(judge(&worker(None), &b, &row("backlog", Some("Resume when MR-157 supplies the path"), &[])), Verdict::NotAPark);
        assert_eq!(judge(&worker(None), &b, &row("backlog", Some("autofix: sig a b c"), &[])), Verdict::NotAPark);
        // An unchanged existing park is not re-judged on an unrelated edit.
        let parked = row("backlog", Some(OUTSIDE), &[]);
        assert_eq!(judge(&worker(None), &parked, &parked), Verdict::NotAPark);
    }

    #[test]
    fn a_worker_scope_setting_overrides_the_default() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/w.env"), format!("{KEY}=hardware\n")).unwrap();
        let raw = crate::api::session_verbs::scoped_setting_in(home.path(), "w", KEY);
        let allowed = parse_reasons(raw.as_deref());
        assert_eq!(allowed, vec!["hardware".to_string()]);
        let p = Policy { owner: false, allowed, reason: Some("hardware".into()) };
        let (b, a) = (row("doing", None, &[]), row("backlog", Some(OUTSIDE), &[]));
        assert_eq!(judge(&p, &b, &a), Verdict::Allowed("hardware".into()));
        let p = Policy { owner: false, allowed: parse_reasons(raw.as_deref()), reason: Some("money".into()) };
        assert_eq!(judge(&p, &b, &a), Verdict::Refused, "the worker list replaced the default");
        assert!(parse_reasons(Some("")).is_empty(), "an explicit empty value allows nothing");
    }

    type Seed<'a> = (&'a str, &'a str, &'a str, &'a str, i64, &'a str, &'a str, &'a str);
    fn seed(conn: &rusqlite::Connection, (id, status, session, owner_type, archived, src, deps, log): Seed<'_>) {
        conn.execute(
            "INSERT INTO issues (id, title, \"desc\", status, session, creator, owner_type, archived, \
             source_ref, depends_on, log, created, updated, rev) \
             VALUES (?1, 'x', 'body', ?2, ?3, ?3, ?4, ?5, ?6, ?7, ?8, 1, 1, 1)",
            rusqlite::params![id, status, session, owner_type, archived, src, deps, log],
        )
        .unwrap();
    }

    #[test]
    fn reconcile_moves_only_disallowed_worker_parks_and_is_idempotent() {
        let conn = crate::db::migrate::test_memdb();
        seed(&conn, ("SP-1", "backlog", "summon", "agent", 0, OUTSIDE, "[]", ""));
        seed(&conn, ("SP-2", "needsyou", "summon", "agent", 0, OUTSIDE, "[]", ""));
        seed(&conn, ("SP-3", "backlog", "summon", "human", 0, OUTSIDE, "[]", ""));
        seed(&conn, ("SP-4", "backlog", "summon", "agent", 1, OUTSIDE, "[]", ""));
        seed(&conn, ("SP-5", "backlog", "summon", "agent", 0, OUTSIDE, "[\"SP-9\"]", ""));
        seed(&conn, ("SP-6", "backlog", "summon", "agent", 0, OUTSIDE, "[]", "`10:00` w: blocked_reason: money"));
        seed(&conn, ("SP-7", "done", "summon", "agent", 0, OUTSIDE, "[]", ""));
        seed(&conn, ("SP-8", "backlog", "", "agent", 0, OUTSIDE, "[]", ""));
        let allowed = |_: &str| parse_reasons(None);

        let (dry, _) = reconcile(&conn, 5, false, &allowed).unwrap();
        assert_eq!(dry.iter().filter(|v| v.verdict == "would_move_to_todo").count(), 2);
        let status = |id: &str| conn.query_row("SELECT status FROM issues WHERE id=?1", [id], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(status("SP-1"), "backlog", "a dry run writes nothing");

        let (v, _) = reconcile(&conn, 5, true, &allowed).unwrap();
        let moved: Vec<_> = v.iter().filter(|v| v.verdict == "moved_to_todo").map(|v| v.id.as_str()).collect();
        assert_eq!(moved, vec!["SP-1", "SP-2"]);
        for id in ["SP-1", "SP-2"] {
            assert_eq!(status(id), "todo");
            let desc: String = conn.query_row("SELECT \"desc\" FROM issues WHERE id=?1", [id], |r| r.get(0)).unwrap();
            assert!(desc.starts_with("body") && desc.contains(NOTE_TAG) && desc.contains(KEY), "{desc}");
        }
        for (id, want) in [("SP-3", "backlog"), ("SP-4", "backlog"), ("SP-5", "backlog"), ("SP-6", "backlog"), ("SP-7", "done"), ("SP-8", "backlog")] {
            assert_eq!(status(id), want, "{id} must be left alone");
        }
        let verdict = |id: &str| v.iter().find(|c| c.id == id).map(|c| c.verdict);
        assert_eq!(verdict("SP-3"), Some("kept_owner_card"));
        assert_eq!(verdict("SP-6"), Some("kept_allowed_reason"));
        assert_eq!(verdict("SP-4"), None, "archived cards are not even considered");

        let (again, _) = reconcile(&conn, 6, true, &allowed).unwrap();
        assert!(again.iter().all(|v| v.verdict != "moved_to_todo"), "second pass moves nothing");
        let s = summary(&v, true);
        assert_eq!(s["moved_per_worker"]["summon"], 2);
        assert_eq!(s["measured"], true);
    }
}
