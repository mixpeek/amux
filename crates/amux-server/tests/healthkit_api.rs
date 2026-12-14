//! /api/healthkit through the real router (AMUX-8650).
//!
//! Writes are owner-only, as for location history: a worker on loopback
//! without the owner bearer is refused. With it a batch is stored once, a
//! retry is a duplicate, a deletion removes the sample and keeps it removed,
//! and a worker on loopback reads samples, the type inventory and daily totals.

use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

fn app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("AMUX_HOME", dir.path());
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

async fn call(app: &axum::Router, method: &str, uri: &str, bearer: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    call_from(app, method, uri, bearer, body, false).await
}

/// `loopback`: the request arrives from 127.0.0.1, as every worker's does. The
/// router's auth layer lets loopback through, so this is the case where the
/// location module's own owner rule is the only thing standing.
async fn call_from(app: &axum::Router, method: &str, uri: &str, bearer: Option<&str>, body: Option<Value>, loopback: bool) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = match body {
        Some(v) => b.header(header::CONTENT_TYPE, "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let mut req = req;
    if loopback {
        req.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000))));
    }
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn health_data_is_owner_written_idempotent_and_readable_by_workers() {
    let (app, _dir) = app();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let t = now - 3600.0;
    let batch = json!({"device": "iphone-test", "samples": [
        {"id": "S1", "kind": "quantity", "type": "HKQuantityTypeIdentifierStepCount", "start": t, "end": t + 600.0, "value": 1200.0, "unit": "count", "source": "iPhone"},
        {"id": "S2", "kind": "quantity", "type": "HKQuantityTypeIdentifierStepCount", "start": t + 700.0, "end": t + 900.0, "value": 300.0, "unit": "count", "source": "Watch"},
        {"id": "H1", "kind": "quantity", "type": "HKQuantityTypeIdentifierHeartRate", "start": t, "end": t, "value": 61.0, "unit": "count/min"},
        {"id": "BAD", "kind": "nope", "type": "x", "start": t, "end": t}
    ]});

    let (s, v) = call_from(&app, "POST", "/api/healthkit/samples", None, Some(batch.clone()), true).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a worker on loopback must not write health data: {v}");

    let (s, v) = call(&app, "POST", "/api/healthkit/samples", Some("owner-tok"), Some(batch.clone())).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["accepted"].as_i64(), v["rejected"].as_array().map(|a| a.len())), (Some(3), Some(1)), "{v}");
    let (_, v) = call(&app, "POST", "/api/healthkit/samples", Some("owner-tok"), Some(batch.clone())).await;
    assert_eq!((v["accepted"].as_i64(), v["duplicate"].as_i64()), (Some(0), Some(3)), "a retried upload is a no-op: {v}");

    // A worker reads.
    let (s, v) = call_from(&app, "GET", "/api/healthkit/types", None, None, true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["measured"], true);
    let steps = v["types"].as_array().unwrap().iter().find(|x| x["short"] == "StepCount").cloned().unwrap();
    assert_eq!(steps["n"], 2);
    let (_, v) = call_from(&app, "GET", "/api/healthkit/daily?type=StepCount&days=3", None, None, true).await;
    assert_eq!(v["aggregation"], "sum");
    let total: f64 = v["days"].as_array().unwrap().iter().map(|d| d["value"].as_f64().unwrap()).sum();
    assert_eq!(total, 1500.0, "{v}");
    let (_, v) = call_from(&app, "GET", "/api/healthkit/daily?type=HeartRate&days=3", None, None, true).await;
    assert_eq!(v["aggregation"], "level");
    assert_eq!(v["days"][0]["value"], 61.0);
    let (_, v) = call_from(&app, "GET", "/api/healthkit/samples?type=StepCount", None, None, true).await;
    assert_eq!(v["samples"].as_array().unwrap().len(), 2);

    // Deleted on the phone: gone, and a late re-upload does not bring it back.
    let (_, v) = call(&app, "POST", "/api/healthkit/samples", Some("owner-tok"), Some(json!({"device": "iphone-test", "deleted": ["S1"]}))).await;
    assert_eq!(v["deleted"], 1, "{v}");
    let (_, v) = call(&app, "POST", "/api/healthkit/samples", Some("owner-tok"), Some(batch)).await;
    assert_eq!(v["accepted"], 0, "{v}");
    let (_, v) = call_from(&app, "GET", "/api/healthkit/samples?type=StepCount", None, None, true).await;
    assert_eq!(v["samples"].as_array().unwrap().len(), 1);
}
