//! A chat worker's Terminal tab (owner, 2026-12-07: "I noticed intent based
//! workers have no terminal tab, fix that."), through the real router, a real
//! tmux server and a fake provider CLI.
//!
//! Pinned here:
//! - opening it is refused while a headless chat turn runs (no two writers);
//! - it starts the CLI on the worker's OWN conversation (`--resume <id>`);
//! - opening it again is idempotent (one pane, one launch);
//! - `/peek?view=terminal` shows the pane through the terminal pipeline;
//! - while it is open a send goes to the pane and no headless turn runs;
//! - after the CLI exits, chat resumes on the conversation the CLI ended on;
//! - stopping the worker closes the terminal.
//!
//! tmux runs on a PRIVATE server (TMUX_TMPDIR in a temp dir), never the
//! fleet's, and is torn down by its explicit socket path. Own process,
//! because AMUX_HOME, HOME and TMUX_TMPDIR are global.
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const W: &str = "chat-term-t";
const NEW_ID: &str = "11111111-2222-4333-8444-555555555555";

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

/// Headless (`-p`): Claude's stream-json, optionally slow. Interactive: a
/// tiny REPL that says what it was started with, writes Claude Code's
/// process file and a transcript for the conversation it "moved to"
/// (FAKE_NEW_ID, as `/clear` would), echoes lines, and exits on `/exit`.
///
/// It draws Claude Code's idle footer (`? for shortcuts`) under every
/// output, as the real TUI does. Without it the pane's last lines are the
/// shell prompt that typed the launch (`sh-3.2$ HISTFILE=...`), the send
/// pipeline reads "the CLI exited, back at a shell" (`at_shell_prompt`), and
/// the routed message is queued for a boot that never comes instead of typed.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
# The server asks once which options this CLI takes; that is not a turn.
[ "$*" = "--help" ] && exit 0
echo "$*" >> "$FAKE_ARGS_LOG"
sid=""
headless=""
for a in "$@"; do [ "$a" = "-p" ] && headless=1; done
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) sid="$2"; shift;; esac
  shift
done
if [ -n "$headless" ]; then
  input=$(cat)
  [ -f "$FAKE_SLOW_FLAG" ] && sleep 4
  printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$sid\",\"model\":\"fake-model\"}"
  printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"echo"}}}'
  printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"$sid\",\"total_cost_usd\":0}"
  exit 0
fi
echo "FAKE-CLAUDE-TERMINAL on $sid"
echo "  ? for shortcuts"
proj=$(pwd -P | sed 's/[^A-Za-z0-9]/-/g')
mkdir -p "$HOME/.claude/sessions" "$HOME/.claude/projects/$proj"
printf '{"pid":%s,"sessionId":"%s"}' "$$" "$FAKE_NEW_ID" > "$HOME/.claude/sessions/$$.json"
echo '{}' > "$HOME/.claude/projects/$proj/$FAKE_NEW_ID.jsonl"
while IFS= read -r line; do
  echo "got: $line"
  [ "$line" = "/exit" ] && exit 0
  echo "  ? for shortcuts"
done
"#;

fn tmux(args: &[&str]) -> std::process::Output {
    std::process::Command::new("tmux").args(args).output().unwrap()
}

fn panes_named(name: &str) -> usize {
    let out = tmux(&["list-sessions", "-F", "#{session_name}"]);
    String::from_utf8_lossy(&out.stdout).lines().filter(|l| *l == name).count()
}

fn headless_turns(log: &std::path::Path) -> usize {
    std::fs::read_to_string(log).unwrap_or_default().lines().filter(|l| l.split_whitespace().any(|t| t == "-p")).count()
}

fn interactive_launches(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.split_whitespace().any(|t| t == "-p"))
        .map(str::to_string)
        .collect()
}

// Waits are generous: on a loaded host the pane's echo took longer than 15 s
// (the land gate runs this beside other lanes' builds). A pass is still fast.
async fn wait_until<F: FnMut() -> bool>(what: &str, mut f: F) {
    for _ in 0..600 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn chat(app: &axum::Router) -> Value {
    call(app, "GET", &format!("/api/sessions/{W}/chat"), None).await.1
}

async fn wait_idle_replies(app: &axum::Router, n: usize) -> Value {
    for _ in 0..200 {
        let h = chat(app).await;
        let replies = h["messages"].as_array().map(|m| m.iter().filter(|x| x["role"] == "assistant").count()).unwrap_or(0);
        if replies >= n && h["busy"] == false {
            return h;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{W} never produced {n} replies");
}

async fn peek_terminal(app: &axum::Router) -> Value {
    call(app, "GET", &format!("/api/sessions/{W}/peek?view=terminal&lines=60"), None).await.1
}

async fn wait_peek_contains(app: &axum::Router, needle: &str) -> Value {
    for _ in 0..400 {
        let p = peek_terminal(app).await;
        let all = format!("{}{}{}", p["output"].as_str().unwrap_or(""), p["history"].as_str().unwrap_or(""), p["live"].as_str().unwrap_or(""));
        if all.contains(needle) {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    panic!("terminal peek never showed {needle:?}: {}", peek_terminal(app).await);
}

struct PrivateTmux(std::path::PathBuf);
impl Drop for PrivateTmux {
    fn drop(&mut self) {
        // By explicit socket path: only the server this test created.
        let _ = std::process::Command::new("tmux").arg("-S").arg(&self.0).arg("kill-server").output();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_worker_gets_a_terminal_tab_on_its_own_conversation() {
    if std::process::Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("SKIP: no tmux on this machine");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("amux-home");
    let user_home = tmp.path().join("user");
    let tmux_dir = tmp.path().join("tmux");
    for d in [home.join("sessions"), user_home.clone(), tmux_dir.clone()] {
        std::fs::create_dir_all(d).unwrap();
    }
    let fake = tmp.path().join("fake-claude");
    std::fs::write(&fake, FAKE_CLAUDE).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
    let args_log = tmp.path().join("args.log");
    let slow = tmp.path().join("slow.flag");
    let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
    let _tmux_guard = PrivateTmux(tmux_dir.join(format!("tmux-{}", uid.trim())).join("default"));
    unsafe {
        std::env::remove_var("TMUX");
        std::env::set_var("TMUX_TMPDIR", &tmux_dir);
        std::env::set_var("HOME", &user_home);
        std::env::set_var("SHELL", "/bin/sh");
        std::env::set_var("AMUX_HOME", &home);
        // Not a memory test: a busy host must not refuse its starts.
        std::env::set_var("AMUX_START_MEM_GATE", "0");
        std::env::set_var("AMUX_CHAT_CLAUDE_BIN", &fake);
        std::env::set_var("AMUX_ALLOW_TMUX_SPAWN_FROM_TEST_HOME", "1");
        std::env::set_var("FAKE_ARGS_LOG", &args_log);
        std::env::set_var("FAKE_SLOW_FLAG", &slow);
        std::env::set_var("FAKE_NEW_ID", NEW_ID);
    }
    let store = Arc::new(Store::open(&tmp.path().join("t.db")).unwrap());
    let app = router(AppState {
        store,
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });

    let (st, created) = call(&app, "POST", "/api/sessions",
        Some(json!({"name": W, "worker_type": "chat", "start": false}))).await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    let (st, r) = call(&app, "POST", &format!("/api/sessions/{W}/start"), None).await;
    assert!(st.is_success(), "{r}");

    // --- no two writers: a running headless turn keeps the terminal shut --
    std::fs::write(&slow, "1").unwrap();
    let (st, r) = call(&app, "POST", &format!("/api/sessions/{W}/send"), Some(json!({"text": "first", "record_history": true}))).await;
    assert!(st.is_success(), "{r}");
    wait_until("the headless turn to start", || headless_turns(&args_log) == 1).await;
    let (st, refused) = call(&app, "POST", &format!("/api/sessions/{W}/chat/terminal"), None).await;
    assert_eq!(st, StatusCode::CONFLICT, "a terminal must not open beside a running turn: {refused}");
    assert_eq!(refused["reason"], "chat_turn_running", "{refused}");
    assert_eq!(panes_named(&format!("amux-{W}")), 0, "no pane was created");
    let _ = std::fs::remove_file(&slow);
    let h = wait_idle_replies(&app, 1).await;
    let conv = h["conversation_id"].as_str().unwrap().to_string();
    assert!(!conv.is_empty(), "{h}");
    assert_ne!(conv, NEW_ID);

    // --- open: the worker's own conversation, in a tmux pane --------------
    let (st, opened) = call(&app, "POST", &format!("/api/sessions/{W}/chat/terminal"), None).await;
    assert_eq!(st, StatusCode::OK, "{opened}");
    assert_eq!(opened["started"], true, "{opened}");
    assert_eq!(opened["mode"], "resume", "{opened}");
    assert_eq!(opened["conversation_id"], conv.as_str(), "{opened}");
    wait_until("the interactive CLI to launch", || interactive_launches(&args_log).len() == 1).await;
    let launch = interactive_launches(&args_log).remove(0);
    assert!(launch.starts_with(&format!("--resume {conv}")), "the CLI resumes the worker's conversation: {launch}");
    let p = wait_peek_contains(&app, &format!("FAKE-CLAUDE-TERMINAL on {conv}")).await;
    assert_ne!(p["terminal_open"], false, "{p}");
    assert_eq!(chat(&app).await["terminal_open"], true);

    // --- idempotent: a second open finds the same pane --------------------
    let (st, again) = call(&app, "POST", &format!("/api/sessions/{W}/chat/terminal"), None).await;
    assert_eq!(st, StatusCode::OK, "{again}");
    assert_eq!(again["started"], false, "{again}");
    assert!(again.get("raced").is_none(), "found open by the liveness check, not by a failed second spawn: {again}");
    assert_eq!(panes_named(&format!("amux-{W}")), 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(interactive_launches(&args_log).len(), 1, "opening twice launched twice");

    // --- while open, a send goes to the pane, and no headless turn runs ---
    let (st, r) = call(&app, "POST", &format!("/api/sessions/{W}/send"), Some(json!({"text": "ping-from-chat", "record_history": true}))).await;
    assert!(st.is_success(), "{r}");
    wait_peek_contains(&app, "got: ping-from-chat").await;
    assert_eq!(headless_turns(&args_log), 1, "a headless turn ran beside the open terminal");
    let replies = chat(&app).await["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").count();
    assert_eq!(replies, 1);

    // The CLI moved to another conversation (as `/clear` does): the watcher
    // reads it from Claude Code's process file while the pane is open.
    let meta_path = home.join(format!("sessions/{W}.meta.json"));
    let live = format!("\"chat_terminal_conversation_id\":\"{NEW_ID}\"");
    wait_until("the watcher to see the CLI's live conversation", || {
        std::fs::read_to_string(&meta_path).unwrap_or_default().contains(&live)
    })
    .await;

    // --- the CLI exits: chat resumes on the conversation it ended on -------
    let (st, r) = call(&app, "POST", &format!("/api/sessions/{W}/send"), Some(json!({"text": "/exit", "record_history": true}))).await;
    assert!(st.is_success(), "{r}");
    wait_until("the pane to close", || panes_named(&format!("amux-{W}")) == 0).await;
    for _ in 0..100 {
        if chat(&app).await["terminal_open"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let h = chat(&app).await;
    assert_eq!(h["terminal_open"], false, "{h}");
    assert_eq!(h["conversation_id"], NEW_ID, "chat adopts the conversation the terminal ended on: {h}");
    let p = peek_terminal(&app).await;
    assert_eq!(p["terminal_open"], false, "{p}");
    let (st, r) = call(&app, "POST", &format!("/api/sessions/{W}/send"), Some(json!({"text": "back in chat", "record_history": true}))).await;
    assert!(st.is_success(), "{r}");
    wait_idle_replies(&app, 2).await;
    let log = std::fs::read_to_string(&args_log).unwrap();
    let last = log.lines().last().unwrap();
    assert!(last.contains("-p") && last.contains(&format!("--resume {NEW_ID}")), "the next chat turn resumes the adopted id: {last}");

    // --- stopping the worker closes the terminal --------------------------
    let (st, _) = call(&app, "POST", &format!("/api/sessions/{W}/chat/terminal"), None).await;
    assert_eq!(st, StatusCode::OK);
    wait_until("the reopened pane", || panes_named(&format!("amux-{W}")) == 1).await;
    let (st, r) = call(&app, "POST", &format!("/api/sessions/{W}/stop"), None).await;
    assert!(st.is_success(), "{r}");
    wait_until("stop to close the pane", || panes_named(&format!("amux-{W}")) == 0).await;
    // As after /exit: the watcher sees the closed pane at its next look.
    for _ in 0..100 {
        if chat(&app).await["terminal_open"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(chat(&app).await["terminal_open"], false);
}
