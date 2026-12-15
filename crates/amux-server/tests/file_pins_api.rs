//! /api/file-pins through the real router (owner 2026-12-15: workers pin files
//! to their file viewer via the API, saved on the server, for a worker, a group
//! or everyone).
//!
//! Pinned: a worker pins to its own list, a group it is in and the global list,
//! and is refused a peer's list and a group it is not in; the pins land in the
//! prefs keys the file viewer reads; the first global pin keeps the viewer's
//! defaults; a second pin of the same path is a no-op; a worker removes only
//! what it pinned from a shared list; the merged view lists the nearest scope
//! first, each path once; no identity and no owner bearer is refused.

use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

fn app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("AMUX_HOME", dir.path());
    std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
    std::fs::write(dir.path().join("sessions/w1.env"), "CC_TAGS=gtm\n").unwrap();
    std::fs::write(dir.path().join("sessions/w2.env"), "CC_TAGS=ops\n").unwrap();
    let store = std::sync::Arc::new(Store::open(&dir.path().join("amux-test.db")).unwrap());
    let state = AppState {
        store,
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: Some("owner-tok".into()),
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    (router(state), dir)
}

/// `who`: Some(worker) sends X-Amux-Session from loopback; None sends the owner bearer.
async fn call(app: &axum::Router, method: &str, uri: &str, who: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    b = match who {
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

async fn pref(app: &axum::Router, key: &str) -> Vec<Value> {
    let (_, v) = call(app, "GET", &format!("/api/prefs?key={}", urlencode(key)), None, None).await;
    v["value"].as_str().map(|s| serde_json::from_str(s).unwrap()).unwrap_or_default()
}

fn urlencode(s: &str) -> String {
    s.replace(':', "%3A").replace('@', "%40")
}

#[tokio::test]
async fn workers_pin_to_their_own_view_their_groups_and_everyone() {
    let (app, dir) = app();
    let doc = dir.path().join("plan.md");
    std::fs::write(&doc, "x").unwrap();
    let folder = dir.path().join("reports");
    std::fs::create_dir_all(&folder).unwrap();
    let (doc, folder) = (doc.to_string_lossy().to_string(), folder.to_string_lossy().to_string());

    // Its own list, by default.
    let (s, v) = call(&app, "POST", "/api/file-pins", Some("w1"), Some(json!({"path": doc}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["scope"].as_str(), v["changed"].as_bool()), (Some("worker:w1"), Some(true)));
    let own = pref(&app, "files_bookmarks::w1").await;
    assert_eq!((own[0]["path"].as_str(), own[0]["type"].as_str(), own[0]["label"].as_str(), own[0]["by"].as_str()),
        (Some(doc.as_str()), Some("file"), Some("plan.md"), Some("w1")), "stored where the viewer reads it");
    let (_, v) = call(&app, "POST", "/api/file-pins", Some("w1"), Some(json!({"path": doc}))).await;
    assert_eq!(v["changed"], false, "pinning twice is a no-op: {v}");
    assert_eq!(pref(&app, "files_bookmarks::w1").await.len(), 1);

    // A group it is in, and everyone.
    let (s, v) = call(&app, "POST", "/api/file-pins", Some("w1"), Some(json!({"path": folder, "scope": "group:gtm"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(pref(&app, "files_bookmarks@group:gtm").await[0]["type"], "dir");
    let (s, v) = call(&app, "POST", "/api/file-pins", Some("w1"), Some(json!({"path": doc, "scope": "global", "label": "The plan"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let global = pref(&app, "files_bookmarks").await;
    assert_eq!(global.len(), 4, "the viewer's three defaults are kept: {global:?}");
    assert_eq!(global[3]["label"], "The plan");

    // Not a peer's list, not a group it is not in, not a missing file.
    for (scope, code) in [("worker:w2", "scope_not_yours"), ("group:ops", "scope_not_yours")] {
        let (s, v) = call(&app, "POST", "/api/file-pins", Some("w1"), Some(json!({"path": doc, "scope": scope}))).await;
        assert_eq!((s, v["code"].as_str()), (StatusCode::FORBIDDEN, Some(code)), "{scope}");
    }
    let (s, v) = call(&app, "POST", "/api/file-pins", Some("w1"), Some(json!({"path": "/no/such/file"}))).await;
    assert_eq!((s, v["code"].as_str()), (StatusCode::NOT_FOUND, Some("path_not_found")));
    let (s, _) = call(&app, "POST", "/api/file-pins", Some("w1"), Some(json!({"path": "relative.md"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // The merged view: nearest scope first, each path once.
    let (s, v) = call(&app, "GET", "/api/file-pins", Some("w1"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["measured"], true);
    let scopes: Vec<&str> = v["layers"].as_array().unwrap().iter().map(|l| l["scope"].as_str().unwrap()).collect();
    assert_eq!(scopes, ["worker:w1", "group:gtm", "global"]);
    let pins = v["pins"].as_array().unwrap();
    let doc_rows: Vec<&Value> = pins.iter().filter(|p| p["path"] == doc.as_str()).collect();
    assert_eq!(doc_rows.len(), 1, "a path pinned at two scopes shows once");
    assert_eq!(doc_rows[0]["scope"], "worker:w1", "the nearer scope wins");

    // A shared pin is removed by whoever added it or the owner, not a peer.
    std::fs::write(dir.path().join("sessions/w3.env"), "CC_TAGS=gtm\n").unwrap();
    let (s, v) = call(&app, "DELETE", "/api/file-pins", Some("w3"), Some(json!({"path": folder, "scope": "group:gtm"}))).await;
    assert_eq!((s, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("pinned_by_someone_else")));
    let (s, v) = call(&app, "DELETE", "/api/file-pins", Some("w1"), Some(json!({"path": folder, "scope": "group:gtm"}))).await;
    assert_eq!((s, v["changed"].as_bool()), (StatusCode::OK, Some(true)));
    assert!(pref(&app, "files_bookmarks@group:gtm").await.is_empty());
    let (s, v) = call(&app, "DELETE", "/api/file-pins", None, Some(json!({"path": doc, "scope": "global"}))).await;
    assert_eq!((s, v["changed"].as_bool()), (StatusCode::OK, Some(true)), "the owner removes any pin");

    // The owner pins to any worker; no identity and no bearer is refused.
    let (s, _) = call(&app, "POST", "/api/file-pins", None, Some(json!({"path": doc, "scope": "worker:w2"}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(pref(&app, "files_bookmarks::w2").await[0]["by"], "owner");
    let req = Request::builder().method("POST").uri("/api/file-pins").header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"path": doc, "scope": "global"}).to_string())).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert!(res.status() == StatusCode::FORBIDDEN || res.status() == StatusCode::UNAUTHORIZED, "{}", res.status());
}
