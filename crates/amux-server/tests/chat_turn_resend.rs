//! A chat turn a restart cut off BEFORE its provider started is sent again.
//!
//! Owner, 2026-12-23, on "The amux server restarted during this turn, so the
//! reply was lost. Send the message again to retry.": "should have auto
//! re-sent". The log said `reason="no_turn_files_recorded"`: the restart came
//! while the turn was being prepared, so the provider never ran and nothing of
//! the turn can repeat. Recovery now re-sends it under the SAME turn id (one
//! user message in the transcript), once: a turn lost twice is reported.
//!
//! The "previous process" is simulated by writing what it leaves on disk: the
//! in-flight marker and message in meta, and the persisted queue. Own process,
//! because AMUX_HOME is global; the two cases run in sequence in one test.
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::Request;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const FAKE_CLAUDE: &str = r#"#!/bin/sh
# The server asks once which options this CLI takes; that is not a turn.
[ "$*" = "--help" ] && exit 0
echo "$*" >> "$FAKE_ARGS_LOG"
sid=""
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) sid="$2"; shift;; esac
  shift
done
input=$(cat)
python3 -c 'import json,sys; print(json.dumps({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"echo: "+sys.argv[1]}}}))' "$input"
printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"$sid\"}"
"#;

async fn history(app: &axum::Router) -> Value {
    let req = Request::builder().uri("/api/sessions/chatty/chat").body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn settle(app: &axum::Router, replies: usize) -> Value {
    let mut h = history(app).await;
    for _ in 0..300 {
        let n = h["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").count();
        if n >= replies && h["busy"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        h = history(app).await;
    }
    h
}

#[tokio::test]
async fn a_turn_cut_off_before_its_provider_started_is_sent_again_once() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::create_dir_all(home.join("chat-state")).unwrap();
    let fake = tmp.path().join("fake-claude");
    std::fs::write(&fake, FAKE_CLAUDE).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
    let args_log = tmp.path().join("args.log");
    unsafe {
        std::env::set_var("AMUX_HOME", &home);
        std::env::set_var("AMUX_CHAT_CLAUDE_BIN", &fake);
        std::env::set_var("FAKE_ARGS_LOG", &args_log);
    }
    let dir = tmp.path().join("work");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        home.join("sessions/chatty.env"),
        format!("CC_DIR=\"{}\"\nCC_WORKER_TYPE=\"chat\"\n", dir.display()),
    )
    .unwrap();
    // What the dead process left: a turn marked in flight with its message,
    // no turn files (the restart came before the spawn), and a message queued
    // behind it.
    std::fs::write(
        home.join("sessions/chatty.meta.json"),
        json!({"chat_running": true, "chat_inflight_turn": "TURN-PREP",
               "chat_inflight_item": {"text": "whats the status?", "origin": "owner", "msg_id": "m-1"}})
        .to_string(),
    )
    .unwrap();
    // A crash during an earlier recovery already queued the re-send (the
    // queue was written, meta not yet cleared): it must not be queued twice.
    std::fs::write(
        home.join("chat-state/chatty.queue.json"),
        json!([{"text": "whats the status?", "origin": "owner", "msg_id": "m-1", "resent_turn": "TURN-PREP"},
               {"text": "queued behind it", "origin": "owner"}]).to_string(),
    )
    .unwrap();

    let store = Arc::new(Store::open(&tmp.path().join("t.db")).unwrap());
    let state = AppState {
        store,
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let app = router(state.clone());

    let (workers, interrupted, resumed) = amux_server::api::chat_worker::recover_all(&state).await;
    assert_eq!((workers, interrupted, resumed), (1, 0, 2), "re-sent, not reported; then the queue");

    let h = settle(&app, 2).await;
    let msgs = h["messages"].as_array().unwrap();
    assert!(msgs.iter().all(|m| m["error"].is_null()), "no lost-reply error row: {msgs:?}");
    let answer = msgs
        .iter()
        .find(|m| m["role"] == "assistant" && m["turn_id"] == "TURN-PREP")
        .unwrap_or_else(|| panic!("the re-sent turn answers under its own turn id: {msgs:?}"));
    assert_eq!(answer["text"], "echo: whats the status?");
    let users = msgs.iter().filter(|m| m["role"] == "user" && m["text"] == "whats the status?").count();
    assert_eq!(users, 1, "the user message is recorded once: {msgs:?}");
    assert!(
        msgs.iter().any(|m| m["role"] == "assistant" && m["text"] == "echo: queued behind it"),
        "the queued message still runs, after the re-sent one: {msgs:?}"
    );
    assert_eq!(std::fs::read_to_string(&args_log).unwrap().lines().count(), 2, "one provider run each: the re-send was not queued twice");

    // Lost a second time (its re-send was cut off too): reported, never looped.
    std::fs::write(
        home.join("sessions/chatty.meta.json"),
        json!({"chat_running": true, "chat_inflight_turn": "TURN-TWICE",
               "chat_inflight_item": {"text": "again?", "origin": "owner", "resent_turn": "TURN-TWICE"}})
        .to_string(),
    )
    .unwrap();
    assert_eq!(amux_server::api::chat_worker::recover_all(&state).await, (1, 1, 0));
    let h = settle(&app, 3).await;
    let twice = h["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["turn_id"] == "TURN-TWICE" && m["role"] == "assistant")
        .cloned()
        .expect("the twice-lost turn is reported");
    assert!(twice["error"].as_str().unwrap().contains("restarted"), "{twice}");
    assert_eq!(std::fs::read_to_string(&args_log).unwrap().lines().count(), 2, "and not run a third time");
}
