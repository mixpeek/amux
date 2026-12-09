//! A schedule's event trigger runs on a server that requires its owner token.
//!
//! Prod probe, 2026-12-09: SCHED-3490's trigger matched an event and the run
//! came back http_401. The subscription engine starts the run by calling the
//! server's own /api/schedules/{id}/run, and that call carried no credential.
//! tests/schedule_event_trigger.rs runs with no auth token, so it could not
//! see this. The fix sends the server's own bearer on that internal call;
//! an outside caller with no credential is still refused. Own process,
//! because AMUX_HOME is global.
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::Request;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const TOKEN: &str = "test-owner-token";

async fn call(app: &axum::Router, method: &str, uri: &str, body: Value) -> (u16, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let code = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trigger_runs_its_schedule_on_a_server_that_requires_a_token() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::env::set_var("AMUX_HOME", &home);
    std::env::set_var("AMUX_RS_SCHEDULER", "1");
    let out = tmp.path().join("fired.txt");
    let app = router(AppState {
        store: Arc::new(Store::open(&tmp.path().join("amux.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: Some(TOKEN.into()),
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });

    let (code, created) = call(&app, "POST", "/api/schedules", json!({
        "title": "fires behind the token", "kind": "shell",
        "command": format!("echo \"$AMUX_EVENT_TYPE\" >> '{}'", out.display()),
        "trigger_on": "authprobe.*",
    }))
    .await;
    assert_eq!(code, 201, "{created}");
    let id = created["id"].as_str().unwrap().to_string();

    let (code, emitted) = call(&app, "POST", "/api/subscriptions/emit", json!({"type": "authprobe.ping", "data": {"n": 1}})).await;
    assert_eq!(code, 200, "{emitted}");
    let fired: Vec<&Value> = emitted["subscriptions_fired"].as_array().unwrap().iter()
        .filter(|f| f["target"] == id.as_str()).collect();
    assert_eq!(fired.len(), 1, "the trigger matched: {emitted}");
    assert_eq!(fired[0]["outcome"], "triggered", "the run was admitted, not refused 401: {emitted}");

    let mut got = String::new();
    for _ in 0..100 {
        got = std::fs::read_to_string(&out).unwrap_or_default();
        if !got.trim().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(got.trim(), "authprobe.ping", "the schedule ran and was handed the event");

    // An HTTP caller with no
    // credential, even one naming itself the dispatcher, is still refused.
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/schedules/{id}/run"))
        .header("content-type", "application/json")
        .header("x-amux-session", "signal-dispatcher")
        .body(Body::from(json!({"event": {"type": "authprobe.forged"}}).to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status().as_u16(), 401, "no marker, no credential: refused");
}
