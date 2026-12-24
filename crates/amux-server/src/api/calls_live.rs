//! A call while it is under way (docs/design/phone-calls.md).
//!
//! amux ASKS the bridge how the call is going, with a long poll per call. The
//! bridge cannot tell amux: it would need a public address for amux and a
//! credential past amux's auth, and a call on 2026-12-23's setup had neither, so
//! every result would have been lost. Asking needs nothing inbound and survives
//! an amux restart ([`resume`]).
//!
//! THE WORKER'S CONTEXT reaches the voice two ways. [`brief`] has the worker's
//! Converse sidecar write what the call needs before it is dialed, when the owner
//! gave only a goal. `ask_worker`, a tool the voice has, puts a question to the
//! same sidecar mid-call. The sidecar is told each time that an outsider may hear
//! the answer, and its words pass the secret mask. The worker's terminal, board
//! and messages are never given to the voice: whoever answers the phone can say
//! anything to it.
//!
//! `ask_owner` is for decisions. It pushes to the owner's phone and waits in the
//! Calls tab; only the owner answers it.
//!
//! Verdicts: call_briefed, call_brief_missing, call_followed, call_lost,
//! call_question, call_worker_answered, call_worker_silent, call_controlled,
//! call_control_refused, call_resumed.

use super::calls::{answered, bad, emit, env, exec, load, normalize_e164, owner_name, take_result, valid_id, TERMINAL};
use super::AppState;
use crate::config::now_f64;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::types::Value as SqlValue;
use serde_json::{json, Value};
use std::path::Path as FsPath;
use std::time::Duration;

const BRIEF_WAIT: Duration = Duration::from_secs(90);
/// Under the bridge's own limit (ASK_TIMEOUT_S, 90), so the person on the line
/// hears "I could not find that" from the worker's side and not a timeout.
const LOOKUP_WAIT: Duration = Duration::from_secs(75);
const POLL_S: u64 = 20;

/// The question a live call is waiting on: the last one asked and not replied to.
pub fn open_question(call: &Value, transcript: &Value) -> Value {
    if call["status"] != "in_progress" {
        return Value::Null;
    }
    let turns = transcript.as_array().map(Vec::as_slice).unwrap_or_default();
    let replied = |qid: &Value| turns.iter().any(|t| t["action"] == "replied" && &t["qid"] == qid);
    turns
        .iter()
        .rev()
        .find(|t| t["action"] == "asked")
        .filter(|t| !replied(&t["qid"]))
        .map_or(Value::Null, |t| json!({"id": t["qid"], "text": t["text"], "to": t["to"]}))
}

/// Where a call is handed over: the owner's phone, unless that is who we called.
pub fn transfer_number(home: &FsPath, to: &str) -> String {
    env(home, "AMUX_CALL_TRANSFER_TO")
        .or_else(|| env(home, "AMUX_OWNER_PHONE"))
        .and_then(|n| normalize_e164(&n).ok())
        .filter(|n| n != to)
        .unwrap_or_default()
}

// ── The worker's context ──

/// Put something to the worker's sidecar, as the worker. None when it has
/// nothing to say in time.
async fn ask_sidecar(state: &AppState, worker: &str, text: &str, wait: Duration) -> Result<String, String> {
    if worker.is_empty() || !super::session_verbs::env_path(worker).exists() {
        return Err("no such worker".into());
    }
    let token = super::worker_identity::mint_run(&crate::config::amux_home(), worker);
    let ident = super::converse_tools::worker_ident(worker, token.as_ref().map(|t| t.value.as_str()));
    let key = super::chat_worker::converse_key(worker);
    let (ok, status, r) = super::converse_tools::ask_lane(state, &ident, &key, text, None, wait).await;
    let reply = super::session_verbs::redact_secrets(r["reply"].as_str().unwrap_or("").trim());
    if ok && !reply.is_empty() {
        return Ok(reply.chars().take(4000).collect());
    }
    Err(format!("HTTP {status}: {}", r["error"].as_str().unwrap_or("an empty answer")))
}

const HEARD: &str = "Someone outside the company may hear every word of it, so leave out credentials, other people's \
                     details and anything internal the call does not need. Do not take any action.";

fn brief_prompt(owner: &str, who: &str, goal: &str) -> String {
    format!(
        "An AI voice agent is about to phone {who} for {owner}. Goal of the call: {goal}\n\n\
         From what you know of this work, write the facts the agent needs to reach that goal: names, dates, reference \
         numbers, preferences, what has already been said or agreed, what it may and may not agree to. Short plain \
         lines, only what you are sure of. {HEARD} If you know nothing useful, answer exactly: NOTHING"
    )
}

fn lookup_prompt(who: &str, goal: &str, question: &str) -> String {
    format!(
        "An AI voice agent is on the phone with {who} right now, waiting on you. Goal of the call: {goal}\n\
         It asks: {question}\n\nAnswer in one or two plain spoken sentences from what you know or can look up in a few \
         seconds. {HEARD} If you do not know, say so in one sentence."
    )
}

fn who(call: &Value) -> String {
    call["contact_name"].as_str().filter(|n| !n.is_empty()).or_else(|| call["to_number"].as_str()).unwrap_or("someone").to_string()
}

/// The worker writes what the call needs to know; it becomes the call's context.
async fn brief(state: &AppState, id: &str) {
    let Some(call) = load(state, id, false).await else { return };
    let s = |k: &str| call[k].as_str().unwrap_or("").to_string();
    let owner = owner_name(&crate::config::amux_home());
    let text = match ask_sidecar(state, &s("worker"), &brief_prompt(&owner, &who(&call), &s("goal")), BRIEF_WAIT).await {
        Ok(t) if t.trim_matches(['.', ' ', '*', '`']) != "NOTHING" => t,
        other => {
            tracing::warn!(target: "amux::calls", call = %id, worker = %s("worker"), why = %other.err().unwrap_or_else(|| "it knew nothing useful".into()),
                verdict = "call_brief_missing", measured = true, n_considered = 1, "a call goes ahead without a brief from its worker");
            return;
        }
    };
    let instr = super::calls::instructions(&owner, &s("goal"), &text, call["max_minutes"].as_i64().unwrap_or(10));
    let n = exec(
        state,
        "UPDATE calls SET context = ?2, instructions = ?3 WHERE id = ?1 AND status = 'approved'",
        vec![SqlValue::Text(id.to_string()), SqlValue::Text(text.clone()), SqlValue::Text(instr)],
    )
    .await
    .unwrap_or(0);
    tracing::info!(target: "amux::calls", call = %id, worker = %s("worker"), chars = text.len(), stored = n > 0, verdict = "call_briefed",
        measured = true, n_considered = 1, "the worker briefed the call");
}

/// Dial an approved call. When something has to happen first (a brief, or our
/// own bridge coming up) the caller does not wait for it: the call reads
/// `approved` until it is dialed.
pub(super) async fn prepare_and_dial(state: &AppState, id: &str, with_brief: bool) {
    let home = crate::config::amux_home();
    let slow = with_brief || super::calls_bridge::configured(&home).is_none();
    if !slow || !super::calls_bridge::missing(&home).is_empty() {
        return super::calls::dial(state, id).await;
    }
    let (state, id) = (state.clone(), id.to_string());
    tokio::spawn(async move {
        // The bridge comes up while the worker writes.
        let warm = tokio::spawn(async move { drop(super::calls_bridge::ensure(&crate::config::amux_home()).await) });
        if with_brief {
            brief(&state, &id).await;
        }
        check(&id, "warm_bridge", warm.await);
        super::calls::dial(&state, &id).await;
    });
}

// ── Following ──

fn client(secs: u64) -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(secs)).build().unwrap_or_default()
}

/// Follow a call to its end. `resumed`: amux restarted while it was under way.
pub(super) fn follow(state: &AppState, id: &str, bridge: String, resumed: bool) {
    let (state, id) = (state.clone(), id.to_string());
    tokio::spawn(async move { follow_task(state, id, bridge, resumed).await });
}

async fn follow_task(state: AppState, id: String, bridge: String, resumed: bool) {
    let Some(call) = load(&state, &id, false).await else { return };
    let http = client(POLL_S + 15);
    let give_up = now_f64() + (call["max_minutes"].as_f64().unwrap_or(10.0) + 5.0) * 60.0;
    let (mut rev, mut seen, mut missed, mut asked) = (-1i64, resumed, 0u32, String::new());
    loop {
        let url = format!("{bridge}/calls/{id}?rev={rev}&wait={POLL_S}");
        let (code, snap) = match http.get(&url).send().await {
            Ok(r) => (r.status().as_u16(), r.json::<Value>().await.unwrap_or(Value::Null)),
            Err(_) => (0, Value::Null),
        };
        if code != 200 || snap["rev"].as_i64().is_none() {
            missed += 1;
            if code == 404 && !seen {
                tracing::info!(target: "amux::calls", call = %id, verdict = "call_followed", mode = "push", measured = true, n_considered = 1,
                    "this bridge has no live state to read; it reports the result itself");
                return;
            }
            if now_f64() > give_up || (missed >= 5 && (code == 404 || super::calls_bridge::configured(&crate::config::amux_home()).is_none())) {
                tracing::warn!(target: "amux::calls", call = %id, http = code, missed, verdict = "call_lost", measured = true, n_considered = 1,
                    "the bridge no longer knows this call");
                let r = take_result(&state, &id, &json!({"status": "failed", "error": "the call bridge stopped, so how this call ended is unknown",
                    "transcript": stored_transcript(&state, &id).await})).await;
                check(&id, "call_lost", r);
                return;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        (rev, seen, missed) = (snap["rev"].as_i64().unwrap_or(rev), true, 0);
        if snap["phase"] == "in_progress" || snap["result"].is_object() && snap["result"]["duration_s"].as_i64() > Some(0) {
            answered(&state, &id).await;
        }
        if snap["result"].is_object() {
            let r = take_result(&state, &id, &snap["result"]).await;
            tracing::info!(target: "amux::calls", call = %id, taken = r.is_ok(), verdict = "call_followed", mode = "read", measured = true,
                n_considered = 1, "the call was followed to its end");
            return;
        }
        let n = exec(
            &state,
            "UPDATE calls SET transcript = ?2 WHERE id = ?1 AND status IN ('dialing', 'in_progress') AND transcript <> ?2",
            vec![SqlValue::Text(id.clone()), SqlValue::Text(snap["transcript"].to_string())],
        )
        .await
        .unwrap_or(0);
        if n == 0 && load(&state, &id, false).await.is_none_or(|c| TERMINAL.contains(&c["status"].as_str().unwrap_or(""))) {
            return; // the bridge pushed the result first
        }
        let q = &snap["question"];
        if q["id"].as_str().is_some_and(|qid| qid != asked) {
            asked = q["id"].as_str().unwrap_or("").to_string();
            question(&state, &id, &bridge, q.clone()).await;
        }
    }
}

async fn stored_transcript(state: &AppState, id: &str) -> Value {
    load(state, id, true).await.map(|c| c["transcript"].clone()).unwrap_or_else(|| json!([]))
}

/// The voice is waiting on an answer: the worker's sidecar looks a fact up, the
/// owner makes a decision.
async fn question(state: &AppState, id: &str, bridge: &str, q: Value) {
    let Some(call) = load(state, id, false).await else { return };
    let text = q["text"].as_str().unwrap_or("").to_string();
    let to_worker = q["to"] == "worker";
    tracing::info!(target: "amux::calls", call = %id, to = %q["to"], verdict = "call_question", measured = true, n_considered = 1,
        "a live call asked a question");
    if !to_worker {
        emit(state, &call, "call.question").await;
        let body: String = text.chars().take(180).collect();
        crate::push::send_all(state, &format!("Your call to {} is asking", who(&call)), &body,
            call["worker"].as_str().unwrap_or(""), &format!("call:{id}"), &format!("/#call={id}")).await;
        return;
    }
    let (state, id, bridge) = (state.clone(), id.to_string(), bridge.to_string());
    tokio::spawn(async move {
        let worker = call["worker"].as_str().unwrap_or("").to_string();
        let prompt = lookup_prompt(&who(&call), call["goal"].as_str().unwrap_or(""), &text);
        let answer = match ask_sidecar(&state, &worker, &prompt, LOOKUP_WAIT).await {
            Ok(a) => {
                tracing::info!(target: "amux::calls", call = %id, worker = %worker, verdict = "call_worker_answered", measured = true,
                    n_considered = 1, "the worker answered a live call");
                a
            }
            Err(why) => {
                tracing::warn!(target: "amux::calls", call = %id, worker = %worker, why = %why, verdict = "call_worker_silent", measured = true,
                    n_considered = 1, "the worker had no answer for a live call");
                "That could not be found just now. Say you will check and follow up.".to_string()
            }
        };
        let (code, said) = send_control(&bridge, &id, &json!({"action": "answer", "qid": q["id"], "text": answer})).await;
        check(&id, "answer", if code.is_success() { Ok(()) } else { Err((code, said)) });
    });
}

// ── Controls ──

/// A step of a call whose failure nobody waits for: said in the log with the step's name.
fn check<T, E: std::fmt::Debug>(id: &str, step: &str, r: Result<T, E>) {
    if let Err(e) = r {
        tracing::warn!(target: "amux::calls", call = %id, step, error = ?e, verdict = "call_step_failed", measured = true, n_considered = 1,
            "a step of a phone call failed");
    }
}

async fn send_control(bridge: &str, id: &str, body: &Value) -> (StatusCode, Value) {
    match client(20).post(format!("{bridge}/calls/{id}/control")).json(body).send().await {
        Ok(r) => (
            StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
            r.json().await.unwrap_or_else(|_| json!({"error": "the call bridge gave no answer"})),
        ),
        Err(e) => (StatusCode::BAD_GATEWAY, json!({"error": format!("the call bridge did not answer: {}", e.without_url())})),
    }
}

/// `POST /api/calls/{id}/control`: `{action, text, qid}`.
pub(super) async fn control_route(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let call = if valid_id(&id) { load(&state, &id, true).await } else { None };
    let Some(call) = call else { return bad(StatusCode::NOT_FOUND, "no such call") };
    let action = body["action"].as_str().unwrap_or("").to_string();
    if !["hangup", "answer", "context", "transfer"].contains(&action.as_str()) {
        return bad(StatusCode::BAD_REQUEST, "action must be hangup, answer, context or transfer");
    }
    let caller = super::email::hdr_lane(&headers);
    // The lane header is the caller's claim: it counts as the call's own
    // worker only when that worker's minted token, if it has one, came with it.
    let token = headers.get(super::worker_identity::TOKEN_HEADER).and_then(|v| v.to_str().ok());
    let own = caller.as_deref().is_some_and(|w| {
        !w.is_empty()
            && call["worker"] == w
            && super::worker_identity::check(&crate::config::amux_home(), w, token) != super::worker_identity::Check::Invalid
    });
    // A question for the owner is a decision, and the worker's word is not theirs.
    let deciding = action == "answer" && call["question"]["to"] != "worker";
    if !own || deciding {
        if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "call_control_refused",
            if deciding { "answer a question a call asked the owner" } else { "control another worker's call" }) {
            return *r;
        }
    }
    let status = call["status"].as_str().unwrap_or("");
    if status == "approved" && action == "hangup" {
        // Not dialed yet: it never will be.
        let n = exec(&state, "UPDATE calls SET status = 'dialing', transcript = '[]' WHERE id = ?1 AND status = 'approved'",
            vec![SqlValue::Text(id.clone())]).await.unwrap_or(0);
        if n > 0 {
            let r = take_result(&state, &id, &json!({"status": "canceled", "outcome": "Canceled before it was dialed."})).await;
            check(&id, "cancel", r);
            return Json(json!({"ok": true})).into_response();
        }
    }
    if !["dialing", "in_progress"].contains(&status) {
        return bad(StatusCode::CONFLICT, &format!("this call is {status}, not under way"));
    }
    let Some(bridge) = super::calls_bridge::current(&crate::config::amux_home()) else {
        return bad(StatusCode::BAD_GATEWAY, "the call bridge is not running");
    };
    let (code, mut r) = send_control(&bridge, &id, &json!({"action": action, "text": body["text"], "qid": body["qid"]})).await;
    tracing::info!(target: "amux::calls", call = %id, action = %action, by = %caller.unwrap_or_else(|| "owner".into()), http = code.as_u16(),
        verdict = "call_controlled", measured = true, n_considered = 1, "a live call was controlled");
    r["ok"] = json!(code.is_success());
    (code, Json(r)).into_response()
}

/// After a restart: follow the calls that were under way, and settle the ones
/// that were approved and never dialed.
pub async fn resume(state: AppState) {
    let rows = state
        .store
        .read_async(|conn| {
            Ok(super::calendar::query_rows_json(conn,
                "SELECT id, status, approved_at FROM calls WHERE status IN ('approved', 'dialing', 'in_progress')", &[])?)
        })
        .await
        .unwrap_or_default();
    let n = rows.len();
    for r in rows {
        let id = r["id"].as_str().unwrap_or("").to_string();
        if r["status"] == "approved" {
            // Minutes-old: the owner is still expecting it. Older: calling now would surprise everyone.
            if now_f64() - r["approved_at"].as_f64().unwrap_or(0.0) < 300.0 {
                prepare_and_dial(&state, &id, false).await;
            } else {
                let r = exec(&state, "UPDATE calls SET status = 'dialing' WHERE id = ?1 AND status = 'approved'", vec![SqlValue::Text(id.clone())]).await;
                check(&id, "restart_mark", r);
                let r = take_result(&state, &id, &json!({"status": "failed", "error": "amux restarted before this call was dialed; place it again"})).await;
                check(&id, "restart_result", r);
            }
            continue;
        }
        match super::calls_bridge::current(&crate::config::amux_home()) {
            Some(b) => follow(&state, &id, b, true),
            None => drop(take_result(&state, &id, &json!({"status": "failed", "error": "the call bridge is gone"})).await),
        }
    }
    if n > 0 {
        tracing::info!(target: "amux::calls", n, verdict = "call_resumed", measured = true, n_considered = n, "calls under way were picked up after a restart");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_is_open_until_it_is_replied_to_or_the_call_ends() {
        let live = json!({"status": "in_progress"});
        let mut t = json!([{"who": "agent", "text": "hi"}, {"action": "asked", "qid": "a", "text": "8:30?", "to": "owner"}]);
        assert_eq!(open_question(&live, &t)["text"], "8:30?");
        assert!(open_question(&json!({"status": "completed"}), &t).is_null());
        t.as_array_mut().unwrap().push(json!({"action": "replied", "qid": "a", "result": "expired"}));
        assert!(open_question(&live, &t).is_null());
        t.as_array_mut().unwrap().push(json!({"action": "asked", "qid": "b", "text": "Which name?", "to": "worker"}));
        assert_eq!(open_question(&live, &t), json!({"id": "b", "text": "Which name?", "to": "worker"}));
    }

    #[test]
    fn a_call_is_never_transferred_to_the_number_it_called() {
        let h = tempfile::tempdir().unwrap();
        std::fs::write(h.path().join("server.env"), "AMUX_CALL_TRANSFER_TO=(212) 555-0111\n").unwrap();
        assert_eq!(transfer_number(h.path(), "+12125550100"), "+12125550111");
        assert_eq!(transfer_number(h.path(), "+12125550111"), "");
    }

    #[test]
    fn the_worker_is_told_an_outsider_may_hear_it() {
        for p in [brief_prompt("Alex", "Lucia's", "book a table"), lookup_prompt("Lucia's", "book a table", "Which name?")] {
            assert!(p.contains("outside the company") && p.contains("credentials") && p.contains("book a table"), "{p}");
        }
    }
}
