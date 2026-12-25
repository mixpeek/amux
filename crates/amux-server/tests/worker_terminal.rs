//! A worker's own terminal, typed into from the dashboard (owner, 2026-12-25:
//! "make it easy to type into the input via worker as if ur typing into term"),
//! through the real router, a real socket and a real tmux session.
//!
//! Pinned here:
//! - every key reaches the worker's program as typed, `/`, Esc, arrows and the
//!   attach program's own prefix key (Ctrl+B) included;
//! - the worker's terminal takes the page's size;
//! - closing the page ends only the attach: the worker's program runs on, and
//!   nothing stays attached to hold its width;
//! - a worker with no terminal is refused by name, never matched by prefix.
//!
//! tmux runs on a PRIVATE server (TMUX_TMPDIR in a temp dir), never the fleet's.
use amux_server::api::{router, AppState};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

fn tmux(args: &[&str]) -> String {
    let out = std::process::Command::new("tmux").args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Private;
impl Drop for Private {
    fn drop(&mut self) {
        // TMUX_TMPDIR is this test's own directory, so this is its own server.
        tmux(&["kill-session", "-t", "=amux-wt-one"]);
    }
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..300 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_page_types_into_a_workers_own_terminal() {
    if std::process::Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("SKIP: no tmux on this machine");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    // A socket path has about 100 bytes on macOS, and a temp dir can use most of them.
    let sockets = std::path::PathBuf::from(format!("/tmp/amux-wt-{}", std::process::id()));
    std::fs::create_dir_all(&sockets).unwrap();
    unsafe {
        std::env::remove_var("TMUX");
        std::env::set_var("TMUX_TMPDIR", &sockets);
        std::env::set_var("AMUX_HOME", tmp.path());
        std::env::set_var("SHELL", "/bin/sh");
    }
    let _guard = Private;
    // `cat -v` names every control byte it reads, in raw mode so each arrives at once.
    tmux(&["new-session", "-d", "-s", "amux-wt-one", "-x", "220", "-y", "50", "stty raw -echo; echo UP; exec cat -v"]);
    let screen = || tmux(&["capture-pane", "-p", "-t", "=amux-wt-one:"]);
    until("the worker's program", || screen().contains("UP")).await;

    let app = router(AppState {
        store: std::sync::Arc::new(amux_server::db::Store::open(&tmp.path().join("t.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let create = |worker: &'static str| {
        let req = http.post(format!("http://{addr}/api/terminal/create")).json(&json!({"worker": worker, "cols": 97, "rows": 31}));
        async move {
            let r = req.send().await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap())
        }
    };

    // `wt-on` is a prefix of the live worker's name, which is how tmux resolves a bare target.
    for name in ["wt-on", "wt-none", "", "=wt-one"] {
        let (code, body) = create(name).await;
        assert_eq!((code, body["reason"].as_str()), (409, Some("not_running")), "{name:?}: {body}");
    }

    let (code, body) = create("wt-one").await;
    assert_eq!(code, 200, "{body}");
    let id = body["id"].as_str().unwrap();
    let (mut sock, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/terminal/{id}/ws")).await.unwrap();
    // The screen as it is arrives first.
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !String::from_utf8_lossy(&seen).contains("UP") {
        match tokio::time::timeout_at(deadline, sock.next()).await {
            Ok(Some(Ok(Message::Binary(b)))) => seen.extend_from_slice(&b),
            Ok(Some(Ok(_))) => {}
            other => panic!("no screen from the worker: {other:?}"),
        }
    }
    // One key at a time, as a person types: tmux reads keys closer than 1 ms apart
    // as a paste and skips its prefix handling. The `d` after Ctrl+B is what would
    // detach the page if the prefix were left pending. Ctrl+A is a prefix only in
    // rmux; `prefix_keys_reach_a_workers_cli` covers it.
    for key in ["/", "m", "o", "\x02", "d", "\x1b", "\x1b[A", "\x1b[Z", "!"] {
        sock.send(Message::Binary(key.as_bytes().to_vec())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    let want = "/mo^Bd^[^[[A^[[Z!";
    for _ in 0..200 {
        if screen().contains(want) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(screen().contains(want), "each key arrives once, as typed: {:?}", screen());

    let size = || tmux(&["display-message", "-p", "-t", "=amux-wt-one:", "#{window_width}"]);
    until("the page's width", || size() == "97").await;
    sock.send(Message::Text(r#"{"t":"resize","cols":72,"rows":20}"#.into())).await.unwrap();
    until("the page's new width", || size() == "72").await;
    let attached = || tmux(&["display-message", "-p", "-t", "=amux-wt-one:", "#{session_attached}"]);
    assert_eq!(attached(), "1");

    // The page goes without a word: no DELETE, no close frame.
    drop(sock);
    until("the attach to end with its page", || attached() == "0").await;
    assert!(screen().contains("/mo^Bd"), "the worker's program runs on");
    let _ = std::fs::remove_dir_all(&sockets);
}
