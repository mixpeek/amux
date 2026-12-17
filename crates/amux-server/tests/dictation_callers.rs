//! Everything that dictates is in Dictation history, and the row says which
//! caller it was (owner, 2026-12-17, MSG-155286), through the real router.

use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call(app: &axum::Router, method: &str, uri: &str, agent: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri).header("content-type", "application/json").header("user-agent", agent)
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string()))).unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000))));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn every_caller_leaves_a_row_that_names_it() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("AMUX_HOME", dir.path());
    let app = router(AppState {
        store: std::sync::Arc::new(Store::open(&dir.path().join("amux-test.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let safari = "Mozilla/5.0 (Macintosh) Safari";
    let iphone = "Mozilla/5.0 (iPhone) AmuxApp/1.1";
    for (uri, agent, source, want) in [
        ("/api/dictate?clip=a1", "amux", Some("mac_global"), "mac_global"),
        ("/api/dictate?clip=a2", safari, Some("mac_app"), "mac_app"),
        ("/api/dictate?clip=a3&source=voice_note", safari, None, "voice_note"),
        ("/api/dictate?clip=a4&source=ios_keyboard", "AmuxApp", None, "ios_keyboard"),
        ("/api/dictate?clip=a5", safari, None, "web"),
        ("/api/dictate?clip=a6", iphone, None, "ios_app"),
    ] {
        let mut body = json!({"text": format!("said by {want}"), "engine": "test"});
        if let Some(s) = source { body["source"] = json!(s); }
        let (s, v) = call(&app, "POST", uri, agent, Some(body)).await;
        assert_eq!(s, StatusCode::OK, "{want}: {v}");
        let (_, h) = call(&app, "GET", "/api/dictation/history?limit=1", safari, None).await;
        assert_eq!((h["items"][0]["source"].as_str(), h["items"][0]["text"].as_str()), (Some(want), Some(format!("said by {want}").as_str())), "{h}");
    }

    // Converse hears through its own session; saving the conversation logs it.
    let turns = json!([{"role": "user", "text": "how is the deploy", "t_ms": 100}, {"role": "worker", "text": "Green.", "t_ms": 900},
                       {"role": "user", "text": "typed, not said", "t_ms": 1500, "typed": true}]);
    for rev in 1..3 {
        let (s, v) = call(&app, "POST", "/api/converse/ops/conversations", safari, Some(json!({"id": "cv-test-1", "rev": rev, "turns": turns}))).await;
        assert!(s.is_success(), "{s} {v}");
    }
    let rows = |h: Value| h["items"].as_array().unwrap().iter().filter(|r| r["source"] == "converse").map(|r| (r["session"].clone(), r["text"].clone())).collect::<Vec<_>>();
    let (_, h) = call(&app, "GET", "/api/dictation/history", safari, None).await;
    assert_eq!(rows(h), vec![(json!("ops"), json!("how is the deploy"))], "what was said, once, under its worker; not the reply, not typed text");
    let (s, v) = call(&app, "DELETE", "/api/converse/ops/conversations/cv-test-1", safari, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, h) = call(&app, "GET", "/api/dictation/history", safari, None).await;
    assert!(rows(h).is_empty(), "a deleted conversation takes its words with it");
}
