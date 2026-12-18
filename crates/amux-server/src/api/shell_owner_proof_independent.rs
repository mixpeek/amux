//! Independent security regression tests: the dashboard shell and the owner UI proof.
//!
//! What this file reaches, and what it does not:
//!
//! * FINDING 1 (a member's page carries the owner's UI token) is exercised end to end:
//!   invite, accept, load the shell through `crate::api::router`, then feed what the
//!   page holds to `owner_ui_proof`. The three exploit_* tests fail on the unfixed code.
//!
//! * FINDING 2 (any member cookie blocks the tailnet owner sign-in) has no exploit_*
//!   test here. These tests were written from 9c7b59dc4, which had no test hook for a
//!   verified owner device. The fix added one (`static_files::TEST_TAILNET_OWNER`), and
//!   `org::tests::a_member_page_holds_no_owner_proof_and_a_forged_cookie_blocks_nothing`
//!   drives the gate through it. The controls here cover the nearest functions: the
//!   sign-in step `serve_shell` calls (`establish_owner_session`, and the `?_token=` path
//!   through the router) is not blocked by a forged or removed member cookie, a live
//!   member keeps the member session, and an unverified peer never gets an owner session.
//!
//! * Rule 4: POST /api/email/send, the mention grant and the "no route answers 403"
//!   sweep are not reachable offline with the code shown (`held_unless_owner` is
//!   private and no route list is shown). `owner_ui_proof` is tested with the copied
//!   value instead, behind the real `local_member_identity` middleware. No email is sent.
//!
//! The store lives in a temp dir and no process env is changed. Serving the shell lets
//! the production bootstrap read the default model from AMUX_HOME (read only), exactly
//! as the shell test in org.rs already does; nothing here writes outside the temp dir.

use super::session_verbs::owner_ui_proof;
use super::{org, static_files, AppState};
use crate::db::Store;
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode, Uri};
use axum::routing::get;
use axum::Router;
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use tower::ServiceExt;

const OWNER_TOKEN: &str = "ownertok-7f3a9c51e2d44b06a1c8";
const BEARER: &str = "Bearer ownertok-7f3a9c51e2d44b06a1c8";
/// A documentation-range peer: never this machine, never a tailnet address.
const REMOTE: &str = "203.0.113.5:50123";
/// Inside the tailnet range but not vouched for by any daemon: an address is not a credential.
const TAILNET_RANGE: &str = "100.64.1.2:50123";
const HOST: &str = "203.0.113.9:8824";
const DOC: &str = "<head><!-- AMUX-BOOTSTRAP-BEGIN x -->STALE-BOOTSTRAP-PLACEHOLDER<!-- AMUX-BOOTSTRAP-END --></head>";

struct Rig {
    app: Router,
    probe: Router,
    state: AppState,
    _dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("shell-owner-proof.db")).unwrap();
    let state = AppState {
        store: Arc::new(store),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: Some(OWNER_TOKEN.into()),
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    // A two-route probe behind the real member middleware: it reports what a handler
    // sees after cookie verification, so no internal marker is ever forged by hand.
    let probe = Router::new()
        .route("/probe", get(probe_proof))
        .route("/probe-doc", get(probe_doc))
        .layer(axum::middleware::from_fn_with_state(state.clone(), org::local_member_identity))
        .with_state(state.clone());
    Rig { app: crate::api::router(state.clone()), probe, state, _dir: dir }
}

async fn probe_proof(State(state): State<AppState>, headers: HeaderMap) -> String {
    let id = headers.get("x-amux-user-id").and_then(|v| v.to_str().ok()).unwrap_or("");
    let (proof, verified) = (owner_ui_proof(&state, &headers), org::is_verified_local_member(&headers));
    format!("proof={proof} verified={verified} member={id}")
}

async fn probe_doc(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> String {
    let peer: SocketAddr = REMOTE.parse().unwrap();
    static_files::bootstrap_for(DOC, &state, &headers, &uri, Some(peer.ip()))
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    peer: Option<&str>,
    body: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::from(body.to_string())).unwrap();
    if let Some(peer) = peer {
        request.extensions_mut().insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    }
    let response = app.clone().oneshot(request).await.unwrap();
    let (status, out) = (response.status(), response.headers().clone());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, out, String::from_utf8_lossy(&bytes).into_owned())
}

/// GET a dashboard path through the full router as a browser at `peer`.
async fn shell(rig: &Rig, path: &str, peer: &str, extra: &[(&str, &str)]) -> (StatusCode, HeaderMap, String) {
    let mut headers: Vec<(&str, &str)> = vec![("host", HOST)];
    headers.extend_from_slice(extra);
    send(&rig.app, "GET", path, Some(peer), "", &headers).await
}

async fn probe(rig: &Rig, path: &str, headers: &[(&str, &str)]) -> String {
    send(&rig.probe, "GET", path, None, "", headers).await.2
}

/// Invite and accept a member the way org.rs's own test does. Returns `name=value`.
async fn join(rig: &Rig) -> String {
    let (created, _, body) = send(
        &rig.app,
        "POST",
        "/api/org/invites",
        None,
        r#"{"email":"guest@example.com","scope_level":"global","grant_host_access":true}"#,
        &[("authorization", BEARER), ("content-type", "application/json"), ("host", "tailnet-host:8824"), ("x-forwarded-proto", "https")],
    )
    .await;
    assert_eq!(created, StatusCode::CREATED, "setup: {body}");
    let invite: serde_json::Value = serde_json::from_str(&body).unwrap();
    let path = format!("/invite/{}", invite["token"].as_str().unwrap());
    let form = [("content-type", "application/x-www-form-urlencoded")];
    let (accepted, headers, _) = send(&rig.app, "POST", &path, None, "email=guest%40example.com&name=Guest+User", &form).await;
    assert_eq!(accepted, StatusCode::SEE_OTHER, "setup: invite acceptance");
    let cookie = headers[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
    let seen = probe(rig, "/probe", &[("cookie", cookie.as_str())]).await;
    assert!(seen.contains("verified=true"), "setup: an accepted member must verify: {seen}");
    cookie
}

/// The owner removes the member behind `cookie`; the cookie itself stays in the browser.
async fn remove(rig: &Rig, cookie: &str) {
    let seen = probe(rig, "/probe", &[("cookie", cookie)]).await;
    let id = seen.split_once(" member=").map(|(_, id)| id).unwrap_or("");
    assert!(!id.is_empty(), "setup: the live member has an id: {seen}");
    let path = format!("/api/org/members/{id}");
    let (status, _, body) = send(&rig.app, "DELETE", &path, None, "", &[("authorization", BEARER)]).await;
    assert!(status.is_success(), "setup: the owner removes the member: {status} {body}");
    let after = probe(rig, "/probe", &[("cookie", cookie)]).await;
    assert!(after.contains("verified=false"), "setup: removal revokes the cookie: {after}");
}

fn forged_cookie() -> String {
    let full = org::member_cookie_header("forged-never-issued-invite-token", 3600);
    full.split(';').next().unwrap().to_string()
}

fn ui_token_in(page: &str) -> Option<String> {
    let raw = page.split("window._AMUX_UI_TOKEN=").nth(1)?.split(';').next()?;
    serde_json::from_str::<String>(raw).ok()
}

/// Every value a person could copy out of `page` that `owner_ui_proof` accepts with no
/// verified session: alone, or next to the raw (unverified) member cookie.
fn accepted_from(state: &AppState, page: &str, cookie: &str) -> Vec<String> {
    let mut candidates: BTreeSet<String> = page
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .filter(|token| token.len() >= 16)
        .map(str::to_string)
        .collect();
    candidates.extend(ui_token_in(page));
    candidates
        .into_iter()
        .filter(|value| {
            let mut headers = HeaderMap::new();
            headers.insert("x-amux-ui-token", HeaderValue::from_str(value).unwrap());
            let bare = owner_ui_proof(state, &headers);
            headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
            bare || owner_ui_proof(state, &headers)
        })
        .collect()
}

/// True when a response starts an owner session: the owner cookie with a non-empty value.
fn sets_owner_cookie(headers: &HeaderMap) -> bool {
    let prefix = format!("{}=", static_files::OWNER_COOKIE);
    headers.get_all(header::SET_COOKIE).iter().filter_map(|v| v.to_str().ok()).any(|cookie| {
        cookie
            .trim_start()
            .strip_prefix(prefix.as_str())
            .is_some_and(|rest| !rest.split(';').next().unwrap_or("").trim().is_empty())
    })
}

// ---- FINDING 1 / rule 1 -----------------------------------------------------

#[tokio::test]
async fn exploit_member_shell_carries_no_owner_ui_token() {
    let rig = rig();
    let cookie = join(&rig).await;
    let (status, set, page) = shell(&rig, "/", REMOTE, &[("cookie", cookie.as_str())]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!sets_owner_cookie(&set) && !page.contains(OWNER_TOKEN), "setup: this is a member's shell");
    let ui = ui_token_in(&page).expect("the member shell carries a bootstrap block");
    assert!(
        page.contains("window._AMUX_UI_TOKEN=\"\"") && ui.is_empty(),
        "a verified member's shell must carry an empty UI token, found {} chars",
        ui.len()
    );
    let accepted = accepted_from(&rig.state, &page, &cookie);
    assert!(accepted.is_empty(), "the member shell holds {} value(s) owner_ui_proof accepts", accepted.len());
}

/// `bootstrap_for` is documented as deciding "the same way as for the shell", so the
/// standalone page host must not hand a member the owner's UI token either.
#[tokio::test]
async fn exploit_member_standalone_document_carries_no_owner_ui_token() {
    let rig = rig();
    let cookie = join(&rig).await;
    let doc = probe(&rig, "/probe-doc", &[("cookie", cookie.as_str())]).await;
    assert!(doc.contains("window._AMUX_AUTH_TOKEN=\"\""), "setup: this is a member's document: {doc}");
    assert!(doc.contains("window._AMUX_UI_TOKEN=\"\""), "a member's document must carry an empty UI token");
    let accepted = accepted_from(&rig.state, &doc, &cookie);
    assert!(accepted.is_empty(), "the member document holds {} value(s) owner_ui_proof accepts", accepted.len());
}

// ---- rule 4, at owner_ui_proof (the email route is not reachable offline) ----

#[tokio::test]
async fn exploit_value_copied_from_member_page_is_no_proof_after_removal() {
    let rig = rig();
    let cookie = join(&rig).await;
    let (_, _, page) = shell(&rig, "/", REMOTE, &[("cookie", cookie.as_str())]).await;
    let copied = ui_token_in(&page).expect("the member shell carries a bootstrap block");
    remove(&rig, &cookie).await;
    let replay = [("cookie", cookie.as_str()), ("x-amux-ui-token", copied.as_str())];
    let with_cookie = probe(&rig, "/probe", &replay).await;
    assert!(with_cookie.contains("proof=false"), "a removed member replayed a copied value as owner proof: {with_cookie}");
    let bare = probe(&rig, "/probe", &[("x-amux-ui-token", copied.as_str())]).await;
    assert!(bare.contains("proof=false"), "a copied value with no cookie was taken as owner proof: {bare}");
    let accepted = accepted_from(&rig.state, &page, &cookie);
    assert!(accepted.is_empty(), "{} value(s) from the removed member's page still prove ownership", accepted.len());
}

#[tokio::test]
async fn control_owner_shell_still_carries_an_accepted_ui_token() {
    let rig = rig();
    let (status, _, page) = shell(&rig, "/", REMOTE, &[("authorization", BEARER)]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(OWNER_TOKEN), "setup: an explicit owner credential gets the owner shell");
    let ui = ui_token_in(&page).expect("the owner shell carries a bootstrap block");
    assert!(!ui.is_empty(), "the owner shell keeps a UI token");
    // The owner's own browser sends the value back with the credential it loaded the shell with.
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static(BEARER));
    headers.insert("x-amux-ui-token", HeaderValue::from_str(&ui).unwrap());
    assert!(owner_ui_proof(&rig.state, &headers), "the owner's own UI token must stay an accepted proof");
}

// ---- rule 5 and the no-proof side of rule 4 ----------------------------------

#[tokio::test]
async fn control_live_member_requests_still_pass_owner_ui_proof() {
    let rig = rig();
    let cookie = join(&rig).await;
    let live = probe(&rig, "/probe", &[("cookie", cookie.as_str())]).await;
    assert!(live.contains("proof=true verified=true"), "a live member's own request, no UI token: {live}");
    remove(&rig, &cookie).await;
    let gone = probe(&rig, "/probe", &[("cookie", cookie.as_str())]).await;
    assert!(gone.contains("proof=false verified=false"), "a removed member's cookie proves nothing: {gone}");
}

#[tokio::test]
async fn control_missing_forged_or_made_up_proof_is_no_proof() {
    let rig = rig();
    let forged = forged_cookie();
    let cases: [Vec<(&str, &str)>; 6] = [
        vec![],
        vec![("cookie", forged.as_str())],
        vec![("x-amux-ui-token", "")],
        vec![("x-amux-ui-token", "0123456789abcdef0123456789abcdef01234567")],
        vec![("cookie", forged.as_str()), ("x-amux-ui-token", "not-the-owner")],
        // The internal marker is stripped from the wire by the middleware.
        vec![("x-amux-local-member-verified", "1")],
    ];
    for headers in cases {
        let seen = probe(&rig, "/probe", &headers).await;
        assert!(seen.contains("proof=false verified=false"), "{headers:?} gave {seen}");
    }
}

// ---- rules 2 and 3, as far as they are reachable without a tailnet hook ------

#[tokio::test]
async fn control_live_member_cookie_keeps_the_member_session() {
    let rig = rig();
    let cookie = join(&rig).await;
    for peer in [TAILNET_RANGE, REMOTE] {
        let (status, set, page) = shell(&rig, "/", peer, &[("cookie", cookie.as_str())]).await;
        assert_eq!(status, StatusCode::OK, "{peer}");
        assert!(!sets_owner_cookie(&set), "{peer}: a live member must not be handed an owner cookie");
        assert!(
            page.contains("window._AMUX_AUTH_TOKEN=\"\"") && !page.contains(OWNER_TOKEN),
            "{peer}: a live member must not be handed the owner bearer"
        );
    }
}

#[tokio::test]
async fn control_forged_or_removed_cookie_from_unverified_peer_gets_no_owner_session() {
    let rig = rig();
    let removed = join(&rig).await;
    remove(&rig, &removed).await;
    let forged = forged_cookie();
    for peer in [REMOTE, TAILNET_RANGE] {
        for cookie in [forged.as_str(), removed.as_str()] {
            let (_, set, page) = shell(&rig, "/", peer, &[("cookie", cookie)]).await;
            assert!(!sets_owner_cookie(&set), "{peer}: a stale member cookie must not yield an owner session");
            assert!(!page.contains(OWNER_TOKEN), "{peer}: a stale member cookie must not yield the owner token");
            let accepted = accepted_from(&rig.state, &page, cookie);
            assert!(accepted.is_empty(), "{peer}: the page holds {} accepted owner proof value(s)", accepted.len());
        }
    }
}

/// Beside the gate's own test in org.rs: the sign-in step that the fixed
/// `serve_shell` must reach for a verified owner device does not itself refuse a browser
/// that still carries a forged or removed member cookie.
#[tokio::test]
async fn control_owner_sign_in_step_is_not_blocked_by_a_stale_member_cookie() {
    let rig = rig();
    let removed = join(&rig).await;
    remove(&rig, &removed).await;
    let forged = forged_cookie();
    for cookie in [forged.as_str(), removed.as_str()] {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        let direct = static_files::establish_owner_session(&rig.state, &headers, "tailnet").await;
        assert!(sets_owner_cookie(direct.headers()), "the owner sign-in step must set the owner cookie");
        let path = format!("/?_token={OWNER_TOKEN}");
        let (_, set, _) = shell(&rig, &path, TAILNET_RANGE, &[("cookie", cookie)]).await;
        assert!(sets_owner_cookie(&set), "an explicit owner token must sign in despite a stale member cookie");
    }
}
