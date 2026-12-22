use amux_core::revision::{EntityType, MutationKind};
use amux_server::{
    api::{self, AppState},
    db::{PendingEvent, Store, WriteOutcome},
};
use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

async fn mutate(State(state): State<AppState>) -> Json<Value> {
    let result = state
        .store
        .write_async(|_| {
            Ok(WriteOutcome {
                applied: true,
                events: vec![
                    PendingEvent {
                        entity_type: EntityType::Task,
                        entity_id: "AR-142".into(),
                        mutation: MutationKind::Updated,
                        payload: None,
                    },
                    PendingEvent {
                        entity_type: EntityType::Worker,
                        entity_id: "amux".into(),
                        mutation: MutationKind::Updated,
                        payload: None,
                    },
                ],
            })
        })
        .await
        .unwrap();
    Json(json!({"applied":true,"rev":result.rev.0}))
}

fn app() -> (Router, Arc<Store>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("test.db")).unwrap());
    let state = AppState {
        store: store.clone(),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let app = Router::new()
        .route("/api/test", post(mutate))
        .route(
            "/api/refused",
            post(|| async {
                (
                    StatusCode::CONFLICT,
                    Json(json!({"error":"Gate refused","fix":"Provide evidence"})),
                )
            }),
        )
        .route(
            "/api/failed",
            post(|| async {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error":"Injected failure"})),
                )
            }),
        )
        .route(
            "/api/noop",
            post(|| async { Json(json!({"applied":false})) }),
        )
        .route(
            "/api/running",
            post(|| async { (StatusCode::ACCEPTED, Json(json!({"ok":true}))) }),
        )
        .route("/api/read", get(|| async { Json(json!({"ok":true})) }))
        .route(
            "/api/sessions/{name}/steer",
            post(|| async { Json(json!({"applied":true})) }),
        )
        .route(
            "/api/sessions/{name}/send",
            post(
                |axum::extract::Path(name): axum::extract::Path<String>| async move {
                    // Only this test's names count: other tests post sends in parallel.
                    if matches!(name.as_str(), "undelivered" | "delivered") {
                        SEND_RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    match name.as_str() {
                        // The keys landed and the composer never took them.
                        "undelivered" => Json(json!({"ok":true,"effect":"none","submitted":false,
                            "fix":"press a key explicitly; if the pane remains unchanged, restart the worker"})),
                        "delivered" => Json(json!({"ok":true,"submitted":true,"submission":"confirmed",
                            "id":"msg-delivered-1","message":"sent"})),
                        _ => Json(json!({"applied":true})),
                    }
                },
            ),
        )
        .merge(api::interactions::routes())
        .merge(api::ledger::routes())
        .with_state(state)
        .layer(axum::middleware::from_fn(api::interactions::replay_prior))
        // As in api/mod.rs: the ledger's actor is resolved inside, the
        // interaction receipt (and its ledger row) is written outside.
        .layer(axum::middleware::from_fn(api::ledger::stamp))
        .layer(axum::middleware::from_fn_with_state(
            store.clone(),
            api::interactions::middleware,
        ))
        // As in api/mod.rs: every request runs inside its trace.
        .layer(axum::middleware::from_fn(api::trace::layer));
    (api::request_log::layer(app, store.clone()), store, dir)
}

static SEND_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

async fn send(app: &Router, method: &str, path: &str, id: Option<&str>) -> (u16, Value) {
    let mut req = Request::builder().uri(path).method(method);
    if let Some(id) = id {
        req = req.header("x-amux-interaction-id", id);
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 1000000)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn journal_effects_are_atomic_and_do_not_link_concurrent_requests() {
    let (app, store, _dir) = app();
    let (a, b) = tokio::join!(
        send(&app, "POST", "/api/test", Some("int_a")),
        send(&app, "POST", "/api/test", Some("int_b"))
    );
    assert_eq!(a.0, 200);
    assert_eq!(b.0, 200);
    for id in ["int_a", "int_b"] {
        let (_, receipt) = send(&app, "GET", &format!("/api/interactions/{id}"), None).await;
        assert_eq!(receipt["phase"], "applied");
        assert_eq!(receipt["applied_writes"], 1);
        let (_, effects) = send(
            &app,
            "GET",
            &format!("/api/interactions/{id}/effects"),
            None,
        )
        .await;
        assert_eq!(effects["n_considered"], 2);
        assert_eq!(effects["effects"][0]["kind"], "task.updated");
        assert!(effects["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["interaction_id"] == id));
    }
    let count: i64 = store
        .read()
        .unwrap()
        .query_row("SELECT count(*) FROM _amux_interaction_effects", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 4);
}

#[tokio::test]
async fn errors_noop_and_accepted_have_truthful_receipts_including_405() {
    let (app, _, _dir) = app();
    for (index, path, status, phase) in [
        (0, "/api/refused", 409, "refused"),
        (1, "/api/failed", 500, "failed"),
        (2, "/api/noop", 200, "noop"),
        (3, "/api/running", 202, "running"),
        (4, "/api/read", 405, "refused"),
    ] {
        let id = format!("int_{index}");
        assert_eq!(send(&app, "POST", path, Some(&id)).await.0, status);
        let (_, receipt) = send(&app, "GET", &format!("/api/interactions/{id}"), None).await;
        assert_eq!(receipt["phase"], phase);
        assert_eq!(receipt["acknowledgement"]["status"], status);
    }
    let (_, why) = send(&app, "GET", "/api/interactions/int_0/why", None).await;
    assert_eq!(why["receipt"]["acknowledgement"]["fix"], "Provide evidence");
    let (_, debug) = send(&app, "GET", "/api/debug/interactions", None).await;
    assert_eq!(debug["measured"], true);
    assert_eq!(debug["n_considered"], 5);
    assert!(debug["groups"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["phase"] == "failed" && g["count"] == 1));
}

#[tokio::test]
async fn a_retry_of_an_applied_command_returns_its_receipt_without_running_again() {
    let (app, store, _dir) = app();
    let first = send(&app, "POST", "/api/test", Some("int_retry")).await;
    assert_eq!(first.0, 200);
    let retry = send(&app, "POST", "/api/test", Some("int_retry")).await;
    assert_eq!(retry.0, 200);
    assert_eq!(retry.1["replayed"], true);
    assert_eq!(retry.1["rev"], first.1["rev"], "the receipt is the first run's");
    let effects: i64 = store
        .read()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM _amux_interaction_effects WHERE interaction_id='int_retry'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(effects, 2, "the handler ran once: one write, two linked events");
    let (_, receipt) = send(&app, "GET", "/api/interactions/int_retry", None).await;
    assert_eq!(receipt["attempts"], 2);
    assert_eq!(receipt["phase"], "applied");
    // A command that failed is retried for real.
    assert_eq!(send(&app, "POST", "/api/failed", Some("int_fail")).await.0, 500);
    let again = send(&app, "POST", "/api/failed", Some("int_fail")).await;
    assert_eq!(again.0, 500);
    assert!(again.1.get("replayed").is_none());
}

#[tokio::test]
async fn correlation_identity_cannot_be_reused_for_a_different_command() {
    let (app, _, _dir) = app();
    assert_eq!(
        send(&app, "POST", "/api/noop", Some("int_shared")).await.0,
        200
    );
    assert_eq!(
        send(&app, "POST", "/api/test", Some("int_shared")).await.0,
        409
    );
    let (_, effects) = send(&app, "GET", "/api/interactions/int_shared/effects", None).await;
    assert_eq!(effects["n_considered"], 0);
    assert_eq!(send(&app, "POST", "/api/test", Some("bad id")).await.0, 400);
}

#[tokio::test]
async fn a_retry_addressed_to_the_renamed_worker_keeps_its_receipt() {
    let (app, store, _dir) = app();
    let path = |name: &str| format!("/api/sessions/{name}/steer");
    assert_eq!(
        send(&app, "POST", &path("rn-old"), Some("int_rn")).await.0,
        200
    );
    // Before the journal links the names, a new address is a different command.
    assert_eq!(
        send(&app, "POST", &path("rn-new"), Some("int_rn")).await.0,
        409
    );
    store
        .write(|conn| {
            conn.execute(
                "INSERT INTO session_events (ts,session,type,data) VALUES (0,'rn-new','session.renamed','{\"old\":\"rn-old\",\"new\":\"rn-new\"}')",
                [],
            )?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        })
        .unwrap();
    assert_eq!(
        send(&app, "POST", &path("rn-new"), Some("int_rn")).await.0,
        200
    );
    let (_, receipt) = send(&app, "GET", "/api/interactions/int_rn", None).await;
    assert!(
        receipt.to_string().contains("/api/sessions/rn-new/steer"),
        "{receipt}"
    );
    // Another worker, or another verb on the new name, is still a different command.
    assert_eq!(
        send(&app, "POST", &path("someone-else"), Some("int_rn"))
            .await
            .0,
        409
    );
    assert_eq!(
        send(&app, "POST", "/api/sessions/rn-new/send", Some("int_rn"))
            .await
            .0,
        409
    );
    // A renamed worker with a different verb is a different command too.
    assert_eq!(
        send(&app, "POST", "/api/sessions/rn-old/send", Some("int_rn2"))
            .await
            .0,
        200
    );
    assert_eq!(
        send(&app, "POST", &path("rn-new"), Some("int_rn2")).await.0,
        409
    );
}

#[tokio::test]
async fn reads_do_not_create_receipts_and_summary_reports_unmeasured_device_state() {
    let (app, _, _dir) = app();
    send(&app, "GET", "/api/read", None).await;
    let (_, summary) = send(&app, "GET", "/api/state/summary", None).await;
    assert_eq!(summary["measured"], true);
    assert_eq!(summary["n_considered"], 0);
    assert!(summary["health"]["outbox_pending"].is_null());
    assert!(summary["health"]["why_unmeasured"].is_string());
}

#[tokio::test]
async fn detached_and_blocking_work_preserve_cause_and_report_progress() {
    use amux_server::db::interactions::{self, CURRENT};
    let (app, store, _dir) = app();
    send(&app, "POST", "/api/noop", Some("int_detached")).await;
    let work_store = store.clone();
    CURRENT
        .scope("int_detached".into(), async move {
            interactions::spawn(async move {
                interactions::progress(&work_store, "waiting")
                    .await
                    .unwrap();
                interactions::spawn_blocking(move || {
                    work_store.write(|_| {
                        Ok(WriteOutcome {
                            applied: true,
                            events: vec![],
                        })
                    })
                })
                .await
                .unwrap()
                .unwrap();
            })
            .await
            .unwrap();
        })
        .await;
    let (_, receipt) = send(&app, "GET", "/api/interactions/int_detached", None).await;
    assert_eq!(receipt["phase"], "waiting");
    assert_eq!(receipt["applied_writes"], 1);
    assert_eq!(receipt["unjournaled_writes"], 1);
}

#[test]
fn bare_success_is_unknown_and_explicit_acknowledgement_is_required() {
    assert_eq!(api::interactions::classify(200, &json!({})), "unknown");
    assert_eq!(api::interactions::classify(204, &Value::Null), "unknown");
    assert_eq!(
        api::interactions::classify(200, &json!({"applied":true})),
        "applied"
    );
    assert_eq!(
        api::interactions::classify(202, &json!({"ok":true})),
        "running"
    );
}

#[test]
fn explicit_receipt_phases_match_the_browser_contract() {
    for phase in [
        "accepted",
        "queued",
        "sending",
        "running",
        "waiting",
        "blocked",
        "applied",
        "noop",
        "refused",
        "failed",
        "reconciled",
        "unknown",
    ] {
        assert_eq!(
            api::interactions::classify(200, &json!({"phase":phase})),
            phase
        );
    }
    assert_eq!(
        api::interactions::classify(409, &json!({"phase":"applied"})),
        "refused"
    );
}

#[tokio::test]
async fn mutation_latency_measurement_reports_both_populations() {
    let (with_receipts, store, _dir) = app();
    let state = AppState {
        store: store.clone(),
        started: std::time::Instant::now(),
        build_hash: "benchmark".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let baseline = api::request_log::layer(
        Router::new()
            .route("/api/test", post(mutate))
            .with_state(state),
        store,
    );
    let mut populations = [vec![], vec![]];
    for i in 0..60 {
        for (index, app) in [&baseline, &with_receipts].into_iter().enumerate() {
            let start = std::time::Instant::now();
            assert_eq!(send(app, "POST", "/api/test", None).await.0, 200);
            if i >= 10 {
                populations[index].push(start.elapsed().as_secs_f64() * 1000.0);
            }
        }
    }
    for (index, values) in populations.iter_mut().enumerate() {
        values.sort_by(f64::total_cmp);
        println!("interaction_latency measured=true n_considered={} mode={} p50_ms={:.3} p95_ms={:.3} scope=in_process_sqlite_and_middleware",values.len(),if index==0 {"baseline_request_log"} else {"receipts_and_request_log"},values[values.len()/2],values[values.len()*95/100]);
    }
}

#[tokio::test]
async fn rolled_back_writes_create_no_effect_links() {
    let (app, store, _dir) = app();
    send(&app, "POST", "/api/noop", Some("int_rollback")).await;
    let result = amux_server::db::interactions::CURRENT
        .scope(
            "int_rollback".into(),
            store.write_async(|conn| {
                conn.execute("INSERT INTO _amux_rev (id,rev) VALUES (1,999)", [])?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            }),
        )
        .await;
    assert!(result.is_err());
    let (_, receipt) = send(&app, "GET", "/api/interactions/int_rollback", None).await;
    assert_eq!(receipt["applied_writes"], 0);
}

#[tokio::test]
async fn unavailable_receipt_storage_refuses_before_executing_a_mutation() {
    let (app, store, _dir) = app();
    let before: i64 = store
        .read()
        .unwrap()
        .query_row("SELECT rev FROM _amux_rev WHERE id=1", [], |r| r.get(0))
        .unwrap();
    store.write_async(|conn| {
        conn.execute_batch("CREATE TRIGGER fail_receipt BEFORE INSERT ON _amux_interactions BEGIN SELECT RAISE(FAIL, 'injected receipt failure'); END;")?;
        Ok(WriteOutcome {applied:false,events:vec![]})
    }).await.unwrap();
    assert_eq!(
        send(&app, "POST", "/api/test", Some("int_not_run")).await.0,
        503
    );
    let after: i64 = store
        .read()
        .unwrap()
        .query_row("SELECT rev FROM _amux_rev WHERE id=1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn invalid_scope_is_not_misreported_as_a_database_outage() {
    let (app, _, _dir) = app();
    let (status, body) = send(&app, "GET", "/api/state/summary?scope=group:nope", None).await;
    assert_eq!(status, 400);
    assert_eq!(body["measured"], false);
    assert_eq!(body["n_considered"], 0);
    assert!(body["why_unmeasured"]
        .as_str()
        .unwrap()
        .contains("validation"));
}

#[tokio::test]
async fn finished_commands_land_in_the_ledger_with_a_proven_actor_and_refusals_are_recorded() {
    let (app, _store, _dir) = app();
    // A name only asserted by a header: refused, and recorded as anonymous.
    let req = Request::builder()
        .uri("/api/refused")
        .method("POST")
        .header("x-amux-interaction-id", "int_l1")
        .header("x-amux-session", "w1")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 409);
    assert_eq!(send(&app, "POST", "/api/test", Some("int_l2")).await.0, 200);
    // A retry under the same interaction id is a second event, linked to the first.
    assert_eq!(send(&app, "POST", "/api/test", Some("int_l2")).await.0, 200);
    // Telemetry is not a decision.
    send(&app, "POST", "/api/sessions/w1/typing", Some("int_l3")).await;
    let (status, page) = send(&app, "GET", "/api/ledger?limit=50", None).await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["measured"], true);
    let events = page["events"].as_array().unwrap();
    let by_id = |id: &str| events.iter().find(|e| e["event_id"] == id).cloned().unwrap_or(Value::Null);
    let refused = by_id("int:int_l1:1");
    assert_eq!(refused["decision"], "refused", "{page}");
    assert_eq!(refused["outcome"], "refused");
    assert_eq!(refused["actor"], "anonymous");
    assert_eq!(refused["claimed"], "worker:w1");
    assert!(refused["authority"].as_str().unwrap().starts_with("unproven:"), "{refused}");
    let applied = by_id("int:int_l2:1");
    assert_eq!(applied["decision"], "allowed", "{page}");
    assert_eq!(applied["outcome"], "applied");
    assert_eq!(applied["action"], "POST /api/test");
    assert!(applied["output_hash"].as_str().is_some_and(|h| h.len() == 64));
    let retry = by_id("int:int_l2:2");
    assert_eq!(retry["parent_event_id"], "int:int_l2:1", "{page}");
    assert!(events.iter().all(|e| !e["action"].as_str().unwrap_or("").ends_with("/typing")), "{page}");
    assert_eq!(page["n_considered"], 3, "{page}");
    let (_, verify) = send(&app, "GET", "/api/ledger/verify", None).await;
    assert_eq!(verify["chain_ok"], true, "{verify}");
    assert_eq!(verify["sealed"], 3, "{verify}");
    assert_eq!(verify["measured"], true);
}

#[tokio::test]
async fn a_command_lands_in_the_ledger_under_its_trace_minted_or_inherited() {
    let (app, _store, _dir) = app();
    // An origin: no traceparent, so the server mints one and names it.
    let req = Request::builder()
        .uri("/api/test")
        .method("POST")
        .header("x-amux-interaction-id", "int_t1")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let tp = res.headers().get("traceparent").and_then(|v| v.to_str().ok()).unwrap().to_string();
    let (trace, span) = api::trace::parse(&tp).expect("a valid traceparent on the response");
    // A hop: the caller names the parent span, and the command descends from it.
    let req = Request::builder()
        .uri("/api/test")
        .method("POST")
        .header("x-amux-interaction-id", "int_t2")
        .header("traceparent", api::trace::format(&trace, &span))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let (trace2, span2) = api::trace::parse(res.headers().get("traceparent").unwrap().to_str().unwrap()).unwrap();
    assert_eq!(trace2, trace);
    assert_ne!(span2, span);
    let (_, page) = send(&app, "GET", &format!("/api/ledger?limit=50&trace_id={trace}"), None).await;
    let events = page["events"].as_array().unwrap();
    let by_id = |id: &str| events.iter().find(|e| e["event_id"] == id).cloned().unwrap_or(Value::Null);
    let origin = by_id("int:int_t1:1");
    assert_eq!(origin["trace_id"], trace.as_str(), "{page}");
    assert_eq!(origin["span_id"], span.as_str());
    assert_eq!(origin["parent_span_id"], Value::Null);
    assert_eq!(origin["trace_source"], "minted");
    let hop = by_id("int:int_t2:1");
    assert_eq!(hop["trace_id"], trace.as_str(), "{page}");
    assert_eq!(hop["span_id"], span2.as_str());
    assert_eq!(hop["parent_span_id"], span.as_str());
    assert_eq!(hop["trace_source"], "inherited");
    // The trace columns joined the hash, and the chain still verifies.
    let (_, verify) = send(&app, "GET", "/api/ledger/verify", None).await;
    assert_eq!(verify["chain_ok"], true, "{verify}");
}

// 2026-12-22: a send that never reached the worker was recorded `applied` and
// replayed to every retry with a body the client cannot read as delivered,
// while the msg_id receipt said "released, send again": 7,393 retries in a day.
#[tokio::test]
async fn an_undelivered_send_is_never_replayed_and_a_delivered_one_replays_what_the_client_checks() {
    use std::sync::atomic::Ordering::SeqCst;
    let (app, _store, _dir) = app();
    let before = SEND_RUNS.load(SeqCst);
    let first = send(&app, "POST", "/api/sessions/undelivered/send", Some("int_undelivered")).await;
    assert_eq!(first.0, 200);
    let (_, receipt) = send(&app, "GET", "/api/interactions/int_undelivered", None).await;
    assert_ne!(receipt["phase"], "applied", "an undelivered send did not apply: {receipt}");
    let retry = send(&app, "POST", "/api/sessions/undelivered/send", Some("int_undelivered")).await;
    assert!(retry.1.get("replayed").is_none(), "the retry ran the send again: {}", retry.1);
    assert_eq!(SEND_RUNS.load(SeqCst) - before, 2, "the handler ran for the retry");

    let first = send(&app, "POST", "/api/sessions/delivered/send", Some("int_delivered")).await;
    assert_eq!(first.0, 200);
    let runs = SEND_RUNS.load(SeqCst);
    let retry = send(&app, "POST", "/api/sessions/delivered/send", Some("int_delivered")).await;
    assert_eq!(retry.1["replayed"], true, "{}", retry.1);
    assert_eq!(SEND_RUNS.load(SeqCst), runs, "a delivered send is not typed twice");
    // What the dashboard's outbox checks before it drops the message.
    assert_eq!(retry.1["ok"], true);
    assert_eq!(retry.1["submitted"], true);
    assert_eq!(retry.1["id"], "msg-delivered-1");
}
