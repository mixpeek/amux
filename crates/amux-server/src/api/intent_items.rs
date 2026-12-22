//! Reminders and to-dos for Home (docs/design/intent-first.md).
//!
//! A reminder is a schedule the person's helper set; a to-do is a card tagged
//! `todo` on their own board. Ideas and Goals, which amux inferred from
//! messages, email and calendar and kept working on by itself, are gone
//! (owner, 2026-12-22: "get rid of all the goals and ideas").

use super::AppState;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/intent/reminders", get(reminders))
        .route("/api/intent/todos", get(list_todos).post(add_todo))
}

/// Reminders a helper set for an outcome (`amux wake` one-time schedules on
/// the helpers outcomes are routed to), still to come. Shown in the
/// conversation that set it.
async fn reminders(State(state): State<AppState>) -> Response {
    let helpers: BTreeSet<String> = match super::intent_store::all_outcomes(&state) {
        Ok(rows) => rows.into_iter().map(|o| o.worker).filter(|w| !w.is_empty()).collect(),
        Err(e) => return Json(json!({"reminders": [], "measured": false, "n_considered": 0, "why_unmeasured": e})).into_response(),
    };
    let now = chrono::Local::now().naive_local();
    // A reminder is a scheduler entry a helper set with `amux wake`: once, or
    // repeating (`--every`). amux's own checks are shell
    // schedules and are not reminders.
    type Row = (String, String, String, Option<String>, i64, Option<String>, String);
    let rows: Vec<Row> = state.store.read().ok().and_then(|c| {
        let mut st = c.prepare("SELECT id, title, session, next_run, created, \
            CASE WHEN sched_type='recurring' THEN schedule_expr END, COALESCE(command,'') FROM schedules \
            WHERE enabled=1 AND deleted IS NULL AND kind<>'shell' AND sched_type IN ('once','recurring')").ok()?;
        let r = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<String>>(2)?.unwrap_or_default(), r.get(3)?,
            r.get::<_, i64>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, String>(6)?))).ok()?;
        Some(r.flatten().collect())
    }).unwrap_or_default();
    let n = rows.len();
    let mut out: Vec<Value> = rows.into_iter()
        .filter(|(_, _, sess, _, _, _, _)| helpers.contains(sess))
        .filter_map(|(id, title, sess, next, created, every, command)| {
            let next = next?;
            let when = chrono::NaiveDateTime::parse_from_str(&next, "%Y-%m-%dT%H:%M:%S")
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(&next, "%Y-%m-%dT%H:%M"))
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(&next, "%Y-%m-%d %H:%M:%S")).ok()?;
            (when > now).then(|| json!({"id": id, "title": reminder_title(&title), "when": when.format("%Y-%m-%dT%H:%M").to_string(),
                "worker": sess, "created": created, "every": every.filter(|e| !e.is_empty()),
                "conv": conv_named(&command)}))
        })
        .collect();
    out.sort_by(|a, b| a["when"].as_str().cmp(&b["when"].as_str()));
    let (out, folded) = fold_repeats(out);
    Json(json!({"reminders": out, "folded": folded, "measured": true, "n_considered": n})).into_response()
}

/// The conversation a reminder's prompt names (`amux post 'o:<id>'`, as the
/// brief asks), so a conversation shows its own reminders and not another
/// goal's on the same helper (walkthrough run 2).
pub(crate) fn conv_named(command: &str) -> Option<String> {
    let i = command.find("o:o")?;
    let id: String = command[i + 2..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    (id.len() > 3).then(|| format!("o:{id}"))
}

/// One reminder per subject in each conversation: a goal's checks setting
/// "Check Ezra's Hudson Prep application" again and again filled Goals with
/// twenty rows (walkthrough). Two conversations that each set the same title
/// keep one each, so each still shows its own (land review). Kept: the
/// soonest; returned: how many folded.
pub(crate) fn fold_repeats(sorted: Vec<Value>) -> (Vec<Value>, usize) {
    let mut seen = BTreeSet::new();
    let before = sorted.len();
    let out: Vec<Value> = sorted.into_iter().filter(|r| {
        let whose = r["conv"].as_str().or(r["worker"].as_str()).unwrap_or("").to_string();
        seen.insert((whose, fingerprint(r["title"].as_str().unwrap_or(""))))
    }).collect();
    let folded = before - out.len();
    (out, folded)
}

/// A wake prompt's first line, as a person reads a reminder: no "Remind Dana
/// to", no instructions to the helper after it.
pub(crate) fn reminder_title(title: &str) -> String {
    let first = title.lines().next().unwrap_or("").trim();
    let t = first.trim_start_matches("wake:").trim().trim_start_matches("Reminder:").trim();
    let cut: String = t.chars().take(90).collect();
    if cut.is_empty() { "Reminder".into() } else { cut }
}

fn bad(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

/// A title reduced to its words, so one pass never offers what an earlier
/// pass already offered (or the owner dismissed).
pub(crate) fn fingerprint(title: &str) -> String {
    title
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2 && !["the", "and", "for", "your", "with", "from", "this", "that"].contains(w))
        .collect::<Vec<_>>()
        .join("-")
}

// ---- the sources a pass reads ------------------------------------------------

// ---- the pass ------------------------------------------------------------------

// ---- ideas and goals are board cards ----------------------------------------------
//
// An idea is a backlog card tagged `idea`; a goal is a card tagged `goal` on
// its helper's board. Both are `owner_type: human` (the owner's own), so no
// dispatcher picks them up, prompts the helper about them or promotes them
// (board_drive filters on owner_type agent). The request starting one is the
// card's `next_action`; what it came from is listed in its description; a
// goal's due date is the card's `due`, which makes it Tracking.

const CREATOR: &str = "amux-intent";

/// Every old goal card's id (amux made them until 2026-12-22). A goal's
/// conversation is never a chat (with archived goals left out, 152 of the
/// owner's 153 chats were old goals, 2026-12-22).
pub(crate) fn goal_ids(state: &AppState) -> BTreeSet<String> {
    let Ok(c) = state.store.read() else { return Default::default() };
    let Ok(mut st) = c.prepare("SELECT issue_id FROM issue_tags WHERE tag='goal'") else { return Default::default() };
    st.query_map([], |r| r.get::<_, String>(0)).map(|r| r.flatten().collect()).unwrap_or_default()
}

/// A response body from a board handler called in-process.
async fn body_of(resp: Response) -> (bool, Value) {
    let ok = resp.status().is_success();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap_or_default();
    (ok, serde_json::from_slice(&bytes).unwrap_or(json!({})))
}

/// Create the card through the board's own create (attributed to amux-intent,
/// tagged, so intake never folds it into another card).
async fn create_card(state: &AppState, body: Value) -> Result<String, String> {
    let (ok, v) = body_of(super::board::create_item(State(state.clone()), HeaderMap::new(), Json(body)).await).await;
    if !ok || v.get("card_created") == Some(&json!(false)) {
        return Err(format!("the board did not create the card: {}", v["error"].as_str().unwrap_or(&v.to_string())));
    }
    v["id"].as_str().map(str::to_string).ok_or_else(|| "the board answered with no card id".into())
}

/// Change a card through the board's own update. Done carries its evidence.
pub(crate) async fn patch_card(state: &AppState, id: &str, mut body: Value) -> Result<(), String> {
    if body["status"] == "done" && body.get("evidence").is_none() {
        body["evidence"] = json!("none: the owner closed it from Home");
    }
    if body.get("status").is_some() {
        body["gate_ack"] = json!(true);
    }
    let (ok, v) = body_of(super::board::patch_item(State(state.clone()), Path(id.to_string()),
        super::org::policy_headers(CREATOR), Json(body)).await).await;
    if ok { Ok(()) } else { Err(format!("the board refused the change to {id}: {}", v["error"].as_str().unwrap_or(&v.to_string()))) }
}

/// The owner's open to-dos (cards tagged todo on their own board).
async fn list_todos(State(state): State<AppState>) -> Response {
    let v = todos(&state);
    Json(json!({"measured": true, "n_considered": v.len(), "todos": v})).into_response()
}

/// A to-do she asked a helper for: a card on her own board (unassigned,
/// `owner_type: human`, tagged `todo`), made through the board's own create.
/// A helper cannot write to its board (new workers have their board switches
/// off, owner ruling 2026-11-02), so it asks here (owner, 2026-11-13).
/// The caller is the helper (`X-Amux-Session`); its name goes in the card.
async fn add_todo(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let title: String = body["title"].as_str().unwrap_or("").trim().chars().take(120).collect();
    if title.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "say what the to-do is (title)");
    }
    let helper = super::email::hdr_lane(&headers).unwrap_or_default();
    let mut card = json!({"title": title, "status": "todo", "session": "", "owner_type": "human", "creator": CREATOR,
        "type": "chore", "tags": ["todo"],
        "desc": if helper.is_empty() { "Asked for in Chat.".to_string() } else { format!("Asked for in Chat; noted by {helper}.") }});
    if let Some(d) = body["due"].as_str().filter(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok()) {
        card["due"] = json!(d);
    }
    match create_card(&state, card).await {
        Ok(id) => {
            tracing::info!(card = %id, helper = %helper, measured = true, n_considered = 1, verdict = "intent_todo_added",
                "intent: a to-do she asked for is a card on her board");
            Json(json!({"ok": true, "id": id, "title": title})).into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, helper = %helper, measured = true, n_considered = 1, verdict = "intent_todo_not_added",
                "intent: a to-do could not be carded");
            bad(StatusCode::BAD_GATEWAY, e)
        }
    }
}

/// Her open to-dos (cards tagged `todo`), newest first.
pub(crate) fn todos(state: &AppState) -> Vec<Value> {
    let Ok(c) = state.store.read() else { return vec![] };
    let Ok(mut st) = c.prepare(
        "SELECT i.id, i.title, i.status, i.due FROM issues i JOIN issue_tags t ON t.issue_id = i.id \
         WHERE t.tag = 'todo' AND i.status IN ('backlog','todo','doing','review') AND COALESCE(i.archived,0) = 0 \
         AND i.deleted IS NULL ORDER BY i.created DESC LIMIT 50") else { return vec![] };
    st.query_map([], |r| Ok(json!({"id": r.get::<_, String>(0)?, "title": r.get::<_, String>(1)?,
        "status": r.get::<_, String>(2)?, "due": r.get::<_, Option<String>>(3)?})))
        .map(|rows| rows.flatten().collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::reminder_title;

    #[test]
    fn a_reminder_names_its_conversation_and_repeats_fold() {
        use super::{conv_named, fold_repeats};
        use serde_json::json;
        assert_eq!(conv_named("Post the reminder here with amux post 'o:o01abc9z' then stop").as_deref(), Some("o:o01abc9z"));
        assert_eq!(conv_named("Post the reminder"), None);
        let r = |t: &str, w: &str| json!({"title": t, "when": w});
        let (out, folded) = fold_repeats(vec![r("Check Ezra's Hudson Prep application", "2026-11-14T09:00"),
            r("Call the camp", "2026-11-15T10:00"), r("Check Ezra's Hudson Prep application!", "2026-11-16T09:00")]);
        assert_eq!(folded, 1);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["when"], "2026-11-14T09:00", "the soonest is kept");
        // The same title in two conversations: one each, so each shows its own.
        let c = |conv: &str| json!({"title": "Check the application", "when": "2026-11-14T09:00", "conv": conv});
        let (out, folded) = fold_repeats(vec![c("o:oa"), c("o:ob"), c("o:oa")]);
        assert_eq!((out.len(), folded), (2, 1));
    }

    #[test]
    fn a_reminder_reads_as_a_reminder() {
        assert_eq!(reminder_title("Reminder: call Marcy Feld about Rafi\nThen post it with amux post"), "call Marcy Feld about Rafi");
        assert_eq!(reminder_title(""), "Reminder");
        assert_eq!(reminder_title("wake: Reminder: sign Rafi's slip"), "sign Rafi's slip");
    }
}
