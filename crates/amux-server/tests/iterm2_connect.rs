//! "Connect iTerm2 pane" (owner, 2026-12-23: "I just tried it doesnt work").
//! Create dropped the pane id, so the worker was a fresh Claude in tmux, and
//! send refused iTerm2 workers. Drives the real routes against a fake
//! `osascript` that keeps one open pane and records what is typed. Own process,
//! because AMUX_HOME and PATH are global.
#![cfg(unix)]
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::{body::Body, http::Request, Router};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use tower::ServiceExt;

async fn call(app: &Router, method: &str, uri: &str, body: Value) -> (u16, Value) {
    let req = Request::builder().method(method).uri(uri).header("Content-Type", "application/json")
        .body(Body::from(if method == "GET" { String::new() } else { body.to_string() })).unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    let status = r.status().as_u16();
    let bytes = axum::body::to_bytes(r.into_body(), 4_000_000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connected_pane_is_read_and_typed_into_and_never_stopped() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("sessions")).unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let typed = home.path().join("typed");
    // Args: -e SCRIPT -- [id] [text] [enter]
    std::fs::write(bin.join("osascript"), format!(r#"#!/bin/bash
[ -e "{gone}" ] && {{ [ -n "$4" ] && echo "not found"; exit 0; }}
if [ $# -le 3 ]; then printf 'PANE-1\t/usr\n'; exit 0; fi
[ "$4" = PANE-1 ] || {{ echo "not found"; exit 0; }}
if [ $# -eq 4 ]; then printf 'ok\nhello from the pane\n'; exit 0; fi
printf '%s|%s\n' "$5" "$6" >> "{typed}"; echo ok
"#, gone = home.path().join("gone").display(), typed = typed.display())).unwrap();
    std::fs::set_permissions(bin.join("osascript"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
    std::env::set_var("AMUX_HOME", home.path());
    let app = router(AppState {
        store: std::sync::Arc::new(Store::open(&home.path().join("t.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });

    let make = |name: &str, pane: &str| json!({"name": name, "provider": "iterm2", "iterm2_session_id": pane});
    assert_eq!(call(&app, "POST", "/api/sessions", make("no-pane", "")).await.0, 400);
    assert_eq!(call(&app, "POST", "/api/sessions", make("closed", "PANE-9")).await.0, 409);
    assert!(!home.path().join("sessions/closed.env").exists(), "a refused connect leaves no worker behind");

    let (status, body) = call(&app, "POST", "/api/sessions", make("mine", "PANE-1")).await;
    assert_eq!(status, 201, "{body}");
    let env = std::fs::read_to_string(home.path().join("sessions/mine.env")).unwrap();
    assert!(env.contains("CC_ITERM2_SESSION_ID=\"PANE-1\""), "{env}");
    assert!(env.contains("CC_DIR=\"/usr\""), "the worker's folder is the pane's folder: {env}");

    let (_, peek) = call(&app, "GET", "/api/sessions/mine/peek?lines=50", Value::Null).await;
    assert_eq!(peek["output"], "hello from the pane", "{peek}");

    let (status, sent) = call(&app, "POST", "/api/sessions/mine/send", json!({"text": "say \"hi\" $x"})).await;
    assert_eq!(status, 200, "{sent}");
    let log = std::fs::read_to_string(&typed).unwrap();
    assert!(log.contains("say \"hi\" $x|enter"), "typed: {log}");

    let (status, stop) = call(&app, "POST", "/api/sessions/mine/stop", json!({})).await;
    assert_eq!(status, 409, "{stop}");
    assert!(stop.to_string().contains("does not stop it"), "{stop}");
    assert_eq!(std::fs::read_to_string(&typed).unwrap(), log, "a stop types nothing into the owner's pane");

    let (_, idle) = call(&app, "GET", "/api/idle-workers", Value::Null).await;
    assert!(!idle.to_string().contains("\"mine\""), "idle stop never considers the owner's pane: {idle}");

    std::fs::write(home.path().join("gone"), "").unwrap();
    let (status, sent) = call(&app, "POST", "/api/sessions/mine/send", json!({"text": "late"})).await;
    assert!(status >= 400 && sent.to_string().contains("pane is closed"), "{status} {sent}");
}
