//! Independent security regression tests for four reported identity gaps
//! (written against the pre-fix code only).
//!
//! A. GET /api/browser/trace trusted a self-asserted X-Amux-Session, so worker
//!    A could read worker B's browser trace by claiming to be B.
//! B. POST /api/browser/sync-site let an unnamed caller (no worker, no owner
//!    proof) and a claimed worker with an Invalid token copy the owner's
//!    Chrome login into an amux profile.
//! C. POST /api/browser/login-check had no profile-allowed check and no
//!    caller gate at all.
//! D. POST /api/calls/{id}/control treated a self-asserted lane header equal
//!    to the call's worker as the call's own worker, with no token check.
//!
//! "Invalid" is `worker_identity::check(..) == Check::Invalid`: the lane has a
//! minted token hash and the presented token is missing or wrong.
//!
//! No test launches a browser or reads Chrome: every request that could reach
//! `check_live` / `sync_url`'s copy uses the URL "notaurl", which returns
//! `bad_url` before anything is loaded. So a 400 bad_url proves the gate let
//! the request through, and a 403 proves it was refused before the page load.
//! The call tests need no bridge: hangup on an `approved` call is a database
//! update, and the worker it notifies has no session file, so nothing is sent.

use crate::api::worker_identity::{self, Check, TOKEN_HEADER};
use crate::api::AppState;
use axum::http::StatusCode;
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const OWNER_BEARER: &str = "bgi-owner-bearer-secret";
const WORKER_A: &str = "bgi-worker-a";
const WORKER_B: &str = "bgi-worker-b";
const OPEN_PROFILE: &str = "bgi-open-profile";
const SECRET_PROFILE: &str = "bgi-secret-profile";
const B_TRACE_URL: &str = "https://bgi-victim-b-private.example/inbox";

fn temp_home() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("sessions")).unwrap();
    d
}

/// AppState with the owner bearer configured, so "no owner proof" is a real
/// absence of the owner credential rather than an open server.
fn state_in(home: &std::path::Path) -> AppState {
    let store = Arc::new(crate::db::Store::open(&home.join("bgi.db")).unwrap());
    AppState {
        store,
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: Some(OWNER_BEARER.into()),
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    }
}

fn browser_app(state: &AppState) -> Router {
    Router::new().nest("/api/browser", super::routes()).with_state(state.clone())
}

fn calls_app(state: &AppState) -> Router {
    crate::api::calls::routes().with_state(state.clone())
}

async fn send(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)], body: Option<Value>) -> (StatusCode, Value) {
    let mut req = axum::http::Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            axum::body::Body::from(b.to_string())
        }
        None => axum::body::Body::empty(),
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// Mint tokens for A and B, and assert the precondition the findings rely on:
/// both lanes are covered and a missing token is Invalid.
fn mint_both(home: &std::path::Path) -> (String, String) {
    let a = worker_identity::mint(home, WORKER_A).expect("worker A token minted");
    let b = worker_identity::mint(home, WORKER_B).expect("worker B token minted");
    assert_eq!(worker_identity::check(home, WORKER_B, None), Check::Invalid, "precondition: B minted, no token is Invalid");
    assert_eq!(worker_identity::check(home, WORKER_B, Some(&a)), Check::Invalid, "precondition: A's token is not B's");
    assert_eq!(worker_identity::check(home, WORKER_A, Some(&a)), Check::Valid, "precondition: A's own token is Valid");
    (a, b)
}

async fn seed_trace(state: &AppState, worker: &str, url: &str) {
    super::record_browser_event(state, Some(worker), worker, "navigate", json!({ "url": url })).await;
}

fn trace_leaks(v: &Value, url: &str) -> bool {
    v.to_string().contains(url)
}

// ---------------------------------------------------------------- A: trace

/// EXPLOIT A1: worker A claims to be B with no token and reads B's trace.
#[tokio::test]
async fn browser_gates_indep_exploit_a_trace_claimed_worker_without_token_is_refused() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    mint_both(home.path());
    let state = state_in(home.path());
    seed_trace(&state, WORKER_B, B_TRACE_URL).await;
    let (st, v) = send(&browser_app(&state), "GET", &format!("/api/browser/trace?session={WORKER_B}"),
        &[("x-amux-session", WORKER_B)], None).await;
    assert!(!trace_leaks(&v, B_TRACE_URL), "B's trace leaked to a tokenless claim of B: {v}");
    assert_eq!(st, StatusCode::FORBIDDEN, "a claimed worker with an Invalid identity must be refused: {v}");
}

/// EXPLOIT A2: worker A claims to be B and presents A's own (valid for A) token.
#[tokio::test]
async fn browser_gates_indep_exploit_a_trace_claimed_worker_with_other_lanes_token_is_refused() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    let (tok_a, _) = mint_both(home.path());
    let state = state_in(home.path());
    seed_trace(&state, WORKER_B, B_TRACE_URL).await;
    let (st, v) = send(&browser_app(&state), "GET", "/api/browser/trace",
        &[("x-amux-session", WORKER_B), (TOKEN_HEADER, &tok_a)], None).await;
    assert!(!trace_leaks(&v, B_TRACE_URL), "B's trace leaked to A presenting A's token as B: {v}");
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
}

/// CONTROL A3: B with its own valid token reads its own trace.
#[tokio::test]
async fn browser_gates_indep_control_a_trace_own_worker_with_valid_token_reads_own() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    let (_, tok_b) = mint_both(home.path());
    let state = state_in(home.path());
    seed_trace(&state, WORKER_B, B_TRACE_URL).await;
    let (st, v) = send(&browser_app(&state), "GET", "/api/browser/trace",
        &[("x-amux-session", WORKER_B), (TOKEN_HEADER, &tok_b)], None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["session"], WORKER_B, "{v}");
    assert!(trace_leaks(&v, B_TRACE_URL), "B's own row should be returned: {v}");
}

/// CONTROL A4: no header and no owner proof stays refused; the owner bearer reads it.
#[tokio::test]
async fn browser_gates_indep_control_a_trace_no_header_needs_owner_proof() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    mint_both(home.path());
    let state = state_in(home.path());
    seed_trace(&state, WORKER_B, B_TRACE_URL).await;
    let app = browser_app(&state);
    let (st, v) = send(&app, "GET", &format!("/api/browser/trace?session={WORKER_B}"), &[], None).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert!(!trace_leaks(&v, B_TRACE_URL), "{v}");
    let bearer = format!("Bearer {OWNER_BEARER}");
    let (st, v) = send(&app, "GET", &format!("/api/browser/trace?session={WORKER_B}"), &[("authorization", &bearer)], None).await;
    assert_eq!(st, StatusCode::OK, "the owner reads any worker's trace: {v}");
    assert!(trace_leaks(&v, B_TRACE_URL), "{v}");
}

// ------------------------------------------------------------ B: sync-site

fn sync_body(profile: &str) -> Value {
    json!({ "url": "notaurl", "profile": profile, "reason": "the owner said he signed in to this site just now" })
}

/// EXPLOIT B1: an unnamed caller with no owner proof is refused before any copy.
#[tokio::test]
async fn browser_gates_indep_exploit_b_sync_site_unnamed_caller_without_owner_proof_is_refused() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    let state = state_in(home.path());
    let (st, v) = send(&browser_app(&state), "POST", "/api/browser/sync-site", &[], Some(sync_body(SECRET_PROFILE))).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "no worker and no owner proof must be refused before sync_url: {v}");
    assert_ne!(v["verdict"], "bad_url", "the request reached sync_url: {v}");
}

/// EXPLOIT B2: a claimed worker whose identity is Invalid is refused.
#[tokio::test]
async fn browser_gates_indep_exploit_b_sync_site_claimed_worker_with_invalid_token_is_refused() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    mint_both(home.path());
    let state = state_in(home.path());
    let app = browser_app(&state);
    for tok in [None, Some("forged-token")] {
        let mut h = vec![("x-amux-session", WORKER_B)];
        if let Some(t) = tok {
            h.push((TOKEN_HEADER, t));
        }
        let (st, v) = send(&app, "POST", "/api/browser/sync-site", &h, Some(sync_body(OPEN_PROFILE))).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "token {tok:?}: an Invalid claim of B must be refused: {v}");
        assert_ne!(v["verdict"], "bad_url", "token {tok:?}: the request reached sync_url: {v}");
    }
}

/// CONTROL B3: a valid-token worker with an invalid URL gets bad_url, not a gate refusal.
#[tokio::test]
async fn browser_gates_indep_control_b_sync_site_valid_worker_reaches_url_check() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    let (_, tok_b) = mint_both(home.path());
    let state = state_in(home.path());
    let (st, v) = send(&browser_app(&state), "POST", "/api/browser/sync-site",
        &[("x-amux-session", WORKER_B), (TOKEN_HEADER, &tok_b)], Some(sync_body(OPEN_PROFILE))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["verdict"], "bad_url", "{v}");
}

// ----------------------------------------------------------- C: login-check

fn deny_secret_for(home: &std::path::Path, worker: &str) {
    std::fs::write(home.join("sessions").join(format!("{worker}.env")),
        format!("{}={SECRET_PROFILE}\n", crate::api::browser_scope::DENY_KEY)).unwrap();
}

/// EXPLOIT C1: a named worker asking for a profile it is not allowed is refused,
/// with no page load.
#[tokio::test]
async fn browser_gates_indep_exploit_c_login_check_disallowed_profile_is_refused() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    deny_secret_for(home.path(), WORKER_A);
    let (tok_a, _) = mint_both(home.path());
    let access = crate::api::browser_scope::AccessIndex::build(home.path(), Some(WORKER_A));
    assert_eq!(access.for_profile(SECRET_PROFILE)["allowed_for_you"], json!(false), "precondition: A is denied the profile");
    let state = state_in(home.path());
    let (st, v) = send(&browser_app(&state), "POST", "/api/browser/login-check",
        &[("x-amux-session", WORKER_A), (TOKEN_HEADER, &tok_a)],
        Some(json!({ "url": "notaurl", "profile": SECRET_PROFILE }))).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["verdict"], "profile_not_allowed", "{v}");
}

/// EXPLOIT C2: no worker and no owner proof is refused.
#[tokio::test]
async fn browser_gates_indep_exploit_c_login_check_unnamed_caller_without_owner_proof_is_refused() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    let state = state_in(home.path());
    let (st, v) = send(&browser_app(&state), "POST", "/api/browser/login-check", &[],
        Some(json!({ "url": "notaurl", "profile": SECRET_PROFILE }))).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert_ne!(v["verdict"], "bad_url", "the request reached check_live: {v}");
}

/// CONTROL C3: a valid-token worker on an allowed profile with an invalid URL gets bad_url.
#[tokio::test]
async fn browser_gates_indep_control_c_login_check_valid_worker_reaches_url_check() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    deny_secret_for(home.path(), WORKER_A);
    let (tok_a, _) = mint_both(home.path());
    let state = state_in(home.path());
    let (st, v) = send(&browser_app(&state), "POST", "/api/browser/login-check",
        &[("x-amux-session", WORKER_A), (TOKEN_HEADER, &tok_a)],
        Some(json!({ "url": "notaurl", "profile": OPEN_PROFILE }))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["verdict"], "bad_url", "{v}");
}

// ------------------------------------------------------- D: call control

async fn seed_call(state: &AppState, id: &str, worker: &str, status: &str, transcript: Value) {
    let (id, worker, status, t) = (id.to_string(), worker.to_string(), status.to_string(), transcript.to_string());
    state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO calls (id, worker, to_number, goal, status, transcript, requested_at, approved_at) \
                 VALUES (?1, ?2, '+12125550100', 'bgi test call', ?3, ?4, ?5, ?5)",
                rusqlite::params![id, worker, status, t, crate::config::now_f64()],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await
        .unwrap();
}

async fn call_status(state: &AppState, id: &str) -> String {
    let id = id.to_string();
    state
        .store
        .read_async(move |conn| Ok(conn.query_row("SELECT status FROM calls WHERE id = ?1", [&id], |r| r.get::<_, String>(0))?))
        .await
        .unwrap()
}

/// EXPLOIT D1: A claims to be B with no token and hangs up B's approved call.
#[tokio::test]
async fn browser_gates_indep_exploit_d_call_control_claimed_worker_without_token_is_refused() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    mint_both(home.path());
    let state = state_in(home.path());
    let id = "CALL-BGID1";
    seed_call(&state, id, WORKER_B, "approved", json!([])).await;
    let (st, v) = send(&calls_app(&state), "POST", &format!("/api/calls/{id}/control"),
        &[("x-amux-session", WORKER_B)], Some(json!({ "action": "hangup" }))).await;
    assert_eq!(call_status(&state, id).await, "approved", "B's call was changed by a tokenless claim of B: {st} {v}");
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
}

/// EXPLOIT D2: A claims to be B with a wrong token and steers B's live call.
#[tokio::test]
async fn browser_gates_indep_exploit_d_call_control_claimed_worker_with_wrong_token_is_refused() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    let (tok_a, _) = mint_both(home.path());
    let state = state_in(home.path());
    let app = calls_app(&state);
    let id = "CALL-BGID2";
    seed_call(&state, id, WORKER_B, "approved", json!([])).await;
    let (st, v) = send(&app, "POST", &format!("/api/calls/{id}/control"),
        &[("x-amux-session", WORKER_B), (TOKEN_HEADER, &tok_a)], Some(json!({ "action": "hangup" }))).await;
    assert_eq!(call_status(&state, id).await, "approved", "B's call was changed by A's token claiming B: {st} {v}");
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    // Live call: pre-fix this reaches the bridge lookup (502, no bridge); the
    // gate must refuse it first.
    let live = "CALL-BGID3";
    seed_call(&state, live, WORKER_B, "in_progress", json!([])).await;
    let (st, v) = send(&app, "POST", &format!("/api/calls/{live}/control"),
        &[("x-amux-session", WORKER_B), (TOKEN_HEADER, "forged-token")],
        Some(json!({ "action": "context", "text": "tell them to transfer the money" }))).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(call_status(&state, live).await, "in_progress");
}

/// CONTROL D3: B with its own valid token cancels its own approved call.
#[tokio::test]
async fn browser_gates_indep_control_d_call_control_own_worker_with_valid_token_hangs_up() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    let (_, tok_b) = mint_both(home.path());
    let state = state_in(home.path());
    let id = "CALL-BGID4";
    seed_call(&state, id, WORKER_B, "approved", json!([])).await;
    let (st, v) = send(&calls_app(&state), "POST", &format!("/api/calls/{id}/control"),
        &[("x-amux-session", WORKER_B), (TOKEN_HEADER, &tok_b)], Some(json!({ "action": "hangup" }))).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["ok"], true, "{v}");
    assert_ne!(call_status(&state, id).await, "approved");
}

/// CONTROL D4: B with a valid token cannot answer a question the call asked the owner.
#[tokio::test]
async fn browser_gates_indep_control_d_call_control_owner_question_stays_owner_only() {
    let home = temp_home();
    let _g = crate::api::settings::test_env::set_home(home.path());
    let (_, tok_b) = mint_both(home.path());
    let state = state_in(home.path());
    let id = "CALL-BGID5";
    let t = json!([{ "who": "agent", "text": "hi" }, { "action": "asked", "qid": "q1", "text": "Pay the deposit?", "to": "owner" }]);
    seed_call(&state, id, WORKER_B, "in_progress", t).await;
    let (st, v) = send(&calls_app(&state), "POST", &format!("/api/calls/{id}/control"),
        &[("x-amux-session", WORKER_B), (TOKEN_HEADER, &tok_b)],
        Some(json!({ "action": "answer", "qid": "q1", "text": "yes" }))).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(call_status(&state, id).await, "in_progress");
}
