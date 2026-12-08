//! An owner's message typed in a worker's Chat tab goes to that worker through
//! the worker's own /send, the handler the terminal composer uses, and the
//! Chat tab's companion is told it was delivered.
//!
//! Ethan, 2026-12-08: "make sure chat messages go through the same shit as
//! terminal". Measured on mxp-decomp: a Chat tab message sent at 14:30:21
//! reached the worker at 14:34:40, when the companion's turn relayed it with
//! `amux send`, and the owner's row carried no delivery receipt.
//!
//! The worker here is a chat-type worker so the test needs no tmux: its /send
//! runs a headless turn against a fake provider, which echoes what it was given.
//! Own process, because AMUX_HOME is global.
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

async fn call(app: &axum::Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let b = Request::builder().method(method).uri(path);
    let req = match body {
        Some(v) => b.header("Content-Type", "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

const FAKE_CLAUDE: &str = r#"#!/bin/sh
sid=""
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) sid="$2"; shift;; esac
  shift
done
input=$(cat)
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$sid\",\"model\":\"fake-model\"}"
python3 -c 'import json,sys; print(json.dumps({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"echo: "+sys.argv[1]}}}))' "$input"
printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"$sid\",\"total_cost_usd\":0}"
"#;

async fn replies(app: &axum::Router, lane: &str, n: usize) -> Value {
    let mut h = Value::Null;
    for _ in 0..400 {
        h = call(app, "GET", &format!("/api/sessions/{lane}/chat"), None).await.1;
        let got = h["messages"].as_array().map(|m| m.iter().filter(|x| x["role"] == "assistant").count()).unwrap_or(0);
        if got >= n && h["busy"] == false {
            return h;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{lane} never produced {n} replies: {h}");
}

#[tokio::test]
async fn an_owner_chat_tab_message_reaches_the_worker_through_its_own_send() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("amux-home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let fake = tmp.path().join("fake-claude");
    std::fs::write(&fake, FAKE_CLAUDE).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
    unsafe {
        std::env::set_var("AMUX_HOME", &home);
        std::env::set_var("AMUX_CHAT_CLAUDE_BIN", &fake);
    }
    let app = router(AppState {
        store: Arc::new(Store::open(&tmp.path().join("t.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let (st, r) = call(&app, "POST", "/api/sessions",
        Some(json!({"name": "direct-lane", "worker_type": "chat", "start": false}))).await;
    assert_eq!(st, StatusCode::CREATED, "{r}");
    let (st, r) = call(&app, "POST", "/api/sessions/direct-lane/start", Some(json!({}))).await;
    assert!(st.is_success(), "{r}");

    // The Chat tab's send, exactly as the dashboard makes it (no session
    // header = the owner).
    let body = json!({"text": "MARKER-7 please run the export", "record_history": true, "msg_id": "m-direct-1"});
    let (st, r) = call(&app, "POST", "/api/sessions/direct-lane@chat/send", Some(body.clone())).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert_eq!(r["delivered_to"], "direct-lane", "the worker's own send answered: {r}");
    assert_eq!(r["delivery_path"], "send", "{r}");
    assert_eq!(r["chat"]["ok"], true, "the companion took it too: {r}");

    // The worker got the owner's words, once, without waiting for any
    // companion turn to relay them.
    let w = replies(&app, "direct-lane", 1).await;
    let users: Vec<&str> = w["messages"].as_array().unwrap().iter()
        .filter(|m| m["role"] == "user").filter_map(|m| m["text"].as_str()).collect();
    assert_eq!(users, ["MARKER-7 please run the export"], "{w}");

    // The companion's transcript shows the owner's words as typed; the model
    // was told the message was already delivered and not to send it again.
    let c = replies(&app, "direct-lane@chat", 1).await;
    let msgs = c["messages"].as_array().unwrap();
    let user = msgs.iter().find(|m| m["role"] == "user").unwrap();
    assert_eq!(user["text"], "MARKER-7 please run the export", "{c}");
    let reply = msgs.iter().find(|m| m["role"] == "assistant").and_then(|m| m["text"].as_str()).unwrap_or("");
    assert!(reply.contains("already sent to direct-lane") && reply.contains("Do not send it to direct-lane again"),
        "the companion model read the delivery note: {reply}");

    // A retry of the same send (the outbox after a lost answer) delivers nothing twice.
    let (st, r) = call(&app, "POST", "/api/sessions/direct-lane@chat/send", Some(body)).await;
    assert!(st.is_success(), "{r}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let w = replies(&app, "direct-lane", 1).await;
    let n = w["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").count();
    assert_eq!(n, 1, "the worker's send deduped the retry by msg_id: {w}");
    let c = replies(&app, "direct-lane@chat", 1).await;
    let n = c["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").count();
    assert_eq!(n, 1, "the companion deduped the retry by msg_id: {c}");

    // A lane's send to a Chat tab is not the owner's and keeps the companion path.
    let req = Request::builder().method("POST").uri("/api/sessions/direct-lane@chat/send")
        .header("Content-Type", "application/json").header("x-amux-session", "some-helper")
        .body(Body::from(json!({"text": "helper note", "msg_id": "m-helper"}).to_string())).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let r: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert!(r.get("delivered_to").is_none(), "a lane's Chat tab send is not routed to the worker: {r}");
}

#[tokio::test]
async fn a_stopped_worker_keeps_the_companion_path() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("amux-home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    unsafe {
        std::env::set_var("AMUX_HOME", &home);
        std::env::set_var("AMUX_CHAT_CLAUDE_BIN", "/usr/bin/true");
    }
    let app = router(AppState {
        store: Arc::new(Store::open(&tmp.path().join("t.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let (st, r) = call(&app, "POST", "/api/sessions", Some(json!({"name": "stopped-lane", "dir": repo, "start": false}))).await;
    assert_eq!(st, StatusCode::CREATED, "{r}");
    let (st, r) = call(&app, "POST", "/api/sessions/stopped-lane@chat/send",
        Some(json!({"text": "is it done?", "msg_id": "m-stopped"}))).await;
    assert_eq!(st, StatusCode::OK, "the owner can still ask about a stopped worker: {r}");
    assert!(r.get("delivered_to").is_none(), "nothing was sent to a stopped worker: {r}");
}
