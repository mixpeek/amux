//! A chat's provider boots while its message is typed, and what a chat says
//! after its turn is kept.
//!
//! 1. PREWARM (api/chat_worker/warm.rs): the composer asks for the next turn's
//!    provider; the message goes to that process, which runs once, in the same
//!    conversation, and changed settings mean a cold start instead.
//! 2. LATER ANSWERS (api/chat_worker/background.rs), owner 2026-12-25: a chat
//!    ended on "Waiting on that query" and its answer, written five minutes
//!    later, was never shown. A second `result` from the same process is a reply
//!    of its own, also when the server restarted in between.
//!
//! AMUX_HOME is process-wide, so the cases run in order in one test.
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::Request;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

// Says which way its message came, then answers. "background" in the message:
// it ends its turn, stays up, and answers again.
const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
if "--help" in sys.argv: sys.exit(0)
a = sys.argv[1:]
sid = next(a[i + 1] for i, x in enumerate(a) if x in ("--session-id", "--resume"))
warm = "--input-format" in a
open(os.environ["FAKE_LOG"], "a").write(json.dumps({"warm": warm, "sid": sid, "resume": "--resume" in a}) + "\n")
def out(v): print(json.dumps(v), flush=True)
out({"type": "system", "subtype": "hook_started"})
raw = sys.stdin.read()
if warm and not raw.strip(): sys.exit(0)
text = json.loads(raw)["message"]["content"] if warm else raw
def say(t):
    out({"type": "stream_event", "event": {"type": "message_start"}})
    out({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": t}}})
    out({"type": "result", "subtype": "success", "is_error": False, "session_id": sid})
out({"type": "system", "subtype": "init", "session_id": sid, "model": "fake"})
if "background" in text:
    say("Waiting on that query.")
    time.sleep(8)
    say("The query finished: 42.")
else:
    say(("warm: " if warm else "cold: ") + text)
"#;

async fn call(app: &axum::Router, method: &str, path: &str, body: Value) -> (u16, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    let code = r.status().as_u16();
    let b = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
    (code, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn history(app: &axum::Router, key: &str) -> Value {
    call(app, "GET", &format!("/api/sessions/{key}/chat"), Value::Null).await.1
}

fn replies(h: &Value) -> Vec<Value> {
    h["messages"].as_array().cloned().unwrap_or_default().into_iter().filter(|m| m["role"] == "assistant").collect()
}

async fn wait_replies(app: &axum::Router, key: &str, n: usize) -> Vec<Value> {
    let mut h = Value::Null;
    for _ in 0..800 {
        h = history(app, key).await;
        if replies(&h).len() >= n && h["busy"] == false {
            return replies(&h);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no {n} replies: {h}");
}

async fn warmed(app: &axum::Router, path: &str) -> Value {
    let mut last = Value::Null;
    for _ in 0..400 {
        last = call(app, "POST", path, json!({})).await.1;
        if last["warm"] == "ready" {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never warm: {last}");
}

fn runs(log: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(log).unwrap_or_default().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn state(db: &std::path::Path) -> AppState {
    AppState {
        store: Arc::new(Store::open(db).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_typed_message_runs_on_the_booted_provider_and_a_late_answer_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let fake = tmp.path().join("fake-claude");
    std::fs::write(&fake, FAKE).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
    let log = tmp.path().join("runs.log");
    unsafe {
        std::env::set_var("AMUX_HOME", &home);
        std::env::set_var("AMUX_CHAT_CLAUDE_BIN", &fake);
        std::env::set_var("FAKE_LOG", &log);
    }
    let db = tmp.path().join("t.db");
    let app = router(state(&db));

    // A new chat's first message: its provider boots under a draft nobody sees.
    let d = warmed(&app, "/api/chats/warm").await;
    let draft = d["draft"].as_str().unwrap().to_string();
    let (_, l) = call(&app, "GET", "/api/chats", Value::Null).await;
    assert_eq!(l["chats"], json!([]), "a draft is not a chat");
    let (code, c) = call(&app, "POST", "/api/chats", json!({"draft": draft})).await;
    assert_eq!((code, c["id"].as_str()), (201, Some(draft.as_str())), "the chat takes the draft's id: {c}");
    let key = format!("{draft}@thread");
    let deliver = format!("/api/sessions/{key}/send");
    let warm = format!("/api/sessions/{key}/chat/warm");
    let msg = |t: &str| json!({"text": t, "msg_id": format!("m-{t}")});

    assert_eq!(call(&app, "POST", &deliver, msg("one")).await.0, 200);
    let r = wait_replies(&app, &key, 1).await;
    let said = r[0]["text"].as_str().unwrap();
    assert!(said.starts_with("warm: ") && said.ends_with("one"), "{said}");
    let t = &r[0]["timing"];
    assert_eq!(t["warm"], true, "{t}");
    assert!(t["first_text_ms"].is_u64() && t["answered_ms"].is_u64(), "{t}");
    assert_eq!(runs(&log).len(), 1, "one process: booted, then given the message");

    // The next message resumes the same conversation, warm.
    warmed(&app, &warm).await;
    call(&app, "POST", &deliver, msg("two")).await;
    let r = wait_replies(&app, &key, 2).await;
    assert_eq!(r[1]["text"], "warm: two");
    let ran = runs(&log);
    assert_eq!((ran.len(), &ran[1]["resume"], &ran[1]["sid"]), (2, &json!(true), &ran[0]["sid"]));

    // Settings changed after it booted: it is not used.
    warmed(&app, &warm).await;
    let (code, _) = call(&app, "PATCH", &format!("/api/chats/{draft}"), json!({"model": "another-model"})).await;
    assert_eq!(code, 200);
    call(&app, "POST", &deliver, msg("three")).await;
    let r = wait_replies(&app, &key, 3).await;
    assert_eq!((&r[2]["text"], &r[2]["timing"]["warm"]), (&json!("cold: three"), &json!(false)));

    // A worker cannot make the owner's machine boot providers.
    let req = Request::builder().method("POST").uri(&warm).header("x-amux-session", "some-lane").body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 403);

    // The turn ends on "waiting"; the answer comes later, as its own reply.
    call(&app, "POST", &deliver, msg("background please")).await;
    let r = wait_replies(&app, &key, 4).await;
    assert_eq!(r[3]["text"], "Waiting on that query.");
    let mut h = history(&app, &key).await;
    for _ in 0..40 {
        if h["background"] != json!([]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        h = history(&app, &key).await;
    }
    assert_eq!(h["background"], json!([r[3]["turn_id"]]), "the chat says it is still being worked on");
    let (_, l) = call(&app, "GET", "/api/chats", Value::Null).await;
    assert_eq!(l["chats"][0]["busy"], true);

    // Boot recovery while it is waiting follows it again. Two readers of one
    // output still record each reply once.
    amux_server::api::chat_worker::recover_all(&state(&db)).await;
    let r = wait_replies(&app, &key, 5).await;
    assert_eq!(r[4]["text"], "The query finished: 42.");
    assert_eq!(r[4]["follows"], r[3]["turn_id"]);
    let mut h = Value::Null;
    for _ in 0..200 {
        h = history(&app, &key).await;
        if h["background"] == json!([]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h["background"], json!([]), "nothing is waited on once it ended");
    assert_eq!(replies(&h).len(), 5, "recorded once");
    let left: Vec<_> = std::fs::read_dir(home.join("chat-state/turns")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "no turn files left: {left:?}");
}
