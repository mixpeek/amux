//! `/api/bridge`: the chat bridge's surface (crate::bridge has the design).
//!
//! - `GET /api/bridge`: each platform's credential status, the links, and
//!   recent replies with their state (sent, held, failed).
//! - `POST /api/bridge/links`, `DELETE /api/bridge/links/{platform}/{conversation}`
//!   (owner only): link a conversation to a worker or group, or unlink it.
//!   The owner can also do this from the chat with `/link <target>`.
//! - `GET /api/bridge/outbound/{id}`, `POST /api/bridge/outbound/{id}/approve`
//!   (owner only): a reply held because the conversation includes someone
//!   other than the owner.
//! - `GET|POST /api/bridge/hook/whatsapp`, `POST /api/bridge/hook/slack`:
//!   platform webhooks, public, authenticated by the platform's signature.

use super::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use axum::Router;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/bridge", axum::routing::get(status_route))
        .route("/api/bridge/links", axum::routing::post(link_route))
        .route("/api/bridge/links/{platform}/{conversation}", axum::routing::delete(unlink_route))
        .route("/api/bridge/outbound/{id}", axum::routing::get(outbound_route))
        .route("/api/bridge/outbound/{id}/approve", axum::routing::post(approve_route))
        .route("/api/bridge/hook/whatsapp", axum::routing::get(whatsapp_verify_route).post(whatsapp_hook))
        .route("/api/bridge/hook/slack", axum::routing::post(slack_hook))
}

fn bad(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({"ok": false, "error": msg}))).into_response()
}

async fn status_route(State(state): State<AppState>) -> Response {
    let platforms: Vec<Value> = crate::bridge::adapters::configured().into_iter()
        .map(|(p, ok, missing)| json!({"platform": p, "configured": ok, "missing": missing})).collect();
    let (links, outbound) = match state.store.read() {
        Ok(c) => {
            let links: Vec<Value> = c.prepare("SELECT platform, conversation, kind, conv, linked_by, linked_at FROM bridge_links ORDER BY linked_at DESC")
                .and_then(|mut s| s.query_map([], |r| Ok(json!({"platform": r.get::<_, String>(0)?, "conversation": r.get::<_, String>(1)?,
                    "kind": r.get::<_, String>(2)?, "conv": r.get::<_, String>(3)?, "linked_by": r.get::<_, String>(4)?,
                    "linked_at": r.get::<_, i64>(5)?})))?.collect()).unwrap_or_default();
            let outbound: Vec<Value> = c.prepare("SELECT id, platform, conversation, state, attempts, error, created_at FROM bridge_outbound ORDER BY created_at DESC LIMIT 50")
                .and_then(|mut s| s.query_map([], |r| Ok(json!({"id": r.get::<_, String>(0)?, "platform": r.get::<_, String>(1)?,
                    "conversation": r.get::<_, String>(2)?, "state": r.get::<_, String>(3)?, "attempts": r.get::<_, i64>(4)?,
                    // Any bearer holder reads this status, so it carries no text: an
                    // error can quote the held reply. GET /api/bridge/outbound/{id},
                    // owner only, has the words (mixpeek-security, sweep unit 56).
                    "failed": r.get::<_, Option<String>>(5)?.is_some_and(|e| !e.is_empty()), "at": r.get::<_, i64>(6)?})))?.collect()).unwrap_or_default();
            (links, outbound)
        }
        Err(_) => (vec![], vec![]),
    };
    Json(json!({"platforms": platforms, "links": links, "outbound": outbound, "measured": true,
                "n_considered": links.len()})).into_response()
}

async fn link_route(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Json(b): Json<Value>) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "bridge_link_refused", "link a chat to amux") {
        return *r;
    }
    let s = |k: &str| b[k].as_str().unwrap_or("").trim().to_string();
    let (platform, conversation, target) = (s("platform"), s("conversation"), s("target"));
    if !crate::bridge::PLATFORMS.contains(&platform.as_str()) || conversation.is_empty() || target.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "platform (whatsapp, slack, telegram, discord), conversation and target are required");
    }
    let Some((stored, _)) = super::conversations::resolve_link_target(&target) else {
        return bad(StatusCode::NOT_FOUND, &format!("no worker or group named '{target}'"));
    };
    match crate::bridge::save_link(&state, &platform, &conversation, b["is_group"].as_bool().unwrap_or(false), &stored, "owner").await {
        Ok(()) => Json(json!({"ok": true, "platform": platform, "conversation": conversation, "target": stored})).into_response(),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn unlink_route(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Path((platform, conversation)): Path<(String, String)>) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "bridge_link_refused", "unlink a chat") {
        return *r;
    }
    let n = state.store.write_async(move |conn| {
        let n = conn.execute("DELETE FROM bridge_links WHERE platform=?1 AND conversation=?2", params![platform, conversation])?;
        Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
    }).await;
    match n {
        Ok(w) if w.applied => Json(json!({"ok": true})).into_response(),
        Ok(_) => bad(StatusCode::NOT_FOUND, "no such link"),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn outbound_route(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Path(id): Path<String>) -> Response {
    // The held reply's words go to the owner only, who approves them.
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "bridge_outbound_read_refused", "read a held reply") {
        return *r;
    }
    let row = state.store.read().ok().and_then(|c| c.query_row(
        "SELECT o.platform, o.conversation, o.state, p.body, p.author_name FROM bridge_outbound o JOIN conversation_posts p ON p.id=o.post_id WHERE o.id=?1",
        params![id], |r| Ok(json!({"id": id, "platform": r.get::<_, String>(0)?, "conversation": r.get::<_, String>(1)?,
            "state": r.get::<_, String>(2)?, "body": r.get::<_, String>(3)?, "author": r.get::<_, String>(4)?}))).ok());
    match row {
        Some(v) => Json(v).into_response(),
        None => bad(StatusCode::NOT_FOUND, "no reply with that id"),
    }
}

async fn approve_route(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Path(id): Path<String>) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "bridge_approve_refused", "approve a reply to someone outside") {
        return *r;
    }
    match crate::bridge::approve_by(&state, &id, &super::attribution::decider(&headers)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad(StatusCode::NOT_FOUND, &e),
    }
}

// ---- webhooks: answered at once, processed after ----------------------------

async fn whatsapp_verify_route(Query(q): Query<HashMap<String, String>>) -> Response {
    match crate::bridge::adapters::whatsapp_verify(q.get("hub.mode").map(String::as_str), q.get("hub.verify_token").map(String::as_str),
        q.get("hub.challenge").map(String::as_str)) {
        Some(c) => (StatusCode::OK, c).into_response(),
        None => {
            tracing::warn!(verdict = "bridge_whatsapp_verify_refused", "bridge: a WhatsApp webhook subscription did not carry our verify token");
            (StatusCode::FORBIDDEN, "verify token mismatch").into_response()
        }
    }
}

async fn whatsapp_hook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let sig = headers.get("x-hub-signature-256").and_then(|v| v.to_str().ok());
    if !crate::bridge::adapters::whatsapp_signature_ok(sig, &body) {
        tracing::warn!(verdict = "bridge_whatsapp_signature_refused", measured = true, n_considered = 1,
            "bridge: a WhatsApp webhook failed its signature check and was dropped");
        return (StatusCode::UNAUTHORIZED, "bad signature").into_response();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else { return (StatusCode::BAD_REQUEST, "not JSON").into_response() };
    let msgs = crate::bridge::adapters::whatsapp_parse(&v);
    tokio::spawn(async move {
        for m in msgs {
            crate::bridge::inbound(&state, m).await;
        }
    });
    StatusCode::OK.into_response()
}

async fn slack_hook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    if !crate::bridge::adapters::slack_signature_ok(h("x-slack-request-timestamp"), h("x-slack-signature"), &body,
        crate::config::now_f64() as i64) {
        tracing::warn!(verdict = "bridge_slack_signature_refused", measured = true, n_considered = 1,
            "bridge: a Slack event failed its signature check and was dropped");
        return (StatusCode::UNAUTHORIZED, "bad signature").into_response();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else { return (StatusCode::BAD_REQUEST, "not JSON").into_response() };
    if v["type"] == "url_verification" {
        return Json(json!({"challenge": v["challenge"]})).into_response();
    }
    // Every message a person writes in a channel the bot is in is a
    // `slack.message` event (`amux subscribe` matches it), linked to amux or
    // not; a linked chat's message is also posted into its Messages thread.
    if let Some((data, key)) = crate::bridge::adapters::slack_event(&v) {
        let s2 = state.clone();
        tokio::spawn(async move {
            crate::api::session_verbs::emit_event_store(&s2.store, "", "slack.message", Some(data), Some(key), "slack").await;
        });
    }
    if let Some(m) = crate::bridge::adapters::slack_parse(&v) {
        let thread = crate::bridge::adapters::slack_thread_of(&v);
        tokio::spawn(async move { crate::bridge::inbound_threaded(&state, m, thread).await; });
    }
    StatusCode::OK.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn app() -> (Router, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("bridge-test.db")).unwrap();
        crate::test_tempdirs::keep(dir);
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        (routes().with_state(state.clone()), state)
    }

    async fn get(app: &Router, uri: &str, worker: Option<&str>) -> (StatusCode, Value) {
        let mut b = Request::builder().uri(uri);
        if let Some(w) = worker {
            b = b.header("x-amux-session", w);
        }
        let res = app.clone().oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        let st = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    // mixpeek-security, sweep unit 56: a held reply's words were readable by
    // any bearer holder, from the reply itself and from its error in status.
    #[tokio::test]
    async fn a_held_reply_is_read_by_the_owner_only_and_status_carries_no_text() {
        let (app, state) = app();
        state.store.write(|conn| {
            conn.execute(
                "INSERT INTO bridge_outbound (id, post_id, platform, conversation, state, attempts, error, created_at)
                 VALUES ('ob1', 1, 'slack', 'C1', 'failed', 1, 'could not send: the secret plan', 1)", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let (st, _) = get(&app, "/api/bridge/outbound/ob1", Some("some-worker")).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, v) = get(&app, "/api/bridge", Some("some-worker")).await;
        assert_eq!(st, StatusCode::OK);
        let row = &v["outbound"][0];
        assert_eq!(row["id"], "ob1");
        assert_eq!(row["failed"], true);
        assert!(!v.to_string().contains("secret plan"), "{v}");
    }
}

// Independent security tests (amux sec-56), written from the findings and the
// pre-fix code only. Append to crates/amux-server/src/api/bridge.rs.
#[cfg(test)]
mod indep_sec56 {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    const OWNER: &str = "owner-secret-indep56";
    const BODY_MARK: &str = "INDEP56-HELD-REPLY-BODY-7f3a9c";
    const ERR_MARK: &str = "INDEP56-OUTBOUND-ERROR-TEXT-c41d02";
    const OUT_ID: &str = "4242|whatsapp|chat-indep56";
    const OUT_PATH: &str = "/api/bridge/outbound/4242%7Cwhatsapp%7Cchat-indep56";

    async fn app() -> Router {
        let mut state = crate::api::standing_approvals::tests::test_state();
        state.auth_token = Some(OWNER.into());
        state
            .store
            .write_async(|conn| {
                conn.execute(
                    "INSERT INTO conversation_posts (id, conv, author_key, author_name, body, ts) \
                     VALUES (4242, 'w:lane-indep', 'worker:lane-indep', 'lane-indep', ?1, 1)",
                    params![BODY_MARK],
                )?;
                conn.execute(
                    "INSERT INTO bridge_outbound (id, post_id, platform, conversation, state, attempts, error, created_at) \
                     VALUES (?1, 4242, 'whatsapp', 'chat-indep56', 'held', 1, ?2, 2)",
                    params![OUT_ID, format!("send failed: {ERR_MARK}: {BODY_MARK}")],
                )?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .await
            .unwrap();
        routes().with_state(state)
    }

    async fn get(app: &Router, path: &str, headers: &[(&str, String)]) -> (StatusCode, String) {
        let mut b = Request::builder().method("GET").uri(path);
        for (k, v) in headers {
            b = b.header(*k, v.as_str());
        }
        let res = app.clone().oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        let st = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (st, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn owner() -> Vec<(&'static str, String)> {
        vec![("authorization", format!("Bearer {OWNER}"))]
    }

    #[tokio::test]
    async fn exploit_a_non_owner_cannot_read_a_held_reply() {
        let app = app().await;
        let cases: Vec<(Vec<(&str, String)>, &str)> = vec![
            (vec![("x-amux-session", "lane-evil".into())], "worker header"),
            (
                vec![("x-amux-session", "lane-evil".into()), ("authorization", format!("Bearer {OWNER}"))],
                "worker header even with the owner bearer",
            ),
            (vec![], "no credential"),
            (vec![("authorization", "Bearer wrong".into())], "wrong bearer"),
        ];
        for (h, why) in cases {
            let (st, text) = get(&app, OUT_PATH, &h).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{why}: outbound/{{id}} must be refused, got {st}: {text}");
            assert!(!text.contains(BODY_MARK), "{why}: the refusal carried the held reply's body: {text}");
        }
    }

    #[tokio::test]
    async fn exploit_bridge_status_carries_no_reply_body_or_error_text() {
        let app = app().await;
        for (h, who) in [(owner(), "owner"), (vec![("x-amux-session", "lane-evil".to_string())], "worker"), (vec![], "anonymous")] {
            let (st, text) = get(&app, "/api/bridge", &h).await;
            assert!(!text.contains(BODY_MARK), "{who}: GET /api/bridge leaked the reply body ({st}): {text}");
            assert!(!text.contains(ERR_MARK), "{who}: GET /api/bridge leaked the outbound error text ({st}): {text}");
        }
    }

    #[tokio::test]
    async fn control_the_owner_reads_the_held_reply() {
        let app = app().await;
        let (st, text) = get(&app, OUT_PATH, &owner()).await;
        assert_eq!(st, StatusCode::OK, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["body"], json!(BODY_MARK), "the owner sees the held reply's body: {v}");
        assert_eq!(v["state"], json!("held"));
        // The status page still lists the reply by id and state for the owner.
        let (st, text) = get(&app, "/api/bridge", &owner()).await;
        assert_eq!(st, StatusCode::OK);
        assert!(text.contains("chat-indep56"), "the status still lists the outbound row: {text}");
        let (st, _) = get(&app, "/api/bridge/outbound/nope", &owner()).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
}
