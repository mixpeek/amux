//! A message sent to a worker's Chat tab while a reply is running is queued,
//! and the queue is VISIBLE: the history snapshot and every queue event carry
//! the waiting messages' words, not only a count.
//!
//! 2026-12-08, verifying "in worker chat make sure queueing/steering works" in
//! the live dashboard: a second message sent mid-reply left the composer and
//! showed only as "1 message queued" until its turn began. Delivery was right
//! (each message answered once, in order); what was queued could not be seen.
//!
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

// Holds a turn open while a marker file exists, so the test decides when the
// running reply ends instead of racing a sleep.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
sid=""
while [ $# -gt 0 ]; do
  # Before the first turn the server asks for --help, with no prompt: that is not a turn's start.
  case "$1" in --session-id|--resume) sid="$2"; shift;; --help) exit 0;; esac
  shift
done
input=$(cat)
: > "$FAKE_STARTED"
i=0
while [ -f "$FAKE_HOLD" ] && [ $i -lt 3600 ]; do sleep 0.05; i=$((i+1)); done
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$sid\",\"model\":\"fake-model\"}"
python3 -c 'import json,sys; print(json.dumps({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"echo: "+sys.argv[1]}}}))' "$input"
printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"$sid\",\"total_cost_usd\":0}"
"#;

/// How long a turn may take to start or finish. The provider is a shell
/// script, but a turn first composes the chat's context, and on a loaded host
/// (the land gate on a box at load 50) that took longer than the 5s and 10s
/// this test first allowed, while CI passed it in 1.2s. A pass returns as
/// soon as the state is reached, so the bound only matters when it fails.
const PATIENCE: Duration = Duration::from_secs(90);

#[tokio::test]
async fn a_message_queued_behind_a_chat_reply_is_listed_with_its_words_and_answered_once() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("amux-home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let fake = tmp.path().join("fake-claude");
    std::fs::write(&fake, FAKE_CLAUDE).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
    let hold = tmp.path().join("hold");
    // The fake writes this once it has read its prompt. A turn reads as busy
    // before its prompt is built, and the prompt's context lists the owner's
    // recent words, so a second message sent on "busy" alone could land in
    // the first prompt under load (land gate, 2026-12-08).
    let started = tmp.path().join("started");
    std::fs::write(&hold, "").unwrap();
    unsafe {
        std::env::set_var("AMUX_HOME", &home);
        std::env::set_var("AMUX_CHAT_CLAUDE_BIN", &fake);
        std::env::set_var("FAKE_HOLD", &hold);
        std::env::set_var("FAKE_STARTED", &started);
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
    let (st, r) = call(&app, "POST", "/api/sessions",
        Some(json!({"name": "code-lane", "dir": repo, "start": false}))).await;
    assert_eq!(st, StatusCode::CREATED, "{r}");

    // The Chat tab's two sends, as the dashboard makes them (no session
    // header = the owner; a msg_id per send).
    let send = |text: &'static str, id: &'static str| {
        let app = app.clone();
        async move { call(&app, "POST", "/api/sessions/code-lane@chat/send", Some(json!({"text": text, "msg_id": id}))).await }
    };
    let (st, r) = send("first question, ANSWER-A", "msg-a").await;
    assert_eq!(st, StatusCode::OK, "{r}");
    // Wait until the first reply is running (its provider is held open).
    let mut h = Value::Null;
    let until = std::time::Instant::now() + PATIENCE;
    while std::time::Instant::now() < until {
        h = call(&app, "GET", "/api/sessions/code-lane@chat/chat", None).await.1;
        if h["busy"] == true && h["queued"] == 0 && h["messages"].as_array().is_some_and(|m| !m.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(h["busy"], true, "the first reply is running: {h}");
    for _ in 0..400 {
        if started.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(started.exists(), "the first reply's provider read its prompt");

    let (st, r) = send("second question, ANSWER-B", "msg-b").await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert!(r["message"].as_str().unwrap_or("").starts_with("queued"), "a send during a reply is queued: {r}");

    let (_, h) = call(&app, "GET", "/api/sessions/code-lane@chat/chat", None).await;
    assert_eq!(h["queued"], 1, "{h}");
    let queue = h["queue"].as_array().unwrap_or_else(|| panic!("the snapshot lists the queue: {h}"));
    assert_eq!(queue.len(), 1, "{h}");
    assert_eq!(queue[0]["text"], "second question, ANSWER-B", "the queued words are visible: {h}");
    assert_eq!(queue[0]["msg_id"], "msg-b", "the client reconciles a queued message by id: {h}");
    assert_eq!(queue[0]["origin"], "owner");
    let users = |h: &Value| h["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").count();
    assert_eq!(users(&h), 1, "a queued message is not yet in the transcript: {h}");

    // End the first reply: the queued message runs next, exactly once.
    std::fs::remove_file(&hold).unwrap();
    let mut h = Value::Null;
    let until = std::time::Instant::now() + PATIENCE;
    while std::time::Instant::now() < until {
        h = call(&app, "GET", "/api/sessions/code-lane@chat/chat", None).await.1;
        let replies = h["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").count();
        if replies >= 2 && h["busy"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(h["busy"], false, "{h}");
    assert_eq!(h["queued"], 0, "{h}");
    assert_eq!(h["queue"], json!([]), "an answered message leaves the queue: {h}");
    let msgs = h["messages"].as_array().unwrap();
    let user_ids: Vec<&str> = msgs.iter().filter(|m| m["role"] == "user").filter_map(|m| m["msg_id"].as_str()).collect();
    assert_eq!(user_ids, ["msg-a", "msg-b"], "each message recorded once, in the order sent: {h}");
    let replies: Vec<&str> = msgs.iter().filter(|m| m["role"] == "assistant").filter_map(|m| m["text"].as_str()).collect();
    assert_eq!(replies.len(), 2, "{h}");
    assert!(replies[0].contains("ANSWER-A") && !replies[0].contains("ANSWER-B"), "{h}");
    assert!(replies[1].contains("ANSWER-B"), "the queued message got its own turn: {h}");

    // Three at once: one is sent while the first one's prompt is built, one waits behind both. Each
    // prompt holds its own question and the earlier ones, never one that still waits.
    for (text, id) in [("third question, ANSWER-C", "msg-c"), ("fourth question, ANSWER-D", "msg-d"), ("fifth question, ANSWER-E", "msg-e")] {
        let (st, r) = send(text, id).await;
        assert_eq!(st, StatusCode::OK, "{r}");
    }
    let mut h = Value::Null;
    let until = std::time::Instant::now() + PATIENCE;
    while std::time::Instant::now() < until {
        h = call(&app, "GET", "/api/sessions/code-lane@chat/chat", None).await.1;
        if h["messages"].as_array().unwrap().len() >= 10 && h["busy"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let replies: Vec<&str> = h["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").filter_map(|m| m["text"].as_str()).collect();
    assert_eq!(replies.len(), 5, "{h}");
    let holds = |i: usize| ["ANSWER-C", "ANSWER-D", "ANSWER-E"].map(|a| replies[i].contains(a));
    assert_eq!((holds(2), holds(3), holds(4)), ([true, false, false], [true, true, false], [true, true, true]), "{h}");
}
