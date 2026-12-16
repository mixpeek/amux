//! /api/usage/accounts/pin through the real router (owner, 2026-12-15:
//! "Provide a way to pin an account so it doesnt auto rotate").
//!
//! Pinned: the owner pins an account and it lands, lowercased, in the one file
//! scripts/claude-rotate.py reads (`<CLAUDE_ROTATE_DIR>/pinned`); GET reads it
//! back; a worker is refused, since a pin decides every worker's login; a bad
//! email is refused; null unpins and removes the file.

use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call(app: &axum::Router, method: &str, worker: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri("/api/usage/accounts/pin");
    b = match worker {
        Some(w) => b.header("x-amux-session", w),
        None => b.header(header::AUTHORIZATION, "Bearer owner-tok"),
    };
    let mut req = match body {
        Some(v) => b.header(header::CONTENT_TYPE, "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    req.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000))));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn the_owner_pins_the_claude_account_and_a_worker_cannot() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("AMUX_HOME", dir.path());
    let rotate = dir.path().join("claude-usage");
    std::env::set_var("CLAUDE_ROTATE_DIR", &rotate);
    let store = std::sync::Arc::new(Store::open(&dir.path().join("amux-test.db")).unwrap());
    let app = router(AppState {
        store,
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: Some("owner-tok".into()),
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });

    let (s, v) = call(&app, "GET", None, None).await;
    assert_eq!((s, v["pinned"].clone()), (StatusCode::OK, Value::Null), "nothing pinned yet: {v}");

    let (s, v) = call(&app, "POST", None, Some(json!({"email": "Owner@Mixpeek.com"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(std::fs::read_to_string(rotate.join("pinned")).unwrap(), "owner@mixpeek.com\n", "the file the rotator reads");
    let (_, v) = call(&app, "GET", None, None).await;
    assert_eq!(v["pinned"], "owner@mixpeek.com");

    let (s, v) = call(&app, "POST", Some("w1"), Some(json!({"email": "other@x.com"}))).await;
    assert_eq!((s, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("owner_only")));
    let (s, _) = call(&app, "POST", None, Some(json!({"email": "not an email"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read_to_string(rotate.join("pinned")).unwrap(), "owner@mixpeek.com\n", "a refused write changes nothing");

    let (s, v) = call(&app, "POST", None, Some(json!({"email": null}))).await;
    assert_eq!((s, v["pinned"].clone()), (StatusCode::OK, Value::Null), "{v}");
    assert!(!rotate.join("pinned").exists(), "unpinned: the file is gone");
}
