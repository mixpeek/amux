//! The Mac app signs in through the person's own browser (owner, 2026-12-16:
//! a login inside the app's window has no password manager; "deep link back
//! to it rather than go to the browser").
//!
//! THE FLOW. The app opens `GET /desktop/handoff?state=&key=` in an
//! `ASWebAuthenticationSession`: the default browser's context, with its
//! password manager and its existing sign-ins. A sign-in proxy in front
//! (Cloudflare Access) signs the browser in on the way. This page asks the
//! person to confirm, and its form posts back here; the answer is a redirect
//! to `amux-handoff://done?state=&box=`, which the session hands to the app
//! that started it and to nothing else.
//!
//! WHAT THE APP GETS, and how it is kept. The box holds amux's owner session
//! cookie (never the owner token: the page gives the token to the shell as it
//! does for any signed-in browser) and, behind Cloudflare Access, the browser's
//! verified Access token, which the app stores as its own `CF_Authorization`
//! cookie so its windows and native calls pass Access. The box is sealed to a
//! one-time X25519 key the app made for this sign-in (ECDH, HKDF-SHA256 with
//! the state as salt, AES-256-GCM), so the redirect URL is useless to anyone
//! who sees it in a history or a log. It carries `exp` two minutes out.
//!
//! WHO MAY HAND OFF. Only a browser that is already the owner here: a valid
//! owner session cookie, or a Cloudflare Access sign-in that verifies and
//! names a listed owner (cf_access.rs, the same rule the shell uses). The
//! confirmation page refuses to be framed, and the POST must come from this
//! origin (Origin, and Sec-Fetch-Site when sent), so another site cannot make
//! a signed-in browser hand a session to a key of its choosing.
//!
//! Outside require_bearer on purpose: the browser arrives with a cookie or an
//! Access sign-in, never the bearer, and each handler checks for itself.

use axum::extract::{Form, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine as _;
use serde::Deserialize;

use super::static_files::{cf_access, has_owner_session};
use super::AppState;

pub const SCHEME: &str = "amux-handoff";
const INFO: &[u8] = b"amux-desktop-handoff-v1";
const TTL_S: i64 = 120;
const CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' amux-handoff:; frame-ancestors 'none'";

pub fn public_routes() -> Router<AppState> {
    Router::new().route("/desktop/handoff", get(confirm).post(complete))
}

#[derive(Deserialize)]
pub(crate) struct Params {
    #[serde(default)]
    state: String,
    #[serde(default)]
    key: String,
    /// The one-time ticket the confirmation page carried (POST only).
    #[serde(default)]
    ticket: String,
}

/// Hand-offs this server showed a confirmation page for and has not completed:
/// ticket -> (state, key, expiry). A box used to be replayable, and a POST
/// needed no page from this server, since nothing was kept (security review of
/// #559, finding 2). A ticket now works once, within TTL_S, only for the state
/// and key its page showed, and a state completes once.
#[derive(Default)]
struct Tickets {
    open: std::collections::HashMap<String, (String, String, i64)>,
    done: std::collections::HashMap<String, i64>,
}

fn tickets() -> &'static std::sync::Mutex<Tickets> {
    static T: std::sync::OnceLock<std::sync::Mutex<Tickets>> = std::sync::OnceLock::new();
    T.get_or_init(Default::default)
}

/// At most this many unanswered confirmation pages at once.
const OPEN_MAX: usize = 256;

fn issue_ticket(state: &str, key: &str, now: i64) -> Option<String> {
    let mut b = [0u8; 24];
    aws_lc_rs::rand::fill(&mut b).ok()?;
    let t = b64(&b);
    let mut g = tickets().lock().ok()?;
    g.open.retain(|_, v| v.2 > now);
    g.done.retain(|_, exp| *exp > now);
    if g.open.len() >= OPEN_MAX {
        return None;
    }
    g.open.insert(t.clone(), (state.to_string(), key.to_string(), now + TTL_S));
    Some(t)
}

/// Spend a ticket. Ok only when it was issued for exactly this state and key,
/// has not expired, and the state never completed. The ticket is gone either way.
fn redeem_ticket(ticket: &str, state: &str, key: &str, now: i64) -> Result<(), &'static str> {
    let mut g = tickets().lock().map_err(|_| "ticket_store")?;
    let Some((s, k, exp)) = g.open.remove(ticket) else { return Err("ticket_unknown") };
    if exp <= now {
        return Err("ticket_expired");
    }
    if s != state || k != key {
        return Err("ticket_mismatch");
    }
    if g.done.contains_key(state) {
        return Err("state_reused");
    }
    g.done.insert(state.to_string(), now + TTL_S);
    Ok(())
}

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// The app's random state: 16 to 128 URL-safe characters.
fn valid_state(s: &str) -> bool {
    (16..=128).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

/// The app's one-time X25519 public key, base64url.
fn parse_key(s: &str) -> Option<[u8; 32]> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s.trim()).ok()?.try_into().ok()
}

/// The code the page and the app both show, from the app's public key:
/// SHA-256, the first four bytes as a big-endian number, its last six digits,
/// as "123 456". Mirrors BrowserSignin.code in amux-handoff.swift. Another
/// program starting its own hand-off made its own key, so the page shows a
/// code the Amux app does not (security audit, 2026-12-16).
pub(crate) fn code(app_pub: &[u8; 32]) -> String {
    use sha2::Digest as _;
    let h = sha2::Sha256::digest(app_pub);
    let n = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) % 1_000_000;
    let s = format!("{n:06}");
    format!("{} {}", &s[..3], &s[3..])
}

/// Seal `plaintext` to the app's key. `eph` and `nonce` are fixed only by the
/// tests; the server draws both fresh. The box is `epk || nonce || ct || tag`.
pub(crate) fn seal(app_pub: &[u8; 32], state: &str, plaintext: &[u8], eph: Option<[u8; 32]>, nonce: Option<[u8; 12]>) -> Option<Vec<u8>> {
    use aws_lc_rs::{aead, agreement, hkdf};
    let private = match eph {
        Some(b) => agreement::PrivateKey::from_private_key(&agreement::X25519, &b).ok()?,
        None => agreement::PrivateKey::generate(&agreement::X25519).ok()?,
    };
    let epk = private.compute_public_key().ok()?;
    let peer = agreement::UnparsedPublicKey::new(&agreement::X25519, app_pub);
    let key_bytes = agreement::agree(&private, peer, aws_lc_rs::error::Unspecified, |shared| {
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, state.as_bytes()).extract(shared);
        let okm = prk.expand(&[INFO], &aead::AES_256_GCM)?;
        let mut k = [0u8; 32];
        okm.fill(&mut k)?;
        Ok(k)
    })
    .ok()?;
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, &key_bytes).ok()?);
    let n = match nonce {
        Some(n) => n,
        None => {
            let mut n = [0u8; 12];
            aws_lc_rs::rand::fill(&mut n).ok()?;
            n
        }
    };
    let mut buf = plaintext.to_vec();
    key.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(n), aead::Aad::from(INFO), &mut buf).ok()?;
    let mut out = epk.as_ref().to_vec();
    out.extend_from_slice(&n);
    out.extend_from_slice(&buf);
    Some(out)
}

/// Whether this browser is the owner, and the Access token to pass on (only
/// one that verified). `None` is not signed in as the owner.
async fn owner(state: &AppState, headers: &HeaderMap) -> Option<(&'static str, Option<String>)> {
    state.auth_token.as_ref()?;
    let raw = headers.get(cf_access::ASSERTION_HEADER).and_then(|v| v.to_str().ok()).map(str::trim).filter(|t| !t.is_empty());
    let cf = match raw {
        Some(t) => cf_access::verified(headers).await.map(|_| t.to_string()),
        None => None,
    };
    if has_owner_session(state, headers) {
        return Some(("owner_session", cf));
    }
    cf.map(|t| ("cf_access", Some(t)))
}

fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>{title}</title><style>body{{font:16px system-ui;max-width:28rem;margin:4rem auto;padding:0 1rem;color:#222}}\
         button{{font:inherit;padding:.6rem 1.2rem;border-radius:.5rem;border:0;background:#2563eb;color:#fff;cursor:pointer}}</style>\
         <h1 style=\"font-size:1.3rem\">{title}</h1>{body}"
    );
    let mut r = (status, html).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    // form-action names the app's scheme too: Chrome holds the form's 303 to
    // amux-handoff:// to form-action, so 'self' alone dropped the hand-off
    // silently (owner, 2026-12-16 08:53, Chrome 157: "it doesn't do anything").
    h.insert("content-security-policy", HeaderValue::from_static(CSP));
    r
}

fn refused(status: StatusCode, reason: &'static str, title: &str, body: &str) -> Response {
    tracing::warn!(target: "amux::auth", verdict = "desktop_handoff_refused", reason, measured = true, n_considered = 1,
        "the Mac app's browser sign-in was refused");
    page(status, title, body)
}

fn checked(p: &Params) -> Result<[u8; 32], Box<Response>> {
    let bad = |reason| Box::new(refused(StatusCode::BAD_REQUEST, reason, "This sign-in link is incomplete", "<p>Start the sign-in again from the Amux app.</p>"));
    if !valid_state(&p.state) {
        return Err(bad("bad_state"));
    }
    parse_key(&p.key).ok_or_else(|| bad("bad_key"))
}

fn not_signed_in() -> Response {
    refused(StatusCode::UNAUTHORIZED, "not_owner", "Sign in to amux in this browser first",
        "<p>This browser is not signed in to amux as its owner. Open <a href=\"/\">amux</a> here, sign in, then start the sign-in again from the Amux app.</p>")
}

async fn confirm(State(state): State<AppState>, headers: HeaderMap, Query(p): Query<Params>) -> Response {
    let key = match checked(&p) {
        Ok(k) => k,
        Err(r) => return *r,
    };
    if owner(&state, &headers).await.is_none() {
        return not_signed_in();
    }
    let esc = |s: &str| s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;");
    let Some(ticket) = issue_ticket(&p.state, &p.key, chrono::Utc::now().timestamp()) else {
        return refused(StatusCode::TOO_MANY_REQUESTS, "tickets_full", "Too many sign-ins are waiting",
            "<p>Wait two minutes, then start the sign-in again from the Amux app.</p>");
    };
    page(StatusCode::OK, "Sign in to the Amux app?",
        // No autofocus: a stray Enter must not confirm (security audit).
        &format!("<p>An app on this Mac asked to sign in to amux as you, using this browser's sign-in.</p>\
                  <p>Continue only if the Amux app shows this code:</p>\
                  <p style=\"font:600 1.8rem ui-monospace,monospace;letter-spacing:2px\">{}</p>\
                  <form method=post action=\"/desktop/handoff\"><input type=hidden name=state value=\"{}\">\
                  <input type=hidden name=key value=\"{}\"><input type=hidden name=ticket value=\"{}\"><button type=submit>The code matches: sign in to the Amux app</button></form>\
                  <p style=\"color:#666;font-size:.9rem\">If the code differs, or you did not just ask the app to sign in, close this page.</p>",
                 code(&key), esc(&p.state), esc(&p.key), esc(&ticket)))
}

/// The POST came from this origin: `Origin` is `https://<this host>` (plain
/// http only for this machine's own name, where amux may run without TLS),
/// and `Sec-Fetch-Site`, when the browser sends it, says same-origin. The
/// scheme used to be ignored, so `http://<host>` passed (security audit).
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()).map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    let Some((scheme, rest)) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).and_then(|o| o.split_once("://")) else {
        return false;
    };
    let name = host.rsplit_once(':').map_or(host.as_str(), |(n, port)| if port.bytes().all(|b| b.is_ascii_digit()) { n } else { host.as_str() });
    let local = matches!(name, "localhost" | "127.0.0.1" | "[::1]");
    let scheme_ok = scheme.eq_ignore_ascii_case("https") || (local && scheme.eq_ignore_ascii_case("http"));
    let site_ok = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()).is_none_or(|s| s == "same-origin");
    scheme_ok && rest.trim_end_matches('/').eq_ignore_ascii_case(&host) && site_ok
}

async fn complete(State(state): State<AppState>, headers: HeaderMap, Form(p): Form<Params>) -> Response {
    let key = match checked(&p) {
        Ok(k) => k,
        Err(r) => return *r,
    };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN, "cross_origin", "This sign-in did not come from amux",
            "<p>Start the sign-in again from the Amux app.</p>");
    }
    let Some((via, cf)) = owner(&state, &headers).await else {
        return not_signed_in();
    };
    if let Err(reason) = redeem_ticket(&p.ticket, &p.state, &p.key, chrono::Utc::now().timestamp()) {
        return refused(StatusCode::FORBIDDEN, reason, "This sign-in was already used or has expired",
            "<p>Start the sign-in again from the Amux app.</p>");
    }
    let max_age = cf_access::expires_in(&headers).map_or(super::owner_sessions::MAX_AGE_S, |s| s.min(super::owner_sessions::MAX_AGE_S));
    let Some(session) = super::owner_sessions::issue(&state, &headers, "desktop_handoff", max_age).await else {
        return not_signed_in();
    };
    let payload = serde_json::json!({
        "v": 1,
        "state": p.state,
        "exp": chrono::Utc::now().timestamp() + TTL_S,
        "owner_session": session,
        "cf_authorization": cf,
    });
    let Some(sealed) = seal(&key, &p.state, payload.to_string().as_bytes(), None, None) else {
        return refused(StatusCode::INTERNAL_SERVER_ERROR, "seal_failed", "The sign-in could not be completed", "<p>Try again from the Amux app.</p>");
    };
    tracing::info!(target: "amux::auth", verdict = "desktop_handoff_issued", via, cf_access = cf.is_some(), measured = true, n_considered = 1,
        "the Mac app's browser sign-in was handed back to the app");
    let to = format!("{SCHEME}://done?state={}&box={}", p.state, b64(&sealed));
    let Ok(location) = HeaderValue::from_str(&to) else {
        return refused(StatusCode::INTERNAL_SERVER_ERROR, "bad_location", "The sign-in could not be completed", "<p>Try again from the Amux app.</p>");
    };
    let mut r = StatusCode::SEE_OTHER.into_response();
    r.headers_mut().insert(header::LOCATION, location);
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Open a box as the app does (amux-handoff.swift): the test's mirror of
    /// CryptoKit's X25519 + HKDF + AES-GCM.
    pub(crate) fn open(app_priv: &[u8; 32], state: &str, sealed: &[u8]) -> Option<Vec<u8>> {
        use aws_lc_rs::{aead, agreement, hkdf};
        let (epk, rest) = sealed.split_at(32);
        let (n, ct) = rest.split_at(12);
        let private = agreement::PrivateKey::from_private_key(&agreement::X25519, app_priv).ok()?;
        let k = agreement::agree(&private, agreement::UnparsedPublicKey::new(&agreement::X25519, epk), aws_lc_rs::error::Unspecified, |s| {
            let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, state.as_bytes()).extract(s);
            let okm = prk.expand(&[INFO], &aead::AES_256_GCM)?;
            let mut k = [0u8; 32];
            okm.fill(&mut k)?;
            Ok(k)
        }).ok()?;
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, &k).ok()?);
        let mut buf = ct.to_vec();
        let out = key.open_in_place(aead::Nonce::try_assume_unique_for_key(n).ok()?, aead::Aad::from(INFO), &mut buf).ok()?;
        Some(out.to_vec())
    }

    pub(crate) fn public_of(private: &[u8; 32]) -> [u8; 32] {
        use aws_lc_rs::agreement;
        let k = agreement::PrivateKey::from_private_key(&agreement::X25519, private).unwrap();
        k.compute_public_key().unwrap().as_ref().try_into().unwrap()
    }

    #[test]
    fn a_sealed_box_opens_only_with_the_apps_key_and_state() {
        let app = [7u8; 32];
        let state = "state-0123456789abcdef";
        let sealed = seal(&public_of(&app), state, b"{\"owner_session\":\"x\"}", None, None).unwrap();
        assert_eq!(open(&app, state, &sealed).as_deref(), Some(&b"{\"owner_session\":\"x\"}"[..]));
        assert!(open(&[8u8; 32], state, &sealed).is_none(), "another key cannot open it");
        assert!(open(&app, "state-other-0123456789", &sealed).is_none(), "the state is bound in");
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(open(&app, state, &tampered).is_none(), "a changed byte is refused");
        let again = seal(&public_of(&app), state, b"{\"owner_session\":\"x\"}", None, None).unwrap();
        assert_ne!(sealed, again, "a fresh ephemeral key and nonce each time");
    }

    fn app_state(token: Option<&str>) -> AppState {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        std::mem::forget(dir);
        AppState {
            store,
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: token.map(String::from),
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    /// The routes as a browser reaches them through a tunnel: GET the
    /// confirmation, POST it back, follow the redirect to the app.
    #[tokio::test]
    async fn only_the_owner_browser_hands_a_session_to_the_apps_key() {
        use super::cf_access::tests as cf;
        use tower::ServiceExt;
        cf_access::install_for_test(cf::cfg("owner@example.com"), cf::keys("k1"));
        let st = app_state(Some("tok123"));
        let session = crate::api::owner_sessions::issue(&st, &HeaderMap::new(), "bearer", 600).await.unwrap();
        let app = public_routes().with_state(st.clone());
        // The app gets a session of its own (#558): live, and not the browser's,
        // so signing one out leaves the other.
        let own_live_session = |v: &serde_json::Value| {
            let got = v["owner_session"].as_str().expect("a session is handed over").to_string();
            assert_ne!(got, session, "the browser's session is not shared");
            let mut h = HeaderMap::new();
            h.insert(header::COOKIE, format!("__Host-amux_owner={got}").parse().unwrap());
            assert!(has_owner_session(&st, &h), "the handed-over session works");
        };
        let app_priv = [42u8; 32];
        let state = "st-0123456789abcdef";
        let key = b64(&public_of(&app_priv));
        let ask = |method: &str, extra: Vec<(&'static str, String)>, q: String| {
            let app = app.clone();
            let method = method.to_string();
            async move {
                let mut b = axum::http::Request::builder().method(method.as_str()).header("host", "amux.example.com")
                    .header("cf-connecting-ip", "203.0.113.7");
                let body = if method == "POST" {
                    b = b.uri("/desktop/handoff").header("content-type", "application/x-www-form-urlencoded");
                    axum::body::Body::from(q)
                } else {
                    b = b.uri(format!("/desktop/handoff?{q}"));
                    axum::body::Body::empty()
                };
                for (k, v) in extra {
                    b = b.header(k, v);
                }
                let r = app.oneshot(b.body(body).unwrap()).await.unwrap();
                let loc = r.headers().get(header::LOCATION).map(|v| v.to_str().unwrap().to_string());
                let status = r.status();
                let text = String::from_utf8_lossy(&axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).into_owned();
                (status, loc, text)
            }
        };
        let q = format!("state={state}&key={key}");
        let cookie = ("cookie", format!("__Host-amux_owner={session}"));
        let origin = ("origin", "https://amux.example.com".to_string());
        let opened_for = |st: &str, loc: &str| -> serde_json::Value {
            let rest = loc.strip_prefix(&format!("{SCHEME}://done?state={st}&box=")).expect(loc);
            let sealed = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(rest).unwrap();
            serde_json::from_slice(&open(&app_priv, st, &sealed).expect("the app's key opens it")).unwrap()
        };
        let opened = |loc: &str| opened_for(state, loc);
        let ticket_in = |page: &str| -> String {
            let at = page.find("name=ticket value=\"").expect("the page carries a ticket") + "name=ticket value=\"".len();
            page[at..].split('"').next().unwrap().to_string()
        };

        // Not signed in: no confirmation and no hand-off.
        assert_eq!(ask("GET", vec![], q.clone()).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(ask("POST", vec![origin.clone()], q.clone()).await.0, StatusCode::UNAUTHORIZED);
        // A malformed request is refused before anything else.
        assert_eq!(ask("GET", vec![cookie.clone()], format!("state={state}&key=short")).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(ask("GET", vec![cookie.clone()], format!("state=x&key={key}")).await.0, StatusCode::BAD_REQUEST);

        // The owner's browser: a confirmation that cannot be framed, then the hand-off.
        let csp = app.clone().oneshot(axum::http::Request::builder().uri(format!("/desktop/handoff?{q}")).header("host", "amux.example.com")
            .header("cookie", cookie.1.clone()).body(axum::body::Body::empty()).unwrap()).await.unwrap()
            .headers().get("content-security-policy").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        let form_action = csp.split(';').map(str::trim).find(|d| d.starts_with("form-action")).unwrap_or_default().to_string();
        assert!(form_action.split_whitespace().any(|s| s == format!("{SCHEME}:")),
            "the form's redirect to the app is allowed, or Chrome drops it: {csp}");
        let (s, _, page) = ask("GET", vec![cookie.clone()], q.clone()).await;
        assert_eq!(s, StatusCode::OK);
        assert!(page.contains("sign in to the Amux app") && page.contains(state), "{page}");
        assert!(page.contains(&code(&public_of(&app_priv))), "the page shows the app's code");
        assert!(!page.contains("autofocus"), "no button that takes a stray Enter");
        // The POST needs the ticket that page carried.
        assert_eq!(ask("POST", vec![cookie.clone(), origin.clone()], q.clone()).await.0, StatusCode::FORBIDDEN, "no ticket");
        let ticket = ticket_in(&page);
        let (s, loc, _) = ask("POST", vec![cookie.clone(), origin.clone()], format!("{q}&ticket={ticket}")).await;
        assert_eq!(s, StatusCode::SEE_OTHER);
        // A ticket works once, and a completed state never completes again.
        assert_eq!(ask("POST", vec![cookie.clone(), origin.clone()], format!("{q}&ticket={ticket}")).await.0, StatusCode::FORBIDDEN, "replayed ticket");
        let (_, _, again) = ask("GET", vec![cookie.clone()], q.clone()).await;
        assert_eq!(ask("POST", vec![cookie.clone(), origin.clone()], format!("{q}&ticket={}", ticket_in(&again))).await.0,
            StatusCode::FORBIDDEN, "a state hands off once");
        // A ticket is bound to the key its page showed.
        let other_key = b64(&public_of(&[9u8; 32]));
        let (_, _, p2) = ask("GET", vec![cookie.clone()], format!("state=st-second-0123456789&key={key}")).await;
        assert_eq!(ask("POST", vec![cookie.clone(), origin.clone()], format!("state=st-second-0123456789&key={other_key}&ticket={}", ticket_in(&p2))).await.0,
            StatusCode::FORBIDDEN, "a ticket for one key cannot hand off to another");
        let v = opened(&loc.unwrap());
        own_live_session(&v);
        assert_eq!(v["state"], state);
        assert!(v["cf_authorization"].is_null(), "no Access sign-in, nothing to pass on");
        assert!(v["exp"].as_i64().unwrap() > chrono::Utc::now().timestamp());
        assert!(!v.to_string().contains("tok123"), "the owner token itself is never handed out");

        // Another site cannot make the owner's browser hand off to its key.
        assert_eq!(ask("POST", vec![cookie.clone(), ("origin", "https://evil.example".into())], q.clone()).await.0, StatusCode::FORBIDDEN);
        assert_eq!(ask("POST", vec![cookie.clone()], q.clone()).await.0, StatusCode::FORBIDDEN, "no Origin");

        // Through Cloudflare Access with no amux cookie yet: the verified Access
        // token is passed on so the app's own requests pass Access too.
        let good = cf::token("k1", cf::claims(cf::ISS, "aud-tag", "owner@example.com", 600));
        let st3 = "st-access-0123456789";
        let q3 = format!("state={st3}&key={key}");
        let (_, _, p3) = ask("GET", vec![("cf-access-jwt-assertion", good.clone())], q3.clone()).await;
        let (s, loc, _) = ask("POST", vec![origin.clone(), ("cf-access-jwt-assertion", good.clone())], format!("{q3}&ticket={}", ticket_in(&p3))).await;
        assert_eq!(s, StatusCode::SEE_OTHER);
        let v = opened_for(st3, &loc.unwrap());
        assert_eq!(v["cf_authorization"], good.as_str());
        own_live_session(&v);
        // An Access sign-in that is not the owner, or not Access's, gets nothing.
        let stranger = cf::token("k1", cf::claims(cf::ISS, "aud-tag", "someone@example.com", 600));
        assert_eq!(ask("POST", vec![origin.clone(), ("cf-access-jwt-assertion", stranger)], q.clone()).await.0, StatusCode::UNAUTHORIZED);
        let forged = cf::token("other-kid", cf::claims(cf::ISS, "aud-tag", "owner@example.com", 600));
        assert_eq!(ask("POST", vec![origin.clone(), ("cf-access-jwt-assertion", forged.clone())], q.clone()).await.0, StatusCode::UNAUTHORIZED);
        // With the cookie, a forged Access header is not passed on.
        let st4 = "st-forged-0123456789";
        let q4 = format!("state={st4}&key={key}");
        let (_, _, p4) = ask("GET", vec![cookie.clone()], q4.clone()).await;
        let (_, loc, _) = ask("POST", vec![cookie.clone(), origin.clone(), ("cf-access-jwt-assertion", forged)], format!("{q4}&ticket={}", ticket_in(&p4))).await;
        assert!(opened_for(st4, &loc.unwrap())["cf_authorization"].is_null());
    }

    /// The vector desktop/test/handoff-test.swift opens with CryptoKit: both
    /// sides pin the same bytes, so a change to either side's KDF, AAD or
    /// layout fails a test on that side.
    pub(crate) const VECTOR_STATE: &str = "vector-state-0123456789";
    pub(crate) const VECTOR_PLAIN: &str = r#"{"v":1,"state":"vector-state-0123456789","exp":4102444800,"owner_session":"abc123","cf_authorization":"h.p.s"}"#;
    pub(crate) const VECTOR_BOX: &str = "zo060cy2M-x7cMF4FKXHbs0CloUFDTRHRboFhw5YfVkDAwMDAwMDAwMDAwOADxbHAVjbjsm7nki8VEfmkEpzjGRvQ53MSkd0pkAngP5TfVyz-mYygfVCEiZx8F_2YxtMxoSWqj1cvT_BMdz0ZggW45_A8tUGTlslbZn7oImlx8ty14jVX2FdKPdsPa-S7MVDgj8q2vZEhgZpjdaEbWuF6hcRy9Mptd8MQ7A";

    #[test]
    fn the_cross_language_vector_is_what_the_server_seals() {
        let sealed = seal(&public_of(&[1u8; 32]), VECTOR_STATE, VECTOR_PLAIN.as_bytes(), Some([2u8; 32]), Some([3u8; 12])).unwrap();
        assert_eq!(b64(&sealed), VECTOR_BOX, "update desktop/test/handoff-test.swift with the same bytes");
    }

    /// The code both sides show, pinned: desktop/test/handoff-test.swift
    /// checks BrowserSignin.code gives the same for the same key.
    #[test]
    fn the_confirmation_code_matches_the_apps() {
        assert_eq!(code(&public_of(&[1u8; 32])), "837 880");
        assert_ne!(code(&public_of(&[2u8; 32])), code(&public_of(&[1u8; 32])), "another key, another code");
    }

    #[test]
    fn the_state_and_key_are_checked() {
        assert!(valid_state("abcdefghijklmnop"));
        assert!(!valid_state("short"));
        assert!(!valid_state("has space in it ok"));
        assert!(!valid_state(&"a".repeat(129)));
        assert!(parse_key(&b64(&[1u8; 32])).is_some());
        assert!(parse_key(&b64(&[1u8; 31])).is_none());
        assert!(parse_key("not base64 !").is_none());
    }

    #[test]
    fn only_a_same_origin_post_completes() {
        let h = |pairs: &[(&str, &str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.insert(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
            }
            m
        };
        assert!(same_origin(&h(&[("host", "amux.example.com"), ("origin", "https://amux.example.com")])));
        assert!(same_origin(&h(&[("host", "amux.example.com"), ("origin", "https://amux.example.com"), ("sec-fetch-site", "same-origin")])));
        assert!(!same_origin(&h(&[("host", "amux.example.com"), ("origin", "https://evil.example")])));
        assert!(!same_origin(&h(&[("host", "amux.example.com")])), "no Origin, no hand-off");
        assert!(!same_origin(&h(&[("host", "amux.example.com"), ("origin", "https://amux.example.com"), ("sec-fetch-site", "cross-site")])));
        assert!(!same_origin(&h(&[("host", "amux.example.com"), ("origin", "null")])));
        assert!(!same_origin(&h(&[("host", "amux.example.com"), ("origin", "http://amux.example.com")])), "plain http is another origin");
        assert!(same_origin(&h(&[("host", "localhost:8824"), ("origin", "http://localhost:8824")])), "this machine without TLS");
        assert!(!same_origin(&h(&[("host", "localhost:8824"), ("origin", "http://localhost:9999")])));
    }
}
