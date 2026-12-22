//! Chat sessions (the Chat tab) are conversations, not workers
//! (owner, 2026-12-20, MSG-159186; docs/design/chat-sessions.md).
//!
//! One chat runs a real turn through the chat engine with a fake provider,
//! then the test checks what the owner sees (the reply, the title, the list,
//! search, rename, push to a worker) and the invariant the feature rests on:
//! a chat never shows up as a worker, never writes into the workers' folder,
//! never gets a launch record, and a lane cannot read or send to it.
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

async fn call_as(app: &axum::Router, method: &str, path: &str, body: Option<Value>, lane: Option<&str>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(l) = lane {
        b = b.header("x-amux-session", l);
    }
    let req = match body {
        Some(v) => b.header("Content-Type", "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn call(app: &axum::Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    call_as(app, method, path, body, None).await
}

const FAKE_CLAUDE: &str = r#"#!/bin/sh
sid=""
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) sid="$2"; shift;; esac
  shift
done
input=$(cat)
printf '%s\n' "$input" > "$FAKE_PROMPT"
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$sid\",\"model\":\"fake-model\"}"
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"echo: the board has PINEAPPLE-7 open"}}}'
printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"$sid\",\"total_cost_usd\":0}"
"#;

const PATIENCE: Duration = Duration::from_secs(90);

#[tokio::test]
async fn a_chat_is_a_conversation_the_owner_owns_and_never_a_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("amux-home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let fake = tmp.path().join("fake-claude");
    std::fs::write(&fake, FAKE_CLAUDE).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
    let prompt = tmp.path().join("prompt.txt");
    unsafe {
        std::env::set_var("AMUX_HOME", &home);
        std::env::set_var("AMUX_CHAT_CLAUDE_BIN", &fake);
        std::env::set_var("FAKE_PROMPT", &prompt);
    }
    let app = router(AppState {
        store: Arc::new(Store::open(&tmp.path().join("t.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });

    // Create, as the owner. This server has no owner credential (auth_token
    // None), so an unproven owner is allowed; chat_threads' unit test covers a
    // server that has one.
    let (st, chat) = call(&app, "POST", "/api/chats", Some(json!({}))).await;
    assert_eq!(st, StatusCode::CREATED, "{chat}");
    let id = chat["id"].as_str().unwrap().to_string();
    let key = format!("{id}@thread");
    assert_eq!(chat["key"], key.as_str());
    assert!(!chat["model"].as_str().unwrap_or("").is_empty(), "a new chat answers on the owner's default model: {chat}");

    // A lane can neither list, read nor send to the owner's chat.
    let (st, _) = call_as(&app, "GET", "/api/chats", None, Some("some-lane")).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = call_as(&app, "GET", &format!("/api/sessions/{key}/chat"), None, Some("some-lane")).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "a lane cannot read a chat that is not shared");
    let (st, _) = call_as(&app, "POST", &format!("/api/sessions/{key}/send"), Some(json!({"text": "hi"})), Some("some-lane")).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "a lane cannot send into the owner's chat");

    // The owner's send runs one turn through the chat engine.
    let (st, r) = call(&app, "POST", &format!("/api/sessions/{key}/send"),
        Some(json!({"text": "what is open on the board for @code-lane?", "msg_id": "m-1"}))).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let mut h = Value::Null;
    let until = std::time::Instant::now() + PATIENCE;
    while std::time::Instant::now() < until {
        h = call(&app, "GET", &format!("/api/sessions/{key}/chat"), None).await.1;
        let done = h["messages"].as_array().is_some_and(|m| m.iter().any(|x| x["role"] == "assistant"));
        if done && h["busy"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let msgs = h["messages"].as_array().unwrap_or_else(|| panic!("history: {h}"));
    let reply = msgs.iter().find(|m| m["role"] == "assistant").unwrap_or_else(|| panic!("no reply: {h}"));
    assert_eq!(reply["text"], "echo: the board has PINEAPPLE-7 open", "{h}");
    assert!(reply["error"].is_null(), "{h}");
    assert_eq!(h["worker_type"], "chat");
    let sent = std::fs::read_to_string(&prompt).unwrap();
    assert!(sent.contains("not a worker") && sent.contains("what is open on the board"), "a fresh chat is told what it is: {sent}");

    // A retry of the same msg_id runs nothing twice.
    let (_, r) = call(&app, "POST", &format!("/api/sessions/{key}/send"), Some(json!({"text": "x", "msg_id": "m-1"}))).await;
    assert_eq!(r["deduped"], true, "{r}");

    // THE INVARIANT: a chat is never a worker.
    let (st, list) = call(&app, "GET", "/api/sessions", None).await;
    assert_eq!(st, StatusCode::OK, "{list}");
    let names: Vec<String> = list.as_array().map(|a| a.iter().filter_map(|s| s["name"].as_str().map(str::to_string)).collect())
        .unwrap_or_else(|| panic!("the sessions list is an array: {list}"));
    assert!(names.iter().all(|n| !n.contains(&id) && !n.ends_with("@thread")), "a chat appeared in the workers list: {names:?}");
    for e in std::fs::read_dir(home.join("sessions")).unwrap().flatten() {
        let f = e.file_name().to_string_lossy().into_owned();
        assert!(!f.contains(&id), "a chat wrote into the workers' folder: {f}");
    }
    assert!(home.join("chat/threads").join(format!("{id}.json")).is_file(), "the chat's record is in its own folder");
    let conn = rusqlite::Connection::open(tmp.path().join("t.db")).unwrap();
    let launches: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_events WHERE session=?1 AND type<>'chat.message'", [&key], |r| r.get(0))
        .unwrap();
    assert_eq!(launches, 0, "a chat has no launch, start or status events of a worker");

    // The first message named the chat; the list shows it with its preview.
    let (_, l) = call(&app, "GET", "/api/chats", None).await;
    let row = l["chats"].as_array().unwrap().iter().find(|c| c["id"] == id.as_str()).cloned().unwrap_or_else(|| panic!("{l}"));
    assert_eq!(row["title"], "what is open on the board for @code-lane?");
    assert!(row["preview"].as_str().unwrap_or("").contains("PINEAPPLE-7"), "{row}");
    assert_eq!(l["measured"], true);

    // Search: by message words, and nothing for words it never held.
    let (_, s) = call(&app, "GET", "/api/chats?q=pineapple", None).await;
    assert_eq!(s["chats"].as_array().unwrap().len(), 1, "{s}");
    let (_, s) = call(&app, "GET", "/api/chats?q=zebra", None).await;
    assert_eq!(s["chats"].as_array().unwrap().len(), 0, "{s}");

    // Rename and pin.
    let (st, c) = call(&app, "PATCH", &format!("/api/chats/{id}"), Some(json!({"title": "Board check", "pinned": true}))).await;
    assert_eq!(st, StatusCode::OK, "{c}");
    assert_eq!((c["title"].as_str(), c["pinned"].as_bool()), (Some("Board check"), Some(true)));
    let (st, _) = call_as(&app, "PATCH", &format!("/api/chats/{id}"), Some(json!({"title": "x"})), Some("some-lane")).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Shared: a lane that proves its name may READ it, still not send. A bare
    // worker header proves nothing (security review unit 59).
    call(&app, "PATCH", &format!("/api/chats/{id}"), Some(json!({"shared": true}))).await;
    let (st, _) = call_as(&app, "GET", &format!("/api/sessions/{key}/chat"), None, Some("some-lane")).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "a worker header without its token reads nothing");
    let token = amux_server::api::worker_identity::mint(&home, "some-lane").expect("token minted");
    let req = Request::builder().method("GET").uri(format!("/api/sessions/{key}/chat"))
        .header("x-amux-session", "some-lane").header(amux_server::api::worker_identity::TOKEN_HEADER, &token)
        .body(Body::empty()).unwrap();
    let st = app.clone().oneshot(req).await.unwrap().status();
    assert_eq!(st, StatusCode::OK, "a shared chat is readable by a proven lane");
    let (st, _) = call_as(&app, "POST", &format!("/api/sessions/{key}/chat/interrupt"), None, Some("some-lane")).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "sharing is read only");

    // Push: to a new worker seeded with the chat.
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let (st, p) = call(&app, "POST", &format!("/api/chats/{id}/push"),
        Some(json!({"new_worker": {"name": "board-follow-up", "dir": repo, "start": false}, "note": "take it from here"}))).await;
    assert_eq!(st, StatusCode::OK, "{p}");
    assert_eq!(p["push"]["worker"], "board-follow-up");
    assert_eq!(p["chat"]["pushes"].as_array().map(Vec::len), Some(1), "the chat records where it went: {p}");
    let transcript = p["push"]["transcript"].as_str().unwrap();
    let t = std::fs::read_to_string(transcript).unwrap();
    assert!(t.contains("PINEAPPLE-7") && t.contains("what is open on the board"), "the transcript holds the chat: {t}");
    assert!(home.join("sessions/board-follow-up.env").is_file(), "the new worker exists");

    // Push to an existing worker goes through the normal send path; a push
    // that was not delivered is not recorded as one.
    let (st, r) = call(&app, "POST", "/api/sessions", Some(json!({"name": "code-lane", "dir": repo, "start": false}))).await;
    assert_eq!(st, StatusCode::CREATED, "{r}");
    let (st, p) = call(&app, "POST", &format!("/api/chats/{id}/push"), Some(json!({"worker": "code-lane"}))).await;
    let (_, c) = call(&app, "GET", &format!("/api/chats/{id}"), None).await;
    let n = c["pushes"].as_array().map(Vec::len).unwrap_or(0);
    if st.is_success() {
        assert_eq!(n, 2, "a delivered push is recorded: {p}");
    } else {
        assert_eq!(n, 1, "an undelivered push is not recorded: {p}");
        assert!(p["error"].is_string(), "an undelivered push says why: {p}");
    }
    let (st, _) = call(&app, "POST", &format!("/api/chats/{id}/push"), Some(json!({"worker": "no-such-worker"}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Archive hides it from the list; delete removes it and its messages.
    call(&app, "PATCH", &format!("/api/chats/{id}"), Some(json!({"archived": true}))).await;
    let (_, l) = call(&app, "GET", "/api/chats", None).await;
    assert!(l["chats"].as_array().unwrap().is_empty(), "{l}");
    let (_, l) = call(&app, "GET", "/api/chats?archived=1", None).await;
    assert_eq!(l["chats"].as_array().unwrap().len(), 1, "{l}");
    let (st, d) = call(&app, "DELETE", &format!("/api/chats/{id}"), None).await;
    assert_eq!(st, StatusCode::OK, "{d}");
    assert!(d["removed_messages"].as_u64().unwrap_or(0) >= 2, "{d}");
    let (st, _) = call(&app, "GET", &format!("/api/sessions/{key}/chat"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}
