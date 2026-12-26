//! The people of a server whose sign-in is its cloud's (Cognito): `/api/org/people`.
//!
//! On such a server an invitation link lets nobody in, because the sign-in comes first. So Team settings asks the
//! root-run helper beside amux (`cloud/aws/server/people.py`, which holds the only permission to touch the sign-in
//! service) and shows its answer: who is here, how they sign in, who added them, and whether they are on. The helper
//! answers amux's own user alone, on a socket a sealed worker cannot see. Anywhere else there is no socket and this says
//! `available: false`, so the dashboard shows the invitations it always did.
//!
//! A one-time password passes through once, in the answer to the owner who asked. It is never logged or stored.

use super::{org, AppState};
use axum::{extract::{Path, State}, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::{get, post}, Json, Router};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::time::Duration;

const SOCKET: &str = "/run/amux-people/sock";

pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(list).post(add)).route("/{email}/access", post(access)).route("/{email}/{op}", post(change))
}

fn socket() -> std::path::PathBuf {
    std::env::var("AMUX_PEOPLE_SOCKET").unwrap_or_else(|_| SOCKET.into()).into()
}

/// One question, one answer. Blocking: called off the async threads.
fn ask_at(path: &std::path::Path, q: &Value) -> std::io::Result<Value> {
    let mut s = std::os::unix::net::UnixStream::connect(path)?;
    s.set_read_timeout(Some(Duration::from_secs(60)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    s.write_all(format!("{q}\n").as_bytes())?;
    let mut out = String::new();
    s.take(4 << 20).read_to_string(&mut out)?;
    serde_json::from_str(&out).map_err(std::io::Error::other)
}

async fn ask(q: Value) -> Response {
    let (op, at) = (q["op"].as_str().unwrap_or("").to_string(), socket());
    let got = tokio::task::spawn_blocking(move || ask_at(&at, &q)).await;
    let (status, body) = match got {
        Ok(Ok(v)) if v["ok"] == true => (StatusCode::OK, v),
        Ok(Ok(v)) => (StatusCode::CONFLICT, json!({ "error": v["error"].as_str().unwrap_or("refused"), "code": "people_refused" })),
        other => {
            let why = match other { Ok(Err(e)) => e.to_string(), Err(e) => e.to_string(), Ok(Ok(_)) => String::new() };
            tracing::warn!(op, why, measured = true, n_considered = 1, verdict = "people_helper_unreachable", "the helper that looks after sign-ins did not answer");
            (StatusCode::BAD_GATEWAY, json!({ "error": "The part of this server that looks after sign-ins did not answer. Try again in a minute.", "code": "people_helper_unreachable" }))
        }
    };
    if op != "list" {
        tracing::info!(op, status = status.as_u16(), verdict = if status == StatusCode::OK { "people_changed" } else { "people_not_changed" }, "a change to who may sign in");
    }
    // A one-time password may be in this: no cache keeps it.
    (status, [("cache-control", "no-store")], Json(body)).into_response()
}

fn not_the_owner() -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "error": "who may sign in is the owner's", "code": "owner_only" }))).into_response()
}

async fn list(headers: HeaderMap) -> Response {
    // The list is everyone's address, so reading it is the owner's as well.
    if !super::standing_approvals::is_owner_request(&headers) {
        return not_the_owner();
    }
    if !socket().exists() {
        return Json(json!({ "available": false })).into_response();
    }
    ask(json!({ "op": "list" })).await
}

/// The name kept beside the change: who asked, as the server proved it.
fn by(headers: &HeaderMap) -> String {
    super::attribution::label(&super::attribution::decider(headers))
}

async fn add(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let email = body["email"].clone();
    scoped(state, headers, "add", email, body).await
}

async fn access(State(state): State<AppState>, Path(email): Path<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    scoped(state, headers, "access", json!(email), body).await
}

/// A person's access is a team's, chosen with the checks an invitation gets.
async fn scoped(state: AppState, headers: HeaderMap, op: &str, email: Value, body: Value) -> Response {
    let bad = |v: Value| (StatusCode::BAD_REQUEST, Json(v)).into_response();
    let scope = {
        let conn = match state.store.read() {
            Ok(c) => c,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
        };
        match org::scope_from_body(&conn, &body) {
            Ok((level, _)) if level == "global" => "global".to_string(),
            Ok((level, name)) if level == "group" => format!("group:{name}"),
            Ok(_) => return bad(json!({ "error": "Choose a team for everyone or for one group. A team for one worker can't be used here.", "code": "scope_not_offered" })),
            Err(v) => return bad(v),
        }
    };
    ask(json!({ "op": op, "email": email, "scope": scope, "by": by(&headers) })).await
}

async fn change(Path((email, op)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if !matches!(op.as_str(), "off" | "on" | "reset") {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "unknown change" }))).into_response();
    }
    ask(json!({ "op": op, "email": email, "by": by(&headers) })).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_question_gets_the_helpers_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let t = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(c.try_clone().unwrap()), &mut line).unwrap();
            c.write_all(b"{\"ok\":true,\"people\":[]}\n").unwrap();
            line
        });
        assert_eq!(ask_at(&path, &json!({"op":"list"})).unwrap()["ok"], true);
        assert_eq!(t.join().unwrap(), "{\"op\":\"list\"}\n");
        assert!(ask_at(&dir.path().join("none"), &json!({})).is_err(), "no helper is an error, never an empty list");
    }

    #[tokio::test]
    async fn a_worker_neither_reads_nor_changes_who_may_sign_in() {
        let mut h = HeaderMap::new();
        h.insert("x-amux-session", "some-worker".parse().unwrap());
        assert_eq!(list(h).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(change(Path(("a@b.example".into(), "delete".into())), HeaderMap::new()).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(change(Path(("a@b.example".into(), "signed_out".into())), HeaderMap::new()).await.status(), StatusCode::NOT_FOUND, "the door's own question");
    }
}
