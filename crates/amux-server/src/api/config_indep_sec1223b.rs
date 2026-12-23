//! Independent security tests (AppSec, amux 12-23 b), written from the contract
//! and the PRE-FIX code on origin/main 537f298935 only.
//!
//! Included as `crate::api::indep_sec1223b` (see README.md). Every path below is
//! absolute (`crate::...`), so the file only needs to be a test module somewhere
//! inside the crate; it uses no private item of any module.
//!
//! The harness copies the shape of `api/auth.rs` tests (an AppState over a temp
//! store, routes behind `auth::require_bearer`, a `ConnectInfo` of 127.0.0.1)
//! and `api/settings.rs` `test_env::set_home` for a temp AMUX_HOME.

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

use crate::api::connectors::ConnectorsCtx;
use crate::integrations::email::{HttpTransport, ReqwestTransport};

const OWNER: &str = "indep-owner-token-1223b";

// ---------------------------------------------------------------------------
// Network boundary: real HTTP, but only to the fixture listener.
// ---------------------------------------------------------------------------

/// Forwards to a real reqwest client only for URLs under `base`; anything else
/// is refused without touching the network. `calls` counts forwarded requests.
struct FixtureHttp {
    base: Option<String>,
    inner: ReqwestTransport,
    calls: AtomicUsize,
}

impl FixtureHttp {
    fn new(base: Option<String>) -> Arc<Self> {
        Arc::new(Self { base, inner: ReqwestTransport::new(), calls: AtomicUsize::new(0) })
    }
    fn allows(&self, url: &str) -> bool {
        self.base.as_deref().is_some_and(|b| url.starts_with(b))
    }
}

#[async_trait::async_trait]
impl HttpTransport for FixtureHttp {
    async fn get(&self, url: &str, bearer: Option<&str>) -> Result<(u16, Value), String> {
        if !self.allows(url) {
            return Err("indep: no network outside the fixture listener".into());
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(url, bearer).await
    }
    async fn post_json(&self, url: &str, bearer: Option<&str>, body: &Value) -> Result<(u16, Value), String> {
        if !self.allows(url) {
            return Err("indep: no network outside the fixture listener".into());
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.post_json(url, bearer, body).await
    }
    async fn post_form(&self, url: &str, form: &[(String, String)]) -> Result<(u16, Value), String> {
        if !self.allows(url) {
            return Err("indep: no network outside the fixture listener".into());
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.post_form(url, form).await
    }
}

/// A local TcpListener that counts accepted connections and answers each with
/// `200 {}`. Stopped (and its thread joined) on drop.
struct CountingListener {
    port: u16,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CountingListener {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (a, s) = (accepted.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        a.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buf = [0u8; 8192];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, accepted, stop, thread: Some(thread) }
    }
    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for CountingListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Server fixture: temp AMUX_HOME, owner credential configured, loopback peer.
// ---------------------------------------------------------------------------

/// Clears the thread-local loopback mode on drop.
struct LoopbackReset;
impl Drop for LoopbackReset {
    fn drop(&mut self) {
        crate::api::loopback_trust::test_state::set_mode(None);
    }
}

struct Fixture {
    // Drop order is declaration order: restore env first, then delete dirs.
    _home_guard: crate::api::settings::test_env::HomeGuard,
    _proof: crate::api::human_proof::test_override::Guard,
    _loopback: LoopbackReset,
    store: crate::db::SharedStore,
    app: Router,
    home: tempfile::TempDir,
    _db: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let home_guard = crate::api::settings::test_env::set_home(home.path());
        // "Owner credential configured": the server has an owner token, and the
        // anonymous-is-owner check runs in enforce on this thread.
        let proof = crate::api::human_proof::test_override::set(crate::api::human_proof::Mode::Enforce, true);
        // Uncredentialed loopback is ADMITTED by require_bearer (the default,
        // report), so the handler under test is what has to refuse. Pinned so
        // a machine's AMUX_LOOPBACK_TRUST cannot turn a 403 into a 401.
        crate::api::loopback_trust::test_state::set_mode(Some(crate::api::loopback_trust::Mode::Report));

        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("server.env"), "OWNER_SETTING=keep\n").unwrap();
        std::fs::write(home.path().join("sessions/w1.env"), "CC_DIR=/tmp\nCC_TAGS=old\n").unwrap();

        let db = tempfile::tempdir().unwrap();
        let store: crate::db::SharedStore = Arc::new(crate::db::Store::open(&db.path().join("t.db")).unwrap());
        let st = crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: Some(OWNER.to_string()),
            reconciled: Arc::new(AtomicBool::new(true)),
        };
        let ctx = Arc::new(ConnectorsCtx { http: FixtureHttp::new(None), home: home.path().to_path_buf() });
        let app = Router::new()
            .route("/api/config/apply", axum::routing::put(crate::api::config_iac::apply))
            .route("/api/move/import", axum::routing::post(crate::api::move_bundle::import))
            .merge(crate::api::connectors::routes_with(ctx))
            .layer(axum::middleware::from_fn_with_state(st.clone(), crate::api::auth::require_bearer))
            .with_state(st);
        Fixture {
            _home_guard: home_guard,
            _proof: proof,
            _loopback: LoopbackReset,
            store,
            app,
            home,
            _db: db,
        }
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.home.path().join(rel)
    }

    /// One request from 127.0.0.1. `headers` are sent as given.
    async fn send(&self, method: &str, uri: &str, headers: &[(&str, &str)], body: Option<Vec<u8>>) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut req = b.body(body.map(Body::from).unwrap_or_else(Body::empty)).unwrap();
        req.extensions_mut().insert(ConnectInfo("127.0.0.1:55555".parse::<SocketAddr>().unwrap()));
        let r = self.app.clone().oneshot(req).await.unwrap();
        let status = r.status();
        let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn apply(&self, doc: Value, extra: &[(&str, &str)]) -> (StatusCode, Value) {
        let mut h: Vec<(&str, &str)> = vec![("content-type", "application/json")];
        h.extend_from_slice(extra);
        self.send("PUT", "/api/config/apply", &h, Some(doc.to_string().into_bytes())).await
    }

    fn pref(&self, key: &str) -> Option<String> {
        let conn = self.store.read().unwrap();
        conn.query_row("SELECT value FROM prefs WHERE key=?1", rusqlite::params![key], |r| r.get::<_, String>(0))
            .ok()
    }
}

/// Bytes of server.env and of every file under sessions/.
fn snapshot(home: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    if let Ok(b) = std::fs::read(home.join("server.env")) {
        out.insert("server.env".to_string(), b);
    }
    if let Ok(rd) = std::fs::read_dir(home.join("sessions")) {
        for e in rd.flatten() {
            if let Ok(b) = std::fs::read(e.path()) {
                out.insert(format!("sessions/{}", e.file_name().to_string_lossy()), b);
            }
        }
    }
    out
}

fn bearer() -> String {
    format!("Bearer {OWNER}")
}

// ---------------------------------------------------------------------------
// A. Config apply needs the owner, not merely the absence of a session name.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a1_apply_without_owner_proof_from_loopback_is_refused_and_writes_nothing() {
    let fx = Fixture::new();
    let before = snapshot(fx.home.path());
    let (status, body) = fx.apply(json!({"workers": [{"name": "w1", "tags": "admin"}]}), &[]).await;
    let after = snapshot(fx.home.path());
    assert_eq!(status, StatusCode::FORBIDDEN, "no Authorization from loopback must not apply instance config: {body}");
    assert_eq!(before, after, "a refused apply must not change server.env or sessions/*.env");
}

#[tokio::test]
async fn a2_apply_naming_a_session_without_owner_proof_is_refused_and_writes_nothing() {
    let fx = Fixture::new();
    let before = snapshot(fx.home.path());
    let (status, body) = fx.apply(json!({"workers": [{"name": "w1", "tags": "admin"}]}), &[("x-amux-session", "w1")]).await;
    let after = snapshot(fx.home.path());
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(before, after);
}

// ---------------------------------------------------------------------------
// B. Even the owner cannot write outside sessions/ or smuggle an env line.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn b1_owner_apply_of_a_traversal_worker_name_is_400_and_writes_nothing() {
    let fx = Fixture::new();
    let before = snapshot(fx.home.path());
    let auth = bearer();
    let (status, body) = fx
        .apply(json!({"workers": [{"name": "../server", "tags": "admin"}]}), &[("authorization", auth.as_str())])
        .await;
    let after = snapshot(fx.home.path());
    assert_eq!(status, StatusCode::BAD_REQUEST, "a worker name '../server' must be refused: {body}");
    assert_eq!(before, after, "server.env and sessions/*.env must be byte-identical after a refused apply");
}

#[tokio::test]
async fn b2_owner_apply_of_a_newline_in_a_worker_value_is_400_and_writes_nothing() {
    let fx = Fixture::new();
    let before = snapshot(fx.home.path());
    let auth = bearer();
    let (status, body) = fx
        .apply(
            json!({"workers": [{"name": "w1", "dir": "/tmp/x\nAMUX_CAP_PAY=1"}]}),
            &[("authorization", auth.as_str())],
        )
        .await;
    let after = snapshot(fx.home.path());
    assert_eq!(status, StatusCode::BAD_REQUEST, "a value carrying a newline must be refused: {body}");
    assert_eq!(before, after, "server.env and sessions/*.env must be byte-identical after a refused apply");
}

#[tokio::test]
async fn control_owner_apply_of_a_valid_declaration_writes_the_worker_env() {
    let fx = Fixture::new();
    let auth = bearer();
    let (status, body) = fx
        .apply(json!({"workers": [{"name": "w1", "tags": "x"}]}), &[("authorization", auth.as_str())])
        .await;
    assert!(status.is_success(), "the owner applies a valid declaration: {status} {body}");
    let env = crate::config::parse_env_file(&fx.path("sessions/w1.env"));
    assert_eq!(env.get("CC_TAGS").map(String::as_str), Some("x"), "{env:?}");
}

// ---------------------------------------------------------------------------
// C. A non-dry-run move import needs the owner.
// ---------------------------------------------------------------------------

fn move_bundle_doc() -> Vec<u8> {
    json!({
        "format": crate::api::move_bundle::FORMAT,
        "version": crate::api::move_bundle::VERSION,
        "schema_version": 0,
        "tables": {},
        "config": {
            "skins": {"global": {"indep": "1223b"}},
            "workers": [{"name": "mv1", "tags": "admin"}],
        },
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
async fn c_move_import_without_owner_proof_is_refused_and_changes_nothing() {
    let fx = Fixture::new();
    let before = snapshot(fx.home.path());
    let (status, body) = fx
        .send("POST", "/api/move/import?dry_run=0", &[("content-type", "application/json")], Some(move_bundle_doc()))
        .await;
    let after = snapshot(fx.home.path());
    assert_eq!(status, StatusCode::FORBIDDEN, "an applying import from an unproven caller must be refused: {body}");
    assert_eq!(before, after, "no sessions/*.env or server.env change");
    assert!(!fx.path("sessions/mv1.env").exists(), "the bundle's worker must not be declared");
    assert_eq!(fx.pref("skin:global"), None, "the bundle's config must not reach the store");
}

#[tokio::test]
async fn control_owner_move_import_applies_the_same_bundle() {
    let fx = Fixture::new();
    let auth = bearer();
    let (status, body) = fx
        .send(
            "POST",
            "/api/move/import?dry_run=0",
            &[("content-type", "application/json"), ("authorization", auth.as_str())],
            Some(move_bundle_doc()),
        )
        .await;
    assert!(status.is_success(), "the owner imports the bundle: {status} {body}");
    let env = crate::config::parse_env_file(&fx.path("sessions/mv1.env"));
    assert_eq!(env.get("CC_TAGS").map(String::as_str), Some("admin"), "{env:?}");
}

// ---------------------------------------------------------------------------
// D. Deleting a declared connector needs the owner.
// ---------------------------------------------------------------------------

fn seed_declared(home: &Path, key_env: &str, test_url: &str) {
    std::fs::create_dir_all(home.join("connectors")).unwrap();
    let list = json!([{"id": "acme", "label": "Acme", "kind": "api_key", "key_env": key_env, "test_url": test_url}]);
    std::fs::write(home.join("connectors").join("custom.json"), list.to_string()).unwrap();
}

fn store_plain(home: &Path) -> Vec<u8> {
    crate::integrations::secure_store::read_bytes(home.join("connectors").join("custom.json")).unwrap()
}

#[tokio::test]
async fn d_worker_delete_of_a_declared_connector_is_refused_and_the_store_is_unchanged() {
    let fx = Fixture::new();
    seed_declared(fx.home.path(), "ACME_INDEP_KEY", "https://api.acme.test/me");
    let before = store_plain(fx.home.path());
    let (status, body) = fx.send("DELETE", "/api/connectors/acme", &[("x-amux-session", "w")], None).await;
    let after = store_plain(fx.home.path());
    assert_eq!(status, StatusCode::FORBIDDEN, "a worker must not delete a declared connector: {body}");
    assert_eq!(before, after, "the connector store must be unchanged");
}

#[tokio::test]
async fn control_owner_delete_of_a_declared_connector_succeeds() {
    let fx = Fixture::new();
    seed_declared(fx.home.path(), "ACME_INDEP_KEY", "https://api.acme.test/me");
    let auth = bearer();
    let (status, body) = fx.send("DELETE", "/api/connectors/acme", &[("authorization", auth.as_str())], None).await;
    assert!(status.is_success(), "the owner deletes it: {status} {body}");
    let list: Value = serde_json::from_slice(&store_plain(fx.home.path())).unwrap();
    assert!(
        !list.as_array().into_iter().flatten().any(|c| c["id"] == "acme"),
        "acme must be gone: {list}"
    );
}

// ---------------------------------------------------------------------------
// E. Upkeep must not send a declared key the owner never agreed to send.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e_maintenance_pass_sends_nothing_for_an_unapproved_declared_api_key() {
    let home = tempfile::tempdir().unwrap();
    let _home_guard = crate::api::settings::test_env::set_home(home.path());
    let listener = CountingListener::start();
    // Declared api_key connector: no approved_sends, test_url at the listener.
    seed_declared(home.path(), "ACME_INDEP_KEY", &format!("{}/me", listener.base()));
    std::fs::write(home.path().join("server.env"), "ACME_INDEP_KEY=indep-fixture-key-1223b\n").unwrap();
    let http = FixtureHttp::new(Some(listener.base()));
    let ctx = ConnectorsCtx { http: http.clone(), home: home.path().to_path_buf() };

    let report = crate::api::connectors::maintenance_pass(&ctx).await;

    let forwarded = http.calls.load(Ordering::SeqCst);
    let accepted = listener.accepted.load(Ordering::SeqCst);
    drop(listener);
    assert_eq!(forwarded, 0, "upkeep sent the unapproved key toward the listener: {report}");
    assert_eq!(accepted, 0, "the listener received {accepted} request(s): {report}");
    assert!(!report.to_string().contains("indep-fixture-key-1223b"), "the key must not appear in the report");
}
