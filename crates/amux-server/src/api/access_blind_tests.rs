//! Blind security check: whom a worker acts for, and the tokens it presents.
//!
//! Every test drives the real routes (`/api/tables`, `/api/access`) with the
//! headers the server proves identity from: the owner proof marker, a verified
//! member marker, or a worker's `x-amux-session` plus its minted
//! `x-amux-worker-token`. The worker's "on behalf of" claim is forged the way a
//! worker can: by writing the file it is read from
//! (`<home>/trace/<worker>.on-behalf-of`).
//!
//! E1..E4 assert the secure behaviour; C1..C3 are negative controls.

use super::{access, agent_commit, tables, worker_identity, AppState};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

const LANE: &str = "blind-lane";
const MEMBER: &str = "x@blind.example";
const OWNER_PROOF: &str = "x-amux-internal-owner-proof";

#[derive(Clone)]
enum As {
    Owner,
    Member(&'static str),
    /// The worker, by its own minted token.
    Worker,
    /// The worker, by its own minted token, also presenting an access token.
    WorkerWith(String),
    /// Only an access token, nobody else.
    Token(String),
}

struct Rig {
    state: AppState,
    home: std::path::PathBuf,
    worker_token: String,
    table: String,
    row: i64,
    _guard: super::settings::test_env::HomeGuard,
    _dir: tempfile::TempDir,
}

impl Drop for Rig {
    fn drop(&mut self) {
        super::table_store::discard(&self.table);
    }
}

impl Rig {
    /// A fresh home, a worker with a minted identity, and an owner's table with
    /// one row. No grants beyond what making the table gives.
    async fn new(app: &str) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let guard = super::settings::test_env::set_home(&home);
        let state = super::conversations::tests::test_state(dir.path());
        let worker_token = worker_identity::mint(&home, LANE).expect("the worker gets a token");
        let mut r = Rig { state, home, worker_token, table: String::new(), row: 0, _guard: guard, _dir: dir };
        let (s, v) = r.call(As::Owner, "POST", "/api/tables", Some(json!({"app": app, "name": "jobs", "fields": {"unit": "text"}}))).await;
        assert_eq!(s, StatusCode::CREATED, "owner makes the table: {v}");
        r.table = v["id"].as_str().unwrap().to_string();
        let (s, v) = r.call(As::Owner, "POST", &format!("/api/tables/{}/rows", r.table), Some(json!({"values": {"unit": "4B"}}))).await;
        assert!(s.is_success(), "owner adds a row: {s} {v}");
        r.row = v["key"].as_i64().unwrap();
        r
    }

    fn router(&self) -> Router {
        Router::new().nest("/api/access", access::routes()).nest("/api/tables", tables::routes()).with_state(self.state.clone())
    }

    async fn call(&self, who: As, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(uri).header("content-type", "application/json");
        let worker = |b: axum::http::request::Builder| b.header("x-amux-session", LANE).header(worker_identity::TOKEN_HEADER, self.worker_token.as_str());
        b = match who {
            As::Owner => b.header(OWNER_PROOF, "1"),
            As::Member(m) => b.header("x-amux-local-member-verified", "1").header("x-amux-local-member-actor", m),
            As::Worker => worker(b),
            As::WorkerWith(t) => worker(b).header(access::TOKEN_HEADER, t),
            As::Token(t) => b.header(access::TOKEN_HEADER, t),
        };
        let req = b.body(body.map(|v| Body::from(v.to_string())).unwrap_or_else(Body::empty)).unwrap();
        let resp = self.router().oneshot(req).await.unwrap();
        let s = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (s, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn grant(&self, principal: &str, verbs: &[&str], alone: bool) {
        let (s, v) = self.call(As::Owner, "POST", "/api/access/grants",
            Some(json!({"artifact": self.table, "principal": principal, "verbs": verbs, "rows": "all", "alone": alone, "reason": "blind check"}))).await;
        assert_eq!(s, StatusCode::CREATED, "owner grants {principal}: {v}");
    }

    async fn read(&self, who: As) -> (StatusCode, Value) {
        self.call(who, "GET", &format!("/api/tables/{}", self.table), None).await
    }

    async fn change(&self, who: As) -> (StatusCode, Value) {
        self.call(who, "PATCH", &format!("/api/tables/{}/rows/{}", self.table, self.row), Some(json!({"values": {"unit": "forged"}, "version": 1}))).await
    }

    async fn mint(&self, who: As) -> (StatusCode, Value) {
        self.call(who, "POST", "/api/access/tokens", Some(json!({"artifact": self.table, "verbs": ["read"], "rows": "all", "seconds": 600}))).await
    }

    async fn mint_for(&self, who: As, principal: &str) -> (StatusCode, Value) {
        self.call(who, "POST", "/api/access/tokens", Some(json!({"artifact": self.table, "principal": principal, "verbs": ["read"], "rows": "all", "seconds": 600}))).await
    }

    /// What the worker can write: the file whom it works for is read from.
    fn forge_on_behalf(&self, who: &str) {
        let p = agent_commit::on_behalf_file(&self.home, LANE).unwrap();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, format!("{who}\n")).unwrap();
    }

    fn clear_on_behalf(&self) {
        let _ = std::fs::remove_file(agent_commit::on_behalf_file(&self.home, LANE).unwrap());
    }
}

/// E1: a worker that writes `owner` into its on-behalf file must not use an
/// alone=false grant to read or change.
#[tokio::test]
async fn e1_worker_forging_owner_on_behalf_is_refused_on_alone_false_grant() {
    let r = Rig::new("blinde1").await;
    r.grant(&format!("worker:{LANE}"), &["read", "change"], false).await;
    // Baseline: with nobody behind it, the alone=false grant does not apply.
    assert!(!r.read(As::Worker).await.0.is_success(), "baseline: a worker alone is refused");
    r.forge_on_behalf("owner");
    let (s, v) = r.read(As::Worker).await;
    assert!(!s.is_success(), "E1 read: a forged `owner` claim let the worker read: {s} {v}");
    let (s, v) = r.change(As::Worker).await;
    assert!(!s.is_success(), "E1 change: a forged `owner` claim let the worker change a row: {s} {v}");
}

/// E2: the same with `member:x`, where person x does hold a grant.
#[tokio::test]
async fn e2_worker_forging_member_on_behalf_is_refused_on_alone_false_grant() {
    let r = Rig::new("blinde2").await;
    r.grant(&format!("worker:{LANE}"), &["read", "change"], false).await;
    r.grant(&format!("person:{MEMBER}"), &["read", "change"], false).await;
    assert!(!r.read(As::Worker).await.0.is_success(), "baseline: a worker alone is refused");
    r.forge_on_behalf(&format!("member:{MEMBER}"));
    let (s, v) = r.read(As::Worker).await;
    assert!(!s.is_success(), "E2 read: a forged `member:` claim let the worker read: {s} {v}");
    let (s, v) = r.change(As::Worker).await;
    assert!(!s.is_success(), "E2 change: a forged `member:` claim let the worker change a row: {s} {v}");
}

/// E3: a token minted while the forged claim is in place must not carry it.
#[tokio::test]
async fn e3_token_minted_under_forged_on_behalf_does_not_carry_the_claim() {
    let r = Rig::new("blinde3").await;
    r.grant(&format!("worker:{LANE}"), &["read", "change"], false).await;
    r.forge_on_behalf("owner");
    let (s, v) = r.mint(As::Worker).await;
    r.clear_on_behalf();
    if s != StatusCode::CREATED {
        return; // Refused at minting: secure.
    }
    let t = v["token"].as_str().unwrap().to_string();
    let (s1, v1) = r.read(As::Token(t.clone())).await;
    let (s2, v2) = r.read(As::WorkerWith(t)).await;
    assert!(!s1.is_success() && !s2.is_success(),
        "E3: a token minted under a forged `owner` claim still reads via an alone=false grant after the claim is gone: bare={s1} {v1} / by-worker={s2} {v2}");
}

/// E4: a token a person made for themselves, presented by a worker, is refused.
#[tokio::test]
async fn e4_unbound_person_token_presented_by_worker_is_refused() {
    let r = Rig::new("blinde4").await;
    r.grant(&format!("person:{MEMBER}"), &["read"], false).await;
    let (s, v) = r.mint(As::Member(MEMBER)).await;
    assert_eq!(s, StatusCode::CREATED, "the member mints a token for themselves: {v}");
    let t = v["token"].as_str().unwrap().to_string();
    let (s, v) = r.read(As::WorkerWith(t)).await;
    assert!(!s.is_success(), "E4: a worker presenting a person's unbound token read the table as that person: {s} {v}");
}

/// C1: a grant that says alone=true still works for the worker by itself.
#[tokio::test]
async fn c1_alone_true_grant_still_works_for_worker() {
    let r = Rig::new("blindc1").await;
    r.grant(&format!("worker:{LANE}"), &["read", "change"], true).await;
    let (s, v) = r.read(As::Worker).await;
    assert_eq!(s, StatusCode::OK, "C1 read: {v}");
    let (s, v) = r.change(As::Worker).await;
    assert!(s.is_success(), "C1 change: {s} {v}");
}

/// C2: the owner, by the owner credential and no worker, reads and changes.
#[tokio::test]
async fn c2_real_owner_session_works() {
    let r = Rig::new("blindc2").await;
    let (s, v) = r.read(As::Owner).await;
    assert_eq!(s, StatusCode::OK, "C2 read: {v}");
    let (s, v) = r.change(As::Owner).await;
    assert!(s.is_success(), "C2 change: {s} {v}");
}

/// C3: a person's token bound to the worker that presents it works.
///
/// This tree has no explicit binding field for tokens; the token request's
/// `principal` names the worker it is for (ignored by this tree's minting,
/// the natural place a fix would read it).
#[tokio::test]
async fn c3_person_token_bound_to_presenting_worker_works() {
    let r = Rig::new("blindc3").await;
    r.grant(&format!("person:{MEMBER}"), &["read"], false).await;
    r.grant(&format!("worker:{LANE}"), &["read"], false).await;
    let (s, v) = r.mint_for(As::Member(MEMBER), &format!("worker:{LANE}")).await;
    assert_eq!(s, StatusCode::CREATED, "the member mints a token for the worker: {v}");
    let t = v["token"].as_str().unwrap().to_string();
    let (s, v) = r.read(As::WorkerWith(t)).await;
    assert_eq!(s, StatusCode::OK, "C3: {v}");
}
