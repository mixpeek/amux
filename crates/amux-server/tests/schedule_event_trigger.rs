//! A schedule that fires on an event (Ethan, 2026-12-08: "Make sure we can
//! subscribe to linkedin activity in amux schedulers").
//!
//! One test function, in its own process, because AMUX_HOME is process-global.
//! A shell schedule with `trigger_on: linkedin.message_received` and a filter
//! on `from_name` appends `$AMUX_EVENT` to a file, so the run proves it was
//! handed the event, not only that it ran.
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::Request;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    let req = b.body(body.map(|v| Body::from(v.to_string())).unwrap_or_else(Body::empty)).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let code = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn lines(p: &Path) -> Vec<Value> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| json!({ "unparsed": l })))
        .collect()
}

async fn wait_lines(p: &Path, n: usize) -> Vec<Value> {
    for _ in 0..200 {
        let got = lines(p);
        if got.len() >= n {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    lines(p)
}

async fn emit(app: &axum::Router, from_name: &str, key: &str) -> Value {
    let (code, v) = call(
        app,
        "POST",
        "/api/subscriptions/emit",
        Some(json!({
            "type": "linkedin.message_received",
            "source": "linkedin",
            "data": {"account": "ethan", "from_name": from_name, "snippet": "hello", "key": key},
        })),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    v
}

fn fired_schedule(emitted: &Value, id: &str) -> Vec<Value> {
    emitted["subscriptions_fired"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|f| f["action"] == "schedule" && f["target"] == id)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schedule_runs_on_a_matching_linkedin_event_and_is_handed_it() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::env::set_var("AMUX_HOME", &home);
    std::env::set_var("AMUX_RS_SCHEDULER", "1");
    let out = tmp.path().join("events.jsonl");

    let store = Arc::new(Store::open(&tmp.path().join("amux.db")).unwrap());
    let state = AppState {
        store: store.clone(),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let app = router(state.clone());

    // A bad filter is refused, naming the problem.
    let (code, bad) = call(
        &app,
        "POST",
        "/api/schedules",
        Some(json!({
            "title": "bad", "kind": "shell", "command": "true",
            "trigger_on": "linkedin.message_received",
            "trigger_filter": {"field": "from_name", "op": "equals", "value": "x"},
        })),
    )
    .await;
    assert_eq!(code, 400, "{bad}");
    assert_eq!(bad["code"], "schedule_trigger_invalid");
    assert!(bad["error"].as_str().unwrap().contains("equals"), "{bad}");
    let (code, bad) = call(
        &app,
        "POST",
        "/api/schedules",
        Some(json!({"title": "bad", "kind": "shell", "command": "true", "trigger_on": "LinkedIn messages"})),
    )
    .await;
    assert_eq!(code, 400, "{bad}");

    // The schedule: event-only, shell, filtered on who wrote.
    let (code, created) = call(
        &app,
        "POST",
        "/api/schedules",
        Some(json!({
            "title": "LinkedIn from Raj",
            "kind": "shell",
            "command": format!("printf '%s\\n' \"$AMUX_EVENT\" >> '{}'; echo \"$AMUX_EVENT_TYPE\" > '{}.type'", out.display(), out.display()),
            "trigger_on": "linkedin.message_received",
            "trigger_filter": {"field": "from_name", "op": "eq", "value": "Raj Das"},
            "trigger_cooldown": 600,
        })),
    )
    .await;
    assert_eq!(code, 201, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["sched_type"], "event", "{created}");
    assert_eq!(created["next_run"], "", "an event-only schedule has no clock: {created}");
    let sub_id = created["trigger"]["subscription_id"].as_i64().expect("armed a subscription");
    assert_eq!(created["trigger"]["on"], "linkedin.message_received");
    let (_, sub) = call(&app, "GET", &format!("/api/subscriptions/{sub_id}"), None).await;
    assert_eq!(sub["action"], "schedule");
    assert_eq!(sub["action_target"], id.as_str());
    assert_eq!(sub["created_by"], format!("schedule:{id}"), "visibly the schedule's: {sub}");
    assert_eq!(sub["dedupe_window_s"], 600);

    // The clock never fires an event-only schedule.
    let mut seen = std::collections::HashMap::new();
    let report = amux_server::runtime_jobs::scheduler::scheduler_tick(
        &store,
        true,
        amux_server::runtime_jobs::scheduler::MissedRunPolicy::CatchUp,
        &mut seen,
        &amux_server::runtime_jobs::scheduler::LiveDeliverer::new(state.clone()),
    )
    .await
    .unwrap();
    assert_eq!((report.due, report.fired, report.dispatched), (0, 0, 0), "{report:?}");

    // A matching event runs it once, with the event.
    let first = emit(&app, "Raj Das", "k1").await;
    assert_eq!(fired_schedule(&first, &id).len(), 1, "{first}");
    assert_eq!(fired_schedule(&first, &id)[0]["outcome"], "triggered", "{first}");
    let got = wait_lines(&out, 1).await;
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0]["from_name"], "Raj Das", "AMUX_EVENT carries the event: {got:?}");
    assert_eq!(got[0]["type"], "linkedin.message_received");
    // The command writes the event line, then the .type file: wait for it.
    let type_file = format!("{}.type", out.display());
    for _ in 0..100 {
        if std::fs::metadata(&type_file).is_ok_and(|m| m.len() > 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let t = std::fs::read_to_string(&type_file).unwrap();
    assert_eq!(t.trim(), "linkedin.message_received");

    // A non-matching one does not.
    let other = emit(&app, "Ben Walsh", "k2").await;
    assert!(fired_schedule(&other, &id).is_empty(), "{other}");

    // The same message again is inside the cooldown.
    let again = emit(&app, "Raj Das", "k1").await;
    assert!(fired_schedule(&again, &id).is_empty(), "the cooldown dedupes a repeat: {again}");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(lines(&out).len(), 1, "ran exactly once");

    // The run row names the event as its source.
    let (_, runs) = call(&app, "GET", &format!("/api/schedules/runs?schedule_id={id}"), None).await;
    let runs = runs.as_array().cloned().unwrap_or_default();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["source"], "event:linkedin.message_received", "{runs:?}");

    // GET shows the trigger and its fire count.
    let (_, one) = call(&app, "GET", &format!("/api/schedules/{id}"), None).await;
    assert_eq!(one["trigger"]["fire_count"], 1, "{one}");
    assert_eq!(one["trigger"]["filter"]["value"], "Raj Das");

    // Disabling the schedule disables its subscription.
    let (code, patched) = call(&app, "PATCH", &format!("/api/schedules/{id}"), Some(json!({"enabled": 0}))).await;
    assert_eq!(code, 200, "{patched}");
    assert_eq!(patched["trigger"]["enabled"], false, "{patched}");
    let off = emit(&app, "Raj Das", "k3").await;
    assert!(fired_schedule(&off, &id).is_empty(), "{off}");
    // And re-enabling turns it back on, still event-only.
    let (_, back) = call(&app, "PATCH", &format!("/api/schedules/{id}"), Some(json!({"enabled": 1}))).await;
    assert_eq!(back["trigger"]["enabled"], true, "{back}");
    assert_eq!(back["next_run"], "", "{back}");

    // A manual Run now carries no event: a body from anyone else is not read.
    let (code, manual) = call(&app, "POST", &format!("/api/schedules/{id}/run"), Some(json!({"event": {"type": "forged"}}))).await;
    assert_eq!(code, 202, "{manual}");
    assert!(manual["source"].as_str().unwrap().starts_with("manual:"), "{manual}");

    // Nor is an HTTP caller that names itself the dispatcher: the header
    // decides nothing, only the in-process request extension does. (Wait out
    // the run above so this one starts instead of attaching to it.)
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/schedules/{id}/run"))
        .header("content-type", "application/json")
        .header("x-amux-session", "signal-dispatcher")
        .body(Body::from(json!({"event": {"type": "linkedin.message_received", "from_name": "Forged"}}).to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status().as_u16(), 202);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let spoof: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(spoof["source"], "manual:signal-dispatcher", "{spoof}");
    assert_eq!(spoof["deduped"], false, "the spoofed run really ran: {spoof}");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let after = lines(&out);
    assert_eq!(after.len(), 1, "a spoofed header must not pass an event through: {after:?}");
    assert!(after.iter().all(|e| e["from_name"] != "Forged"), "{after:?}");

    // Deleting the schedule removes the subscription.
    let (code, _) = call(&app, "DELETE", &format!("/api/schedules/{id}"), None).await;
    assert_eq!(code, 200);
    let (code, _) = call(&app, "GET", &format!("/api/subscriptions/{sub_id}"), None).await;
    assert_eq!(code, 404, "the managed subscription went with the schedule");
    let gone = emit(&app, "Raj Das", "k4").await;
    assert!(fired_schedule(&gone, &id).is_empty(), "{gone}");

    // A worker's schedule fires on an event that worker emits (prod probe,
    // 2026-12-09: its subscription was stored as owner "worker:<name>" and
    // every one of the worker's own events was held as not its own).
    let as_lane = |method: &str, uri: String, body: Value| {
        Request::builder().method(method).uri(uri).header("content-type", "application/json")
            .header("x-amux-session", "lane-w").body(Body::from(body.to_string())).unwrap()
    };
    let resp = app.clone().oneshot(as_lane("POST", "/api/schedules".into(), json!({
        "title": "lane-w on its own probe", "kind": "shell",
        "command": format!("echo \"$AMUX_EVENT_TYPE\" >> '{}.lane'", out.display()),
        "trigger_on": "laneprobe.*",
    }))).await.unwrap();
    assert_eq!(resp.status().as_u16(), 201);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let lane_sched: Value = serde_json::from_slice(&bytes).unwrap();
    let lane_id = lane_sched["id"].as_str().unwrap().to_string();
    let lane_sub = lane_sched["trigger"]["subscription_id"].as_i64().unwrap();
    let (_, sub) = call(&app, "GET", &format!("/api/subscriptions/{lane_sub}"), None).await;
    assert_eq!(sub["owner"], "lane-w", "stored bare, the form the emitter check compares: {sub}");
    let resp = app.clone().oneshot(as_lane("POST", "/api/subscriptions/emit".into(),
        json!({"type": "laneprobe.ping", "data": {"n": 1}}))).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let emitted: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(fired_schedule(&emitted, &lane_id).len(), 1, "the lane's own event fires the lane's schedule: {emitted}");
}
