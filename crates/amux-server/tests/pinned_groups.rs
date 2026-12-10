//! `/api/pinned` groups through the composed router: several files pinned at
//! once share one `group_id` (they open as tabs in one overlay), a single
//! file stays standalone, and the list reports the group for each row.

use amux_server::api::{router, AppState};
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

fn app() -> axum::Router {
    let dir = tempfile::tempdir().unwrap();
    let store = amux_server::db::Store::open(&dir.path().join("t.db")).unwrap();
    amux_server::test_tempdirs::keep(dir);
    router(AppState {
        store: std::sync::Arc::new(store),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    })
}

/// Real files to pin: a create refuses a path that does not exist.
fn files(names: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let out = names.iter().map(|n| {
        let p = dir.path().join(n);
        std::fs::write(&p, "# note\n").unwrap();
        p.to_string_lossy().into_owned()
    }).collect();
    amux_server::test_tempdirs::keep(dir);
    out
}

async fn call(app: &axum::Router, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    call_as(app, method, path, body, None).await
}

async fn call_as(app: &axum::Router, method: Method, path: &str, body: Option<Value>, worker: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path).header(header::HOST, "127.0.0.1:8824");
    if let Some(w) = worker {
        req = req.header("x-amux-session", w);
    }
    let body = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn several_files_pinned_together_share_a_group_and_one_file_stays_standalone() {
    let app = app();
    let f = files(&["a.md", "b.md", "c.md", "solo.md"]);
    let (st, grouped) = call(&app, Method::POST, "/api/pinned",
        Some(json!({"file_paths": [f[0], f[1], f[2]]}))).await;
    assert_eq!(st, StatusCode::CREATED, "{grouped}");
    let gid = grouped["group_id"].as_str().expect("a multi-file pin gets a group id").to_string();

    let (st, single) = call(&app, Method::POST, "/api/pinned", Some(json!({"file_path": f[3]}))).await;
    assert_eq!(st, StatusCode::CREATED, "{single}");
    assert!(single["group_id"].is_null(), "one file stays standalone: {single}");

    let (st, none) = call(&app, Method::POST, "/api/pinned", Some(json!({}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{none}");

    let (st, list) = call(&app, Method::GET, "/api/pinned", None).await;
    assert_eq!(st, StatusCode::OK);
    let rows = list.as_array().or_else(|| list["notes"].as_array()).or_else(|| list["items"].as_array())
        .unwrap_or_else(|| panic!("list shape: {list}")).clone();
    let in_group: Vec<&str> = rows.iter().filter(|r| r["group_id"] == json!(gid))
        .filter_map(|r| r["title"].as_str()).collect();
    let mut sorted = in_group.clone();
    sorted.sort();
    assert_eq!(sorted, vec!["a.md", "b.md", "c.md"], "every grouped file is listed under the group: {list}");
    let solo = rows.iter().find(|r| r["file_path"] == json!(f[3])).expect("solo row listed");
    assert!(solo["group_id"].is_null(), "{solo}");
}

/// Owner, 2026-12-10: "I should be able to pin files to a worker via api". A
/// worker's pins list under its name, a caller's own header names the worker
/// when the body does not, and a path that is not there is refused by name.
#[tokio::test]
async fn files_pin_to_a_worker_and_list_under_it() {
    let app = app();
    let f = files(&["SLO-GOAL.md", "PLAN.md", "mine.md"]);
    let (st, named) = call(&app, Method::POST, "/api/pinned",
        Some(json!({"file_paths": [f[0], f[1]], "session": "mxp-tubescience"}))).await;
    assert_eq!(st, StatusCode::CREATED, "{named}");
    assert_eq!(named["session"], "mxp-tubescience");

    let (st, own) = call_as(&app, Method::POST, "/api/pinned", Some(json!({"file_path": f[2]})), Some("amux-app")).await;
    assert_eq!(st, StatusCode::CREATED, "{own}");
    assert_eq!(own["session"], "amux-app", "the caller's header names the worker: {own}");

    let (st, list) = call(&app, Method::GET, "/api/pinned?session=mxp-tubescience", None).await;
    assert_eq!(st, StatusCode::OK);
    let rows = list.as_array().unwrap();
    assert_eq!(rows.len(), 2, "only that worker's pins: {list}");
    assert!(rows.iter().all(|r| r["session"] == "mxp-tubescience"), "{list}");

    let (_, all) = call(&app, Method::GET, "/api/pinned", None).await;
    assert_eq!(all.as_array().unwrap().len(), 3, "no filter lists every pin: {all}");

    let (st, missing) = call(&app, Method::POST, "/api/pinned",
        Some(json!({"file_path": "/nonexistent/x.md", "session": "mxp-tubescience"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{missing}");
    assert_eq!(missing["missing"][0], "/nonexistent/x.md");

    let (st, bad) = call(&app, Method::POST, "/api/pinned",
        Some(json!({"file_path": f[0], "session": "../etc"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}");
}
