//! Embedded dashboard serving (RR-0021 + Phase 8 bootstrap injection).
//!
//! Files come from amux-dashboard's `static/` at compile time. index.html
//! gets its AMUX-BOOTSTRAP block substituted at serve time — the same
//! values the Python server injects (amux-server.py:65679). The owner's bearer
//! is injected only for a browser on this machine or a request that explicitly
//! presents it. A remote browser carrying a verified local-member cookie gets
//! the shell WITHOUT that bearer and continues through its revocable cookie.

use super::AppState;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Router};
use sha2::Digest;
use std::net::{IpAddr, SocketAddr};

pub(crate) const OWNER_COOKIE: &str = "__Host-amux_owner";

/// The public iCal URL the dashboard's Subscribe button shows.
///
/// This read `AMUX_S3_ICAL_URL` — A VARIABLE NOTHING SETS. The documented and
/// actually-configured spelling is `AMUX_S3_BUCKET` + `AMUX_S3_KEY`
/// (+ `AMUX_S3_REGION`), which is what CLAUDE.md tells operators to put in
/// server.env and what the feed uploader already uses. So the button rendered
/// an empty string on a machine with the feed fully configured and working, and
/// there was no way to subscribe Apple Calendar from the dashboard at all
/// (AMUX-2772).
///
/// An explicit `AMUX_S3_ICAL_URL` still wins, so an operator who publishes the
/// feed somewhere other than S3 is not overridden. Otherwise it is composed from
/// the vars that exist.
///
/// The composed value is a SECRET-BEARING URL: the key is a random token and the
/// bucket denies listing, so the token IS the access control. It is injected
/// into a localhost, auth-gated page — the same place it has always been shown —
/// and must never be logged, committed, or written to a board card.
fn ical_subscribe_url() -> String {
    if let Ok(u) = std::env::var("AMUX_S3_ICAL_URL") {
        if !u.trim().is_empty() {
            return u.trim().to_string();
        }
    }
    let bucket = std::env::var("AMUX_S3_BUCKET").unwrap_or_default();
    let key = std::env::var("AMUX_S3_KEY").unwrap_or_default();
    if bucket.trim().is_empty() || key.trim().is_empty() {
        return String::new(); // not configured: an honest empty, not a broken URL
    }
    let region = std::env::var("AMUX_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
    format!(
        "https://{}.s3.{}.amazonaws.com/{}",
        bucket.trim(),
        region.trim(),
        key.trim().trim_start_matches('/')
    )
}

/// The SPA catch-all. **This `/{*path}` route out-competes a NESTED router's
/// `.fallback()` in the full app composition** — a lesson that cost two live
/// incidents and is recorded here, at the catch-all itself, because it stays
/// true for anything mounted alongside it.
///
/// A nested router that handles its unmatched paths via `.fallback()` will
/// silently serve index.html instead: that is how the SPA's group picker broke
/// (AMUX-2594) and how an auth probe was misled into reporting an
/// unauthenticated 200 on /api/fs. Any router that must answer arbitrary
/// sub-paths needs EXPLICIT `/` + `/{*rest}` routes, not a fallback.
///
/// (Carried over from py_proxy's passthrough router, whose forwarder was
/// deleted in AMUX-2906 — the code went, the hazard did not.)
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", axum::routing::get(index))
        // `any`, not `get` (AF-61). GET-only meant a POST/PATCH/DELETE to an
        // UNKNOWN /api/* path never reached the JSON-404 below — axum's method
        // router answered a bare 405 with an EMPTY body first. Measured
        // 2026-08-15: 9 rows of `POST /api/board/{id}/backlog`, a route that has
        // never existed, from two lanes; each got 405 and nothing to act on,
        // while the equivalent GET answers `{"error": "not found"}`.
        // `serve_path` still refuses to hand the SPA shell to a non-GET.
        // Public links (public_links.rs): anyone with the link, no sign-in.
        .route("/pub/{id}", axum::routing::any(public_links::serve_routed))
        // `{*rest}` never matches an empty tail, so the app's root needs its own
        // route or it falls through to the dashboard shell.
        .route("/pub/{id}/", axum::routing::any(public_links::serve_routed))
        .route("/pub/{id}/{*rest}", axum::routing::any(public_links::serve_routed))
        // A Craft app's browser build used to be served here, where its code could
        // act as the signed-in person. It is on the apps origin now (api/tools.rs);
        // a page still open from before is told so rather than given the dashboard.
        .route("/tools/{*rest}", axum::routing::any(|| async {
            (StatusCode::GONE, "Craft apps moved to their own address. Reload amux.")
        }))
        .route("/{*path}", axum::routing::any(serve_path))
}

/// The retired port this request arrived on, if it did. Inserted by the legacy
/// listener's own middleware, so it is `Some` only when the request physically
/// came in on that socket — never from a client-supplied `Host` header, which
/// would let any client trigger the migration prompt against the real origin.
type Legacy = Option<axum::Extension<crate::legacy_port::OnLegacyListener>>;
type Peer = Option<Extension<ConnectInfo<SocketAddr>>>;

fn legacy_port_of(l: Legacy) -> Option<u16> {
    l.map(|axum::Extension(crate::legacy_port::OnLegacyListener(p))| p)
}

fn peer_ip(peer: Peer) -> Option<IpAddr> {
    peer.map(|Extension(ConnectInfo(addr))| addr.ip())
}

async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    peer: Peer,
    legacy: Legacy,
) -> Response {
    // The owner's own address, so workers link to it (public_links.rs). Only an
    // owner's request: a stranger's Host header must not steer workers' links.
    if state.auth_token.is_none() || has_owner_session(&state, &headers) {
        public_links::learn_public_url(&crate::config::amux_home(), &headers);
    }
    serve_shell(
        &state,
        legacy_port_of(legacy),
        &headers,
        &uri,
        peer_ip(peer),
    )
    .await
}

async fn serve_path(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: axum::http::Method,
    uri: Uri,
    peer: Peer,
    legacy: Legacy,
) -> Response {
    let path = uri.path().trim_start_matches('/');
    // UNKNOWN /api/* paths reach this catch-all (the API router only claims
    // registered routes) and must answer the Python server's JSON 404 — not
    // the SPA shell. Serving 200 text/html here made a probe conclude
    // "GET /api/fs?path=/tmp returns 200 with NO token": the "endpoint" was
    // this fallback handing back index.html (ethos rule 4 — the instrument
    // could not express "no such route").
    if path.starts_with("api/") {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json")],
            "{\"error\": \"not found\"}",
        )
            .into_response();
    }
    // The public-link namespace is never the dashboard shell. The routes above
    // claim every canonical `/pub/{id}...`, so whatever reaches this fallback
    // with that prefix (bare `/pub` or `/pub/`, or a case variant such as
    // `/PUB/` or `/Pub/x` that a case-insensitive proxy rule lets through)
    // is not a link. Serving the shell there put the dashboard, and on a
    // tunnelled host the owner bearer, behind a path the owner had opened
    // to anyone.
    let lower = path.to_ascii_lowercase();
    if lower == "pub" || lower.starts_with("pub/") {
        return public_links::not_found();
    }
    // Non-API, non-GET: 405 as before. The SPA shell is a GET-only artifact and
    // handing it back for a POST would be worse than the bare 405 this replaces
    // — the whole point of the JSON 404 above is that a caller can tell "no such
    // route" from "here is a page".
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if matches!(path, "business" | "business/" | "business/index.html") {
        return serve_shell(
            &state,
            legacy_port_of(legacy),
            &headers,
            &uri,
            peer_ip(peer),
        )
        .await;
    }
    // `asset`, not the raw embed: app.js and sw.js carry the
    // `__AMUX_ASSET_VER__` placeholder, and the served bytes must hold the real
    // content hash so the SW cache name moves on every deploy and the SSE
    // ping's version (sse.rs) matches what this page will compare it with.
    // Revalidate every dashboard file against the dashboard's content hash.
    // These URLs carry no version, so a long max-age would pin stale code;
    // with no validator at all, every load without the service worker sent
    // app.js again in full (1MB gzipped, recompressed per request). The hash
    // covers all of static/, so any change moves every file's ETag.
    let etag = format!("\"d-{}\"", amux_dashboard::asset_version());
    let cache = cache_control_for(uri.query());
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag));
    if fresh && amux_dashboard::asset(path).is_some() {
        return (
            StatusCode::NOT_MODIFIED,
            [(header::ETAG, etag), (header::CACHE_CONTROL, cache.to_string())],
        )
            .into_response();
    }
    match amux_dashboard::asset(path) {
        Some(content) => {
            let mime = mime_for(path);
            // Compressed once per deploy, not per request: app.js is ~6 MB and
            // gzipping it took ~55 ms of every cold page load, once for each
            // of the Mac app's tabs. CompressionLayer leaves a response that
            // already names its encoding alone.
            let encoding = if accepts(&headers, "br") {
                Encoding::Brotli
            } else if accepts(&headers, "gzip") {
                Encoding::Gzip
            } else {
                Encoding::Plain
            };
            let name = path.to_string();
            // Off the async threads: the first answer after a deploy parses and
            // compresses megabytes. Every later one is a lookup.
            let made = tokio::task::spawn_blocking(move || encoded(&name, content, encoding)).await;
            let mut resp = match made {
                Ok((bytes, Some(name))) => (
                    [
                        (header::CONTENT_TYPE, mime),
                        (header::CONTENT_ENCODING, name),
                        (header::VARY, "accept-encoding"),
                    ],
                    bytes,
                )
                    .into_response(),
                Ok((bytes, None)) => ([(header::CONTENT_TYPE, mime)], bytes).into_response(),
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{path} could not be prepared: {e}\n")).into_response(),
            };
            if let Ok(v) = HeaderValue::from_str(&etag) {
                resp.headers_mut().insert(header::ETAG, v);
            }
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
            resp
        }
        // A missing FILE is a 404. Serving the shell there let a link to
        // /x/a.css put the owner's shell, bearer included, under a name a
        // caching proxy stores as a stylesheet (mixpeek-security, 2026-12-18).
        None if path.rsplit('/').next().is_some_and(|last| last.contains('.')) => {
            tracing::info!(target: "amux::auth", measured = true, n_considered = 1, verdict = "shell_refused_for_file_path",
                "a missing file path was answered 404, not with the dashboard shell");
            (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")], "not found\n").into_response()
        }
        // SPA fallback: unknown NON-API paths get the shell so client routing
        // works offline-first.
        None => {
            serve_shell(
                &state,
                legacy_port_of(legacy),
                &headers,
                &uri,
                peer_ip(peer),
            )
            .await
        }
    }
}

// Every `cookie` field, not the first: over HTTP/2 a browser may send each
// cookie as its own field (RFC 7540 8.1.2.5), and reading only the first
// missed the owner cookie whenever another cookie came ahead of it.
pub(crate) fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .find_map(|part| {
            let (cookie_name, value) = part.trim().split_once('=')?;
            (cookie_name == name && !value.is_empty()).then_some(value)
        })
}

pub(crate) fn has_owner_session(state: &AppState, headers: &HeaderMap) -> bool {
    super::owner_sessions::current(state, headers).is_some()
}

// A cookie proves access to the bootstrap, not to API mutations. Keep that
// distinction in diagnostics without recording the cookie or the owner token.
pub(crate) fn owner_session_status(state: &AppState, headers: &HeaderMap) -> &'static str {
    if has_owner_session(state, headers) {
        "valid"
    } else if cookie_value(headers, OWNER_COOKIE).is_some() {
        "invalid"
    } else {
        "missing"
    }
}

pub(crate) async fn establish_owner_session(state: &AppState, headers: &HeaderMap, via: &'static str) -> Response {
    let Some(value) = super::owner_sessions::issue(state, headers, via, super::owner_sessions::MAX_AGE_S).await else {
        return Redirect::to("/").into_response();
    };
    let cookie =
        format!("{OWNER_COOKIE}={value}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=2592000");
    // Redirect to /api/_clear_sw, which is outside the SW's intercept scope
    // (the SW passes through all /api/* paths). That page unregisters the
    // stale SW, clears caches, then redirects to /. Without this, an old SW
    // serves a cached HTML shell that predates the cookie and the auth token
    // is missing (iOS "connecting forever" bug).
    let mut response = Redirect::to("/api/_clear_sw").into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("hex owner-session cookie is a valid header"),
    );
    tracing::info!(
        target: "amux::local_invite",
        verdict = "owner_session_established",
        "verified owner access was exchanged for an HttpOnly session"
    );
    response
}

/// Tiny HTML page that unregisters service workers and clears caches,
/// then redirects to /. Served at /api/_clear_sw so the old SW (which
/// passes through /api/* paths) cannot intercept it.
pub async fn clear_sw_landing() -> Response {
    // EVERY STEP IS BOUNDED AND THE PAGE ALWAYS LEAVES (AMUX-5385).
    //
    // The owner's iPhone app sat on a black screen with its load bar on
    // 2026-09-30: the owner-session exchange redirected it here at 08:29:16,
    // and it made no further request. This page used to `await`
    // serviceWorker.getRegistrations() and caches.keys() unbounded, then
    // navigate. Inside an app's WKWebView with an older build's stored state,
    // either can fail to settle, and the page had no other exit. It also
    // painted nothing that reads on a dark app, so a hang was a black void.
    //
    // Now: each step races a timeout, a backstop navigates regardless, a
    // per-tab counter stops a redirect loop after three passes with a visible
    // Try again, and every pass reports which step finished, timed out or
    // failed (client-debug kind=clear-sw), so the next failure names itself.
    // `/?_fresh=1` is fetched from the network even if a service worker
    // survives (sw.js passes it through).
    const PAGE: &str = r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<meta name="color-scheme" content="dark light"><title>amux</title>
<style>body{font-family:system-ui,sans-serif;text-align:center;margin:38vh 16px 0;background:#0d1117;color:#c9d1d9}a{color:#58a6ff}</style>
</head><body><p id="m">Refreshing&hellip;</p>
<noscript><p><a href="/?_fresh=1">Continue</a></p></noscript>
<script>
(function () {
  var t0 = Date.now(), steps = [], left = false;
  function beacon(verdict) {
    try {
      var body = JSON.stringify({kind: 'clear-sw', verdict: verdict, steps: steps, ms: Date.now() - t0,
        has_sw: !!navigator.serviceWorker, has_caches: typeof caches !== 'undefined', measured: true, n_considered: steps.length});
      // keepalive outlives the navigation that follows; a string body is
      // readable everywhere (a sendBeacon Blob arrived empty under WebKit).
      fetch('/api/client-debug', {method: 'POST', headers: {'Content-Type': 'application/json'}, body: body, keepalive: true});
    } catch (e) {}
  }
  // The page's own link (#peek=worker&tab=chat) comes along: signing in from a
  // deep link used to land on the home view (2026-10-26). A redirect keeps the
  // fragment, and the fragment never reaches a server.
  var hash = /^#[A-Za-z0-9_=&%.~+\-]*$/.test(location.hash) ? location.hash : '';
  function leave(verdict) {
    if (left) return; left = true;
    beacon(verdict);
    location.replace('/?_fresh=1' + hash);
  }
  function bounded(name, run, ms) {
    return new Promise(function (resolve) {
      var done = false;
      setTimeout(function () { if (!done) { done = true; steps.push(name + ':timeout'); resolve(); } }, ms);
      Promise.resolve().then(run).then(
        function () { if (!done) { done = true; steps.push(name + ':ok'); resolve(); } },
        function () { if (!done) { done = true; steps.push(name + ':error'); resolve(); } });
    });
  }
  var n = 0;
  try { n = Number(sessionStorage.getItem('amux_clear_sw_n') || 0) + 1; sessionStorage.setItem('amux_clear_sw_n', String(n)); } catch (e) {}
  if (n > 3) {
    document.getElementById('m').innerHTML = 'amux could not finish loading. <a href="/?_fresh=1">Try again</a>';
    try { sessionStorage.removeItem('amux_clear_sw_n'); } catch (e) {}
    beacon('loop_stopped');
    return;
  }
  setTimeout(function () { leave('backstop'); }, 5000);
  bounded('sw', function () {
    return navigator.serviceWorker.getRegistrations().then(function (regs) {
      return Promise.all(regs.map(function (r) { return r.unregister(); }));
    });
  }, 1500).then(function () {
    return bounded('caches', function () {
      return caches.keys().then(function (keys) { return Promise.all(keys.map(function (k) { return caches.delete(k); })); });
    }, 1500);
  }).then(function () { leave('navigating'); });
})();
</script></body></html>"#;
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        PAGE,
    )
        .into_response()
}

#[cfg(test)]
mod clear_sw_landing_tests {
    /// AMUX-5385: the landing page must always leave, never loop forever, and
    /// report where it got to. Pinned on the served bytes.
    #[tokio::test]
    async fn the_landing_page_is_bounded_and_reports_itself() {
        let resp = super::clear_sw_landing().await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let page = String::from_utf8(body.to_vec()).unwrap();
        for needle in ["setTimeout(function () { leave('backstop'); }, 5000)", "bounded('sw'", "bounded('caches'",
            "amux_clear_sw_n", "n > 3", "kind: 'clear-sw'", "location.replace('/?_fresh=1' + hash)", "#0d1117"] {
            assert!(page.contains(needle), "landing page lost {needle:?}");
        }
        assert!(!page.contains("await navigator.serviceWorker"), "an unbounded await is back");
    }
}

pub(crate) mod app_ports;
pub(crate) mod app_relay;
pub mod viewer_sign;
pub(crate) mod apps_origin;
pub(crate) mod counted;
pub(crate) mod domains;
pub(crate) mod endpoint_links;
pub(crate) mod public_links;
pub(crate) mod public_origin;
pub(crate) mod shared_domains;
pub(crate) mod cf_access;
pub(crate) mod tailnet_auth;

#[cfg(test)]
tokio::task_local! {
    /// Test seam: the request comes from the owner's own tailnet device.
    pub(crate) static TEST_TAILNET_OWNER: ();
}

async fn tailnet_owner(peer: Option<IpAddr>) -> bool {
    #[cfg(test)]
    if TEST_TAILNET_OWNER.try_with(|_| ()).is_ok() {
        return true;
    }
    match peer {
        Some(ip) => tailnet_auth::verified(ip).await,
        None => false,
    }
}

async fn serve_shell(
    state: &AppState,
    legacy: Option<u16>,
    headers: &HeaderMap,
    uri: &Uri,
    peer: Option<IpAddr>,
) -> Response {
    // Remove the bearer from the address bar before app.js or the service
    // worker starts. The resulting HttpOnly cookie survives the SW's canonical
    // `/` fetch and reload without leaving the bearer in history or caches.
    if super::auth::has_owner_query_token(state, uri) {
        return establish_owner_session(state, headers, "bearer").await;
    }
    // Same-owner Tailscale devices may opt into the existing HttpOnly owner
    // session. Use the real socket peer and daemon identity, never a forwarded
    // IP, hostname, or a claim supplied by the browser. Invitees remain scoped.
    //
    // Only a member cookie that VERIFIES keeps the member's session here. An
    // unverified one is no member at all, and anything served on this origin
    // (/pages/<name>, /pub/<id>) can set one, so honouring it let any page
    // lock the owner's own browser out of the owner sign-in (mixpeek-security,
    // 2026-12-18).
    if state.auth_token.is_some()
        && !has_owner_session(state, headers)
        && !super::org::is_verified_local_member(headers)
    {
        if tailnet_owner(peer).await {
            return establish_owner_session(state, headers, "tailnet").await;
        }
        // A Cloudflare Access sign-in, verified against the team's signing
        // keys (cf_access.rs). Answered with the owner shell itself rather
        // than a redirect: an installed app's service worker refreshes `/` in
        // the background and would cache a redirect's landing page as the shell.
        if let Some(email) = cf_access::verified(headers).await {
            return owner_shell_with_new_session(state, legacy, headers, uri, peer, &email, "cloudflare_access").await;
        }
    }
    // A device still holding the cookie all devices shared gets its own (#558).
    if super::owner_sessions::current(state, headers).is_some_and(|s| s.shared) {
        return owner_shell_with_new_session(state, legacy, headers, uri, peer, "shared cookie", "upgrade").await;
    }
    serve_index(state, legacy, headers, uri, peer)
}

/// The owner shell for a request whose identity was just verified, carrying
/// the Set-Cookie that makes the owner session stick for later loads.
async fn owner_shell_with_new_session(
    state: &AppState,
    legacy: Option<u16>,
    headers: &HeaderMap,
    uri: &Uri,
    peer: Option<IpAddr>,
    who: &str,
    via: &'static str,
) -> Response {
    // No longer than the Access session that signed this browser in.
    let max_age = cf_access::expires_in(headers).map_or(super::owner_sessions::MAX_AGE_S, |s| s.min(super::owner_sessions::MAX_AGE_S));
    let Some(value) = super::owner_sessions::issue(state, headers, via, max_age).await else {
        return serve_index(state, legacy, headers, uri, peer);
    };
    let mut with_session = headers.clone();
    let Ok(cookie_header) = HeaderValue::from_str(&format!("{OWNER_COOKIE}={value}")) else {
        return serve_index(state, legacy, headers, uri, peer);
    };
    // Replace, not append: the first cookie of a name is the one read.
    with_session.insert(header::COOKIE, cookie_header);
    let mut response = serve_index(state, legacy, &with_session, uri, peer);
    let cookie =
        format!("{OWNER_COOKIE}={value}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={max_age}");
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("hex owner-session cookie is a valid header"),
    );
    tracing::info!(
        target: "amux::auth",
        verdict = "owner_shell_session_established",
        via,
        who,
        max_age,
        "a verified sign-in was exchanged for this device's HttpOnly owner session"
    );
    response
}

pub(super) fn request_authority(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| uri.authority().map(|authority| authority.to_string()))
}

/// Owner access for a page view (api/pages.rs): the same decision that gives
/// the dashboard shell the owner bearer.
pub(crate) fn owner_access(state: &AppState, headers: &HeaderMap, uri: &Uri, peer: Option<IpAddr>) -> bool {
    owner_bootstrap_allowed(state, headers, uri, peer)
}

/// The shell's bootstrap block for another trusted amux document (the
/// standalone page host), decided the same way as for the shell.
pub(crate) fn bootstrap_for(html: &str, state: &AppState, headers: &HeaderMap, uri: &Uri, peer: Option<IpAddr>) -> String {
    let owner = owner_bootstrap_allowed(state, headers, uri, peer);
    inject_bootstrap(html, state, None, owner, super::org::is_verified_local_member(headers))
}

fn owner_bootstrap_allowed(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    peer: Option<IpAddr>,
) -> bool {
    // An explicit owner credential always wins, including when the owner is
    // recovering a browser that still carries an old member cookie.
    if super::auth::has_owner_token(state, headers, uri) || has_owner_session(state, headers) {
        return true;
    }

    let verified_member = super::org::is_verified_local_member(headers);
    let has_member_cookie = super::org::has_local_member_cookie(headers);
    if verified_member || has_member_cookie {
        if has_member_cookie && !verified_member && state.auth_token.is_some() {
            tracing::warn!(
                target: "amux::local_invite",
                verdict = "revoked_member_bootstrap_withheld",
                "a dashboard reload carried an unverified member cookie; owner credentials were withheld"
            );
        }
        return false;
    }

    let authority = request_authority(headers, uri);
    // AMUX_RS_SHELL_AS_REMOTE=1 serves this machine's own browser as a remote
    // one: no owner token in the shell until it signs in. Every address of a
    // host is "this machine", so without it no test on one Mac can open a
    // dashboard the way a phone or another computer does, through the sign-in
    // and its session cookie (desktop/test/split-button-e2e.py). It only
    // removes trust; the API's own check is AMUX_RS_NO_LOOPBACK_BYPASS.
    let local = super::fs::browser_is_on_this_machine(peer, authority.as_deref())
        && !std::env::var("AMUX_RS_SHELL_AS_REMOTE").is_ok_and(|v| v == "1")
        && !relayed_without_front_door(headers);
    if let Some((peer_field, authority_field)) = withheld_bootstrap_record(
        state.auth_token.is_some(),
        local,
        peer,
        authority.as_deref(),
    ) {
        // AF-639: the ONLY server-side record that a browser was handed a
        // tokenless shell. Withholding is correct and deliberate (see
        // `inject_bootstrap`), and it is INVISIBLE: the window that receives
        // it then 401s on every /api call for the life of the tab, and the
        // request log shows those refusals with nothing naming a cause.
        // Measured 2026-09-09 on this fleet: 28,355 401s in 24h from one
        // laptop over Tailscale, at the SPA's 5s poll cadence, with zero log
        // lines explaining them.
        //
        // The two fields ARE the predicate rather than context around it:
        // `peer` is who connected and `authority` is the name they addressed,
        // and the shell is withheld precisely when that name does not resolve
        // back to that peer. A reader who has both can reproduce the verdict.
        tracing::warn!(
            target: "amux::shell_bootstrap",
            verdict = "remote_bootstrap_withheld",
            peer = %peer_field,
            authority = %authority_field,
            "served a tokenless dashboard shell: the addressed host does not resolve to this peer, so every /api request from that window will 401 until it loads the shell with ?_token="
        );
    }
    local
}

/// Proxy headers that mean the socket peer is a relay, not the browser.
/// cloudflared sends `Cf-Connecting-Ip` and `X-Forwarded-For`; Caddy and
/// nginx send `X-Forwarded-For` or `Forwarded`. A browser talking to this
/// server directly sends none of them.
const RELAY_HEADERS: &[&str] = &["forwarded", "x-forwarded-for", "x-real-ip", "cf-connecting-ip"];

/// A request that came through a reverse proxy is not "this machine", even
/// though the proxy connects from loopback.
///
/// A tunnel (cloudflared, ngrok, a local Caddy) connects to amux from
/// 127.0.0.1, so before this every browser that reached the shell through one
/// was handed the owner bearer. That was safe only while the proxy's own
/// sign-in covered every path. A proxy rule that opens `/pub/*` to everyone
/// for public links also opens the shell, because unknown paths fall back to
/// it, and a case-insensitive rule opens `/PUB/` and `/Pub/x` too. The owner
/// still gets in through a tunnel by signing in once (`?_token=`, which sets
/// the HttpOnly owner session), the same way a remote browser does.
///
/// A host behind amux's own sign-in front door (loopback_trust.rs) keeps the
/// old behaviour: its Caddy always forwards, and the door already stands in
/// front of every path there.
pub(crate) fn relayed_without_front_door(headers: &HeaderMap) -> bool {
    RELAY_HEADERS.iter().any(|h| headers.contains_key(*h))
        && !super::loopback_trust::front_door_active()
}

/// Whether this shell-serve is the withheld case, and the two fields the log
/// line carries: `(peer, authority)`.
///
/// Split out from the `tracing::warn!` above so the decision is testable.
/// Capturing the emitted line instead is NOT a workable check here: `tracing`
/// caches interest per callsite for the whole PROCESS, the suite runs tests in
/// parallel threads of one process, and a sibling test that reaches this code
/// path with no subscriber installed caches the callsite as disabled for every
/// later test. Measured 2026-09-09 while writing this: a capture-based version
/// passed run alone and failed in the suite, with a self-check probe proving
/// the capture harness itself was working. That is a test whose result depends
/// on scheduling, which is worse than no test.
///
/// What this cannot see is whether the warn is WIRED to it. That is checked
/// against the running server instead, with the curl repro on AF-639.
fn withheld_bootstrap_record(
    auth_configured: bool,
    local: bool,
    peer: Option<IpAddr>,
    authority: Option<&str>,
) -> Option<(String, String)> {
    // No token configured means nothing 401s, so there is nothing to report
    // and a line here would bury the real ones.
    if local || !auth_configured {
        return None;
    }
    Some((
        peer.map_or_else(|| "unknown".to_string(), |p| p.to_string()),
        authority.unwrap_or("").to_string(),
    ))
}

fn serve_index(
    state: &AppState,
    legacy: Option<u16>,
    headers: &HeaderMap,
    uri: &Uri,
    peer: Option<IpAddr>,
) -> Response {
    let asset = if uri.path() == "/business" || uri.path().starts_with("/business/") {
        "business/index.html"
    } else {
        "index.html"
    };
    let Some(index) = amux_dashboard::asset(asset) else {
        return (StatusCode::NOT_FOUND, "dashboard not embedded").into_response();
    };
    let html = String::from_utf8_lossy(&index).into_owned();
    let owner_access = owner_bootstrap_allowed(state, headers, uri, peer);
    let member_verified = super::org::is_verified_local_member(headers);
    let owner_session = owner_session_status(state, headers);
    let verdict = if owner_access || member_verified || state.auth_token.is_none() {
        "dashboard_bootstrap_authenticated"
    } else {
        "dashboard_bootstrap_access_required"
    };
    tracing::info!(
        target: "amux::auth",
        verdict,
        owner_access,
        owner_session,
        member_verified,
        member_cookie = super::org::has_local_member_cookie(headers),
        bearer_present = headers.contains_key(header::AUTHORIZATION),
        peer_loopback = peer.map(|ip| ip.is_loopback()),
        // Deliberately no URL/query, cookie, or credential values.
        "dashboard bootstrap access decision"
    );
    let injected = inject_bootstrap(&html, state, legacy, owner_access, member_verified);
    // The shell can carry the owner bearer, and who gets it depends on the
    // cookie: never stored by a cache, and never served to another cookie.
    let html = [(header::CONTENT_TYPE, "text/html; charset=utf-8")];
    if keeps_own_copy(headers, verdict) {
        return (html, [(header::CACHE_CONTROL, "private, no-cache")], injected).into_response();
    }
    (html, [(header::CACHE_CONTROL, "no-store"), (header::VARY, "Cookie")], injected).into_response()
}

/// The iPhone app opens offline from WebKit's own cache (ios OfflineCopy.swift): it has no
/// service worker, so with `no-store` it had nothing to show without a connection (from
/// 937c56558 on 2026-12-18 to 2026-12-26). Signed in, it may keep this page for itself.
/// `private` still forbids every shared cache, `no-cache` has it ask again whenever amux can
/// be reached. No `Vary`: the load that signs the app in sets the cookie, so the copy it
/// keeps would never match the next launch. The name grants nothing but this header.
fn keeps_own_copy(headers: &HeaderMap, verdict: &str) -> bool {
    verdict == "dashboard_bootstrap_authenticated"
        && headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).is_some_and(|ua| ua.contains(" AmuxApp/"))
}

/// Replace the marked bootstrap block with live values. The UI token is
/// derived exactly as the Python does (sha256("amux-ui-guard:"+AUTH)[..40],
/// amux-server.py:801) so a dashboard served by either server produces
/// headers the OTHER server also accepts during coexistence.
/// `legacy` is `Some(port)` when this document is being served on the RETIRED
/// listener.
///
/// # Why the shell is the only place this can be fixed
///
/// The iPhone PWA was installed from `https://localhost:8822`, so the install
/// is a bookmark to that ORIGIN and everything it fetches is a relative
/// `/api/...` on it — ~3,200 requests an hour that no server-side change and no
/// process restart can move, because there is no process to restart. The
/// manifest cannot fix it either: `start_url` and `scope` must be same-origin
/// as the manifest itself (a port change IS a different origin), so a manifest
/// served on 8822 that points at 8824 is invalid and browsers fall back to the
/// document URL. That leaves exactly one lever — the document — and exactly one
/// thing it can do: tell the client, in the client, to go to the canonical
/// origin. See `_amuxLegacyOriginMigrate` in app.js for what it does with this.
///
/// `_AMUX_LEGACY_PORT` is 0 on the canonical listener, so the SPA's check is
/// "did the server say I am on the retired port", not "does my URL look odd" —
/// the client never has to know either number.
fn inject_bootstrap(
    html: &str,
    state: &AppState,
    legacy: Option<u16>,
    owner_access: bool,
    member: bool,
) -> String {
    const BEGIN: &str = "<!-- AMUX-BOOTSTRAP-BEGIN";
    const END: &str = "<!-- AMUX-BOOTSTRAP-END -->";
    let (Some(b), Some(e)) = (html.find(BEGIN), html.find(END)) else {
        return html.to_string(); // no markers: serve untouched, never corrupt
    };
    let owner_auth = state.auth_token.clone().unwrap_or_default();
    // Invited and anonymous remote browsers never inherit the owner's bearer
    // from the public SPA bootstrap. Locality or an explicitly supplied owner
    // credential is required.
    let auth = if owner_access {
        owner_auth.clone()
    } else {
        String::new()
    };
    // An anonymous visitor gets none of the owner's details: the iCal URL's
    // token is its access control, and HOME, email, ids and data paths say
    // who and where the owner is. A signed-in member keeps the folder roots
    // its Files and document views join paths onto; never the iCal URL, the
    // email, the id or the UI guard. The guard is the owner's proof: it is
    // derived from the owner token, so a copy outlives the member's removal
    // (mixpeek-security, 2026-12-18). A member's own actions pass on the
    // verified member cookie instead.
    // With no owner token configured nothing is withheld from anyone.
    let owners = owner_access || owner_auth.is_empty();
    let mine = |v: String| if owners { v } else { String::new() };
    let paths = |v: String| if owners || member { v } else { String::new() };
    let ui_token = if owner_auth.is_empty() || !owner_access {
        String::new()
    } else {
        let mut h = sha2::Sha256::new();
        h.update(format!("amux-ui-guard:{owner_auth}"));
        hex::encode(h.finalize())[..40].to_string()
    };
    // AF-639: an EMPTY `_AMUX_AUTH_TOKEN` has two causes the SPA must not
    // confuse. Auth disabled entirely (no token configured) means nothing will
    // 401 and there is nothing to tell anyone. Withheld from a remote browser
    // means EVERY /api call will 401 for the life of that window, and no
    // reload can fix it because the server will withhold again. Only the
    // second is worth a human's attention, and the client cannot derive which
    // one it is from the empty string alone.
    let auth_withheld = !owner_access && !owner_auth.is_empty();
    let home = paths(std::env::var("HOME").unwrap_or_default());
    let jstr = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    let block = format!(
        "<!-- AMUX-BOOTSTRAP-BEGIN (injected at serve time) -->\n<script>\
         window._AMUX_S3_ICAL_URL={};window._AMUX_AUTH_TOKEN={};window._AMUX_HOME={};\
         window._AMUX_POSTHOG_KEY={};window._AMUX_POSTHOG_HOST={};window._AMUX_USER_EMAIL={};\
         window._AMUX_USER_ID={};window._AMUX_UI_TOKEN={};window._AMUX_DEFAULT_MODEL={};\
         window._AMUX_LEGACY_PORT={};window._AMUX_CANONICAL_PORT={};\
         window._AMUX_AUTH_WITHHELD={};window._AMUX_MDAI_ROOT={};window._AMUX_DATA_DIR={};</script>\n",
        jstr(&mine(ical_subscribe_url())),
        jstr(&auth),
        jstr(&home),
        jstr(&std::env::var("POSTHOG_KEY").unwrap_or_default()),
        jstr(&std::env::var("POSTHOG_HOST").unwrap_or_else(|_| "https://us.i.posthog.com".into())),
        jstr(&mine(std::env::var("AMUX_USER_EMAIL").unwrap_or_default())),
        jstr(&mine(std::env::var("AMUX_USER_ID").unwrap_or_default())),
        jstr(&ui_token),
        // The REAL configured default, not a hardcoded guess — the settings
        // sweep caught the select showing sonnet after a PATCH (finding #2).
        jstr(&crate::api::settings::get_default_model(
            &std::env::var("AMUX_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| {
                    std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
                        .join(".amux")
                }),
        )),
        legacy.unwrap_or(0),
        crate::legacy_port::canonical_port(),
        auth_withheld,
        // The `.mdai` scan root, so the client joins list paths onto the right
        // root instead of $HOME when a `mdai_root` pref points elsewhere
        // (AMUX-4477).
        jstr(&paths(crate::api::mdai::mdai_root_str())),
        // The amux data directory (AMUX_HOME, default ~/.amux). The Draw tab
        // keeps its shared library and recent-drawings list under `draw/`
        // here, so they follow the server rather than one browser.
        jstr(&paths(crate::config::amux_home().to_string_lossy().into_owned())),
    );
    let with_bootstrap = format!("{}{}{}", &html[..b], block, &html[e..]);
    // Client update adoption is the SSE ping's job, exactly like Python
    // (amux-server.py:65292): every ping carries `v` = the derived asset
    // version, amux_dashboard::asset_version() (see sse.rs::ping_payload) and the SPA self-reloads on mismatch,
    // rate-limited and SW-nudged. The earlier /health-polling banner is
    // deliberately GONE (The owner 2026-08-09: "frontend clients should also
    // restart just like the python server") — a banner on backend-only
    // build changes was noise Python never showed, and the reload it
    // offered is now automatic when it matters (client code changed).
    // The CRM tab was hidden here from 2026-08-09 (AMUX-2590) to 2026-11-23,
    // when the owner asked for it back ("build the CRM tab", docs/design/crm.md).
    with_bootstrap
}

/// A URL that names the dashboard's current content hash (`/app.js?v=<hash>`,
/// stamped into index.html at serve time) can never change under that name:
/// a deploy moves the hash and with it the URL. So it is cached for a year
/// and a reload does not even ask (a WKWebView tab of the Mac app revalidated
/// it on every load). Any other URL, and a stale `v`, revalidates as before.
fn cache_control_for(query: Option<&str>) -> &'static str {
    let current = amux_dashboard::asset_version();
    let versioned = query.is_some_and(|q| {
        q.split('&')
            .any(|kv| kv.strip_prefix("v=").is_some_and(|v| v == current))
    });
    if versioned {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

fn accepts(headers: &HeaderMap, coding: &str) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| {
            let mut parts = t.trim().split(';');
            parts.next().is_some_and(|n| n.trim().eq_ignore_ascii_case(coding))
                && !parts.any(|p| {
                    // q=0, q=0.0, Q=0.000: a weight of zero declines it.
                    let p = p.trim();
                    p.len() > 2
                        && p[..2].eq_ignore_ascii_case("q=")
                        && p[2..].trim().parse::<f32>().is_ok_and(|q| q == 0.0)
                })
        })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Encoding {
    Plain,
    Gzip,
    Brotli,
}

/// One dashboard file as it is sent, at the current content hash: slimmed
/// ([`slimmed`]) and compressed the first time it is asked for, then kept. The
/// name is the `Content-Encoding`; `None` sends it plain, which is right for a
/// binary or tiny file (CompressionLayer may still compress it).
fn encoded(path: &str, content: std::borrow::Cow<'static, [u8]>, encoding: Encoding) -> (axum::body::Bytes, Option<&'static str>) {
    use axum::body::Bytes;
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::{LazyLock, Mutex};
    type Made = HashMap<(String, Encoding), Bytes>;
    static MADE: LazyLock<Mutex<Made>> = LazyLock::new(Default::default);
    let mime = mime_for(path);
    let text = mime.starts_with("text/") || mime == "application/json" || mime == "image/svg+xml";
    if content.len() < 1024 || !text {
        return (Bytes::from(content.into_owned()), None);
    }
    let name = match encoding {
        Encoding::Plain => None,
        Encoding::Gzip => Some("gzip"),
        Encoding::Brotli => Some("br"),
    };
    let ver = format!("{}:", amux_dashboard::asset_version());
    let key = (format!("{ver}{path}"), encoding);
    // Held while the file is made: ten tabs reloading on one deploy ask at
    // once, and the parse and compression are worth doing one time.
    let mut made = MADE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(b) = made.get(&key) {
        return (b.clone(), name);
    }
    let plain_key = (key.0.clone(), Encoding::Plain);
    let plain = match made.get(&plain_key) {
        Some(b) => b.clone(),
        None => Bytes::from(slimmed(path, content)),
    };
    let packed = match encoding {
        Encoding::Plain => Some(plain.clone()),
        Encoding::Gzip => {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(&plain).and_then(|()| enc.finish()).ok().map(Bytes::from)
        }
        Encoding::Brotli => {
            let mut out = Vec::new();
            let params = brotli::enc::BrotliEncoderParams { quality: 7, lgwin: 22, size_hint: plain.len(), ..Default::default() };
            brotli::BrotliCompress(&mut &plain[..], &mut out, &params).ok().map(|_| Bytes::from(out))
        }
    };
    // A deploy moves the hash: drop the old version's files.
    made.retain(|(k, _), _| k.starts_with(&ver));
    made.insert(plain_key, plain.clone());
    match packed {
        Some(b) => {
            made.insert(key, b.clone());
            (b, name)
        }
        None => (plain, None),
    }
}

/// `AMUX_DASHBOARD_SLIM=0` serves scripts and styles as they are written.
const SLIM_ENV: &str = "AMUX_DASHBOARD_SLIM";

/// amux's own scripts and styles without their comments (api/asset_slim.rs);
/// any other file, and any file that cannot be slimmed safely, as it is.
fn slimmed(path: &str, content: std::borrow::Cow<'static, [u8]>) -> Vec<u8> {
    let ours = !path.starts_with("vendor/") && !path.contains(".min.") && path != "sw.js";
    let ext = path.rsplit('.').next().unwrap_or("");
    if !ours || !matches!(ext, "js" | "mjs" | "css") || content.len() < 16 * 1024 || std::env::var(SLIM_ENV).is_ok_and(|v| v.trim() == "0") {
        return content.into_owned();
    }
    let t0 = std::time::Instant::now();
    let made = std::str::from_utf8(&content).ok().and_then(|src| match ext {
        "css" => super::asset_slim::css(src).map(|code| (code, 0)),
        _ => super::asset_slim::js(src, ext == "mjs").map(|s| (s.code, s.kept_wide)),
    });
    let ms = t0.elapsed().as_millis() as u64;
    match made {
        Some((code, wide)) => {
            if wide > 0 {
                tracing::warn!(path, wide, measured = true, n_considered = 1, verdict = "dashboard_asset_kept_wide",
                    "String.raw text holds characters outside ASCII, so every tab keeps this file at two bytes a character; write them as \\u escapes");
            }
            tracing::info!(path, from = content.len(), to = code.len(), ms, measured = true, n_considered = 1,
                verdict = "dashboard_asset_slimmed", "comments left out of a dashboard file");
            code.into_bytes()
        }
        None => {
            tracing::warn!(path, bytes = content.len(), ms, measured = true, n_considered = 1, verdict = "dashboard_asset_not_slimmed",
                "a dashboard file could not be parsed, so it is served as written, comments included");
            content.into_owned()
        }
    }
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("webmanifest") => "application/manifest+json",
        // The Draw tab's vendored editor (static/vendor/draw) ships fonts and
        // a lazily loaded font-subsetting module.
        Some("woff2") => "font/woff2",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_versioned_url_is_cached_for_a_year() {
        let v = amux_dashboard::asset_version();
        let year = "public, max-age=31536000, immutable";
        assert_eq!(cache_control_for(Some(&format!("v={v}"))), year);
        assert_eq!(cache_control_for(Some(&format!("x=1&v={v}"))), year);
        assert_eq!(cache_control_for(Some("v=0000stale")), "no-cache");
        assert_eq!(cache_control_for(Some(&format!("vv={v}"))), "no-cache");
        assert_eq!(cache_control_for(None), "no-cache");
    }

    #[test]
    fn gzip_is_sent_only_to_a_client_that_takes_it() {
        let mut h = HeaderMap::new();
        assert!(!accepts(&h, "gzip"));
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("br, gzip, deflate"));
        assert!(accepts(&h, "gzip"));
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip;q=0, br"));
        assert!(!accepts(&h, "gzip"));
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("GZIP;q=0.5"));
        assert!(accepts(&h, "gzip"));
        for declined in ["gzip;q=0.0", "gzip; Q=0", "gzip;q=0.000"] {
            h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(declined));
            assert!(!accepts(&h, "gzip"), "{declined}");
        }
    }

    #[test]
    fn a_dashboard_file_is_packed_once_and_decodes_to_itself() {
        use std::io::Read;
        let body = "console.log('amux');\n".repeat(400);
        let own = || std::borrow::Cow::Owned(body.clone().into_bytes());
        let (a, name) = encoded("probe-test.js", own(), Encoding::Gzip);
        assert_eq!(name, Some("gzip"), "text over 1 KB is packed");
        assert_eq!(a, encoded("probe-test.js", own(), Encoding::Gzip).0);
        let mut out = String::new();
        flate2::read::GzDecoder::new(&a[..]).read_to_string(&mut out).unwrap();
        assert_eq!(out, body);
        let (br, name) = encoded("probe-test.js", own(), Encoding::Brotli);
        assert_eq!(name, Some("br"));
        let mut out = Vec::new();
        brotli::BrotliDecompress(&mut &br[..], &mut out).unwrap();
        assert_eq!(out, body.as_bytes());
        assert_eq!(encoded("tiny.js", (&b"x"[..]).into(), Encoding::Gzip).1, None, "too small to bother");
        assert_eq!(encoded("icon.png", vec![0u8; 4096].into(), Encoding::Gzip).1, None, "binary passes through");
    }

    /// The file every tab holds open. One wide character left in it doubles
    /// what each tab keeps, and a moved line breaks every error report.
    #[test]
    fn app_js_is_sent_smaller_in_ascii_on_the_same_lines() {
        let src = amux_dashboard::asset("app.js").expect("app.js ships").into_owned();
        let sent = slimmed("app.js", src.clone().into());
        assert!(sent.is_ascii(), "String.raw text in app.js holds a character outside ASCII; write it as \\u....");
        assert!(sent.len() * 10 < src.len() * 9, "{} of {} bytes: app.js was not slimmed", sent.len(), src.len());
        let lines = |b: &[u8]| b.iter().filter(|&&c| c == b'\n').count();
        assert_eq!(lines(&sent), lines(&src));
        let css = amux_dashboard::asset("app.css").expect("app.css ships").into_owned();
        assert!(slimmed("app.css", css.clone().into()).len() < css.len());
    }

    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn the_owner_cookie_is_found_in_any_http2_cookie_field() {
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, HeaderValue::from_static("appsid=1"));
        h.append(header::COOKIE, HeaderValue::from_static("__Host-amux_owner=abc; theme=dark"));
        assert_eq!(cookie_value(&h, OWNER_COOKIE), Some("abc"), "a later field still carries the owner cookie");
        assert_eq!(cookie_value(&h, "appsid"), Some("1"));
        assert_eq!(cookie_value(&h, "missing"), None);
    }

    fn state(token: Option<&str>) -> AppState {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        crate::test_tempdirs::keep(dir);
        AppState {
            store,
            started: Instant::now(),
            build_hash: "test".into(),
            auth_token: token.map(String::from),
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    #[tokio::test]
    async fn business_shell_preserves_the_existing_bootstrap_identity_boundary() {
        let state = state(Some("business-test-owner-token"));
        for (host, address, expected) in [
            ("localhost:8824", "127.0.0.1:12345", true),
            ("business.example.test", "203.0.113.4:12345", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            let response = serve_path(
                State(state.clone()),
                headers,
                axum::http::Method::GET,
                "/business/".parse().unwrap(),
                Some(Extension(ConnectInfo(address.parse().unwrap()))),
                None,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 100_000)
                .await
                .unwrap();
            let body = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(body.contains("<title>Amux Business</title>"));
            assert!(body.contains("/business/assets/"));
            assert_eq!(
                body.contains("window._AMUX_AUTH_TOKEN=\"business-test-owner-token\""),
                expected
            );
        }
    }

    #[test]
    fn bootstrap_injects_auth_and_derived_ui_token() {
        let html = "<head><!-- AMUX-BOOTSTRAP-BEGIN x -->STALE-BOOTSTRAP-PLACEHOLDER<!-- AMUX-BOOTSTRAP-END --></head>";
        let out = inject_bootstrap(html, &state(Some("tok123")), None, true, false);
        assert!(out.contains("window._AMUX_AUTH_TOKEN=\"tok123\""));
        // Python-parity UI token: sha256("amux-ui-guard:tok123")[..40]
        let mut h = sha2::Sha256::new();
        h.update("amux-ui-guard:tok123");
        let expect = &hex::encode(h.finalize())[..40];
        assert!(out.contains(expect), "{out}");
        // AMUX-4658: the placeholder used to be the word `old`, and `out` embeds
        // $HOME. A parallel test points HOME at a macOS tempdir under
        // /var/folders, which contains "old", so this failed on local runs.
        assert!(
            !out.contains("STALE-BOOTSTRAP-PLACEHOLDER"),
            "placeholder block replaced: {out}"
        );
    }

    #[test]
    fn an_anonymous_shell_carries_none_of_the_owners_details() {
        std::env::set_var("AMUX_USER_EMAIL", "owner-test@example.invalid");
        let html = "<head><!-- AMUX-BOOTSTRAP-BEGIN x -->STALE-BOOTSTRAP-PLACEHOLDER<!-- AMUX-BOOTSTRAP-END --></head>";
        let owner = inject_bootstrap(html, &state(Some("tok123")), None, true, false);
        let anon = inject_bootstrap(html, &state(Some("tok123")), None, false, false);
        let member = inject_bootstrap(html, &state(Some("tok123")), None, false, true);
        assert!(owner.contains("owner-test@example.invalid"), "{owner}");
        let owners_only = ["_AMUX_S3_ICAL_URL", "_AMUX_USER_EMAIL", "_AMUX_USER_ID"];
        let folders = ["_AMUX_HOME", "_AMUX_MDAI_ROOT", "_AMUX_DATA_DIR"];
        for key in owners_only.iter().chain(&folders) {
            assert!(anon.contains(&format!("window.{key}=\"\";")), "anonymous gets {key}: {anon}");
        }
        for key in owners_only {
            assert!(member.contains(&format!("window.{key}=\"\";")), "a member gets {key}: {member}");
        }
        for key in ["_AMUX_MDAI_ROOT", "_AMUX_DATA_DIR"] {
            assert!(!member.contains(&format!("window.{key}=\"\";")), "a member's views need {key}: {member}");
        }
        assert!(anon.contains("window._AMUX_UI_TOKEN=\"\";"), "{anon}");
        assert!(member.contains("window._AMUX_UI_TOKEN=\"\";"), "the UI guard is the owner's alone: {member}");
    }

    #[test]
    fn invited_member_bootstrap_withholds_owner_bearer_and_ui_guard() {
        let html = "<head><!-- AMUX-BOOTSTRAP-BEGIN x -->STALE-BOOTSTRAP-PLACEHOLDER<!-- AMUX-BOOTSTRAP-END --></head>";
        let owner = inject_bootstrap(html, &state(Some("tok123")), None, true, false);
        let member = inject_bootstrap(html, &state(Some("tok123")), None, false, true);
        assert!(member.contains("window._AMUX_AUTH_TOKEN=\"\""), "{member}");
        assert!(
            !member.contains("window._AMUX_AUTH_TOKEN=\"tok123\""),
            "{member}"
        );
        let owner_guard = owner
            .split("window._AMUX_UI_TOKEN=")
            .nth(1)
            .and_then(|value| value.split(';').next())
            .unwrap();
        assert!(owner_guard.len() > 2, "{owner}");
        assert!(
            !member.contains(&format!("window._AMUX_UI_TOKEN={owner_guard}")),
            "{member}"
        );
    }

    /// AF-639. A remote browser is denied the owner bearer on purpose, and
    /// until now the server said nothing about it. Measured on this fleet:
    /// 28,355 401s in 24 hours from one laptop over Tailscale, at the SPA's 5s
    /// poll cadence, and not one log line naming the cause.
    #[test]
    fn the_withheld_bootstrap_record_reports_the_predicate_and_only_the_real_case() {
        let peer: std::net::IpAddr = "203.0.113.5".parse().unwrap();

        // The case that produced the 28k refusals: auth on, browser remote.
        let (p, a) =
            withheld_bootstrap_record(true, false, Some(peer), Some("desktop.example:8824"))
                .expect("a remote browser denied the bearer must be reported");
        assert_eq!(p, "203.0.113.5", "the peer is half the predicate");
        assert_eq!(a, "desktop.example:8824", "the authority is the other half");

        // The three cases that must stay SILENT, each for its own reason.
        assert!(
            withheld_bootstrap_record(true, true, Some(peer), Some("h")).is_none(),
            "a local browser gets the bearer; there is nothing to report"
        );
        assert!(
            withheld_bootstrap_record(false, false, Some(peer), Some("h")).is_none(),
            "with no token configured NOTHING 401s, so this line would bury the real ones"
        );
        assert!(
            withheld_bootstrap_record(false, true, Some(peer), Some("h")).is_none(),
            "neither condition holds"
        );

        // A request with no authority at all is still the withheld case, and
        // the empty field is the answer rather than a reason to say nothing.
        let (p2, a2) = withheld_bootstrap_record(true, false, None, None)
            .expect("an unknown peer is still a withheld shell");
        assert_eq!(p2, "unknown");
        assert_eq!(a2, "");
    }

    /// The predicate the log line describes must be the one the caller acts
    /// on. Reading `owner_bootstrap_allowed` end to end is what catches the
    /// two drifting apart, which no test of the pure function alone can see.
    #[test]
    fn owner_bootstrap_allowed_and_the_withheld_record_agree_on_a_remote_browser() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "amux.invalid".parse().unwrap());
        let uri: Uri = "/".parse().unwrap();
        // TEST-NET-3 (RFC 5737) with a reserved TLD (RFC 2606): even on a host
        // with a wildcard resolver, `amux.invalid` cannot resolve TO this
        // peer, so the verdict is the same everywhere this runs.
        let peer: std::net::IpAddr = "203.0.113.5".parse().unwrap();

        let allowed = owner_bootstrap_allowed(&state(Some("tok123")), &headers, &uri, Some(peer));
        assert!(
            !allowed,
            "a remote browser must not be bootstrapped with the owner bearer"
        );
        assert!(
            withheld_bootstrap_record(true, allowed, Some(peer), Some("amux.invalid")).is_some(),
            "the same inputs that withhold the bearer must also produce the log record"
        );

        // And the shell built from that decision really is tokenless, so the
        // record describes a window that will 401 rather than a hypothesis.
        let html = "<head><!-- AMUX-BOOTSTRAP-BEGIN x -->STALE-BOOTSTRAP-PLACEHOLDER<!-- AMUX-BOOTSTRAP-END --></head>";
        let shell = inject_bootstrap(html, &state(Some("tok123")), None, allowed, false);
        assert!(shell.contains("window._AMUX_AUTH_TOKEN=\"\""), "{shell}");
        assert!(
            shell.contains("window._AMUX_AUTH_WITHHELD=true;"),
            "{shell}"
        );
    }

    /// The shipped path for the outside report: a remote peer whose Host is
    /// its own IP literal (which the real resolver maps to itself) must get a
    /// tokenless shell. TEST-NET-3 is assigned to no interface anywhere.
    #[test]
    fn a_remote_peer_naming_itself_in_host_is_not_bootstrapped_with_the_owner_bearer() {
        let peer: std::net::IpAddr = "203.0.113.5".parse().unwrap();
        let uri: Uri = "/".parse().unwrap();
        for host in ["203.0.113.5", "203.0.113.5:8824"] {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            assert!(
                !owner_bootstrap_allowed(&state(Some("tok123")), &headers, &uri, Some(peer)),
                "Host {host} from that same remote peer must not unlock the owner bearer"
            );
        }
    }

    /// AF-639, client half. An empty `_AMUX_AUTH_TOKEN` has two causes with
    /// opposite consequences, and the SPA cannot tell them apart from the
    /// empty string.
    #[test]
    fn the_shell_says_whether_an_empty_token_means_withheld_or_auth_disabled() {
        let html = "<head><!-- AMUX-BOOTSTRAP-BEGIN x -->STALE-BOOTSTRAP-PLACEHOLDER<!-- AMUX-BOOTSTRAP-END --></head>";
        let owner = inject_bootstrap(html, &state(Some("tok123")), None, true, false);
        let withheld = inject_bootstrap(html, &state(Some("tok123")), None, false, true);
        let no_auth = inject_bootstrap(html, &state(None), None, false, false);

        assert!(
            owner.contains("window._AMUX_AUTH_WITHHELD=false;"),
            "{owner}"
        );
        assert!(
            withheld.contains("window._AMUX_AUTH_WITHHELD=true;"),
            "{withheld}"
        );

        // Auth disabled: the token is empty here too and NOTHING will 401.
        // Reporting "withheld" would put a permanent banner in front of every
        // user of a tokenless server.
        assert!(
            no_auth.contains("window._AMUX_AUTH_TOKEN=\"\""),
            "{no_auth}"
        );
        assert!(
            no_auth.contains("window._AMUX_AUTH_WITHHELD=false;"),
            "{no_auth}"
        );
    }

    /// The bootstrap block is one Rust string literal held together by
    /// backslash line continuations, and dropping one does not fail to
    /// compile: it renders as a run of spaces inside the emitted JavaScript.
    /// This lane shipped that exact bug twice (AF-621, AF-634), so the guard
    /// covers the whole script rather than the line just added to it.
    #[test]
    fn the_injected_script_carries_no_run_of_spaces_from_a_dropped_continuation() {
        let html = "<head><!-- AMUX-BOOTSTRAP-BEGIN x -->STALE-BOOTSTRAP-PLACEHOLDER<!-- AMUX-BOOTSTRAP-END --></head>";
        let out = inject_bootstrap(html, &state(Some("tok123")), None, true, false);
        let script = out
            .split("<script>")
            .nth(1)
            .and_then(|s| s.split("</script>").next())
            .expect("the injected block has a script element");
        assert!(
            !script.contains("  "),
            "a dropped line continuation renders as a run of spaces: {script:?}"
        );
        // The guard is worth nothing if the block it reads is empty.
        assert!(script.contains("window._AMUX_AUTH_WITHHELD="), "{script:?}");
        assert!(script.len() > 200, "script suspiciously short: {script:?}");
    }

    #[test]
    fn no_update_banner_is_injected() {
        // Client adoption rides the SSE ping's `v` (sse.rs::ping_payload,
        // Python parity) — the old /health-polling banner must stay gone,
        // or a backend-only deploy shows UI Python never showed.
        let html = "<head><!-- AMUX-BOOTSTRAP-BEGIN x -->STALE-BOOTSTRAP-PLACEHOLDER<!-- AMUX-BOOTSTRAP-END --></head><body></body>";
        let s = state(Some("tok"));
        let out = inject_bootstrap(html, &s, None, true, false);
        assert!(!out.contains("AMUX-UPDATE-WATCH"));
        assert!(!out.contains("amux-update-bar"));
        // The CRM tab is shown again (2026-11-23): nothing hides it.
        assert!(!out.contains("switchView('crm')\"], #crm-view { display: none"));
        assert!(!out.contains("AMUX-FEATURE-FLAGS"));
    }

    /// The migration signal must be ON only for documents actually served by
    /// the retired listener — and it must actually be ON there.
    ///
    /// Both halves are load-bearing and neither alone is a check. If it were
    /// always 0 the PWA would never be told to move and the port would never
    /// drain (the failure that is invisible: nothing appears broken). If it
    /// were always non-zero, every desktop client already on 8824 would be
    /// prompted to migrate to where it already is — a loop the user cannot
    /// exit. The bug this pins is the easy one to write: reading the port from
    /// the `Host` header, which any client can set, instead of from which
    /// SOCKET the request arrived on.
    #[test]
    fn legacy_marker_is_injected_only_when_served_on_the_retired_port() {
        let html = "<head><!-- AMUX-BOOTSTRAP-BEGIN x -->STALE-BOOTSTRAP-PLACEHOLDER<!-- AMUX-BOOTSTRAP-END --></head><body></body>";
        let s = state(Some("tok"));

        let canonical = inject_bootstrap(html, &s, None, true, false);
        assert!(
            canonical.contains("window._AMUX_LEGACY_PORT=0"),
            "a document served on the canonical port must report legacy 0, or every \
             already-migrated client is told to migrate: {canonical}"
        );

        let from_legacy = inject_bootstrap(html, &s, Some(8822), true, false);
        assert!(
            from_legacy.contains("window._AMUX_LEGACY_PORT=8822"),
            "a document served on the retired port must say so — this is the ONLY \
             signal the installed PWA can ever receive: {from_legacy}"
        );
        // The canonical port has to travel with it: the client builds the target
        // origin from its own hostname plus this number, so a LAN or tailscale
        // client is sent somewhere that exists rather than to `localhost`.
        assert!(
            from_legacy.contains(&format!(
                "window._AMUX_CANONICAL_PORT={}",
                crate::legacy_port::canonical_port()
            )),
            "{from_legacy}"
        );
    }

    #[test]
    fn missing_markers_serve_untouched() {
        let html = "<head>no markers</head>";
        assert_eq!(inject_bootstrap(html, &state(None), None, false, false), html);
    }

    async fn shell(app: &Router, uri: &str, cookie: Option<&str>, peer: Option<&str>) -> String {
        use tower::ServiceExt;
        let mut builder = axum::http::Request::builder().uri(uri);
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, cookie);
        }
        let mut request = builder.body(axum::body::Body::empty()).unwrap();
        if let Some(peer) = peer {
            let addr: SocketAddr = format!("{peer}:50000").parse().unwrap();
            request.extensions_mut().insert(ConnectInfo(addr));
        }
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn owner_bearer_is_not_bootstrapped_to_remote_or_revoked_member_shells() {
        let app = routes().with_state(state(Some("tok123")));

        let remote = shell(&app, "https://remote-node.example/", None, None).await;
        assert!(remote.contains("window._AMUX_AUTH_TOKEN=\"\""), "{remote}");

        let local = shell(
            &app,
            "https://desktop.tailnet.example/",
            None,
            Some("127.0.0.1"),
        )
        .await;
        assert!(
            local.contains("window._AMUX_AUTH_TOKEN=\"tok123\""),
            "{local}"
        );

        // Deleting a member removes the DB row but their HttpOnly cookie stays
        // in the browser. Even on the owner's machine that stale cookie must
        // not change roles on reload and inherit the owner credential.
        let revoked = shell(
            &app,
            "https://desktop.tailnet.example/",
            Some("amux_member=revoked-invite-token"),
            Some("127.0.0.1"),
        )
        .await;
        assert!(
            revoked.contains("window._AMUX_AUTH_TOKEN=\"\""),
            "{revoked}"
        );
        assert!(
            !revoked.contains("window._AMUX_AUTH_TOKEN=\"tok123\""),
            "{revoked}"
        );

        // A remote owner can still authenticate explicitly. Exchange the URL
        // token for an HttpOnly cookie before serving any credential-bearing
        // HTML, so the service worker's canonical `/` cache and reload retain
        // the owner session without retaining the URL token.
        use tower::ServiceExt;
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("https://remote-node.example/?_token=tok123")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/api/_clear_sw");
        let set_cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(
            set_cookie.contains("HttpOnly") && set_cookie.contains("Secure"),
            "{set_cookie}"
        );
        assert!(
            !set_cookie.contains("tok123"),
            "the raw bearer must not be copied into the cookie"
        );
        let owner_cookie = set_cookie.split(';').next().unwrap();
        let explicit = shell(
            &app,
            "https://remote-node.example/",
            Some(owner_cookie),
            None,
        )
        .await;
        assert!(
            explicit.contains("window._AMUX_AUTH_TOKEN=\"tok123\""),
            "{explicit}"
        );
    }

    /// AF-61: the GET-only version of this test passed for months while every
    /// NON-GET to an unknown /api path got a bare 405 with an empty body —
    /// axum's method router answering before the JSON-404 branch was reached.
    /// Measured: 9 `POST /api/board/{id}/backlog` rows from two lanes, a route
    /// that never existed, each given nothing to act on. A test that exercises
    /// only the method that already worked cannot fail on the one that did not.
    #[tokio::test]
    async fn unknown_api_path_is_a_json_404_for_every_method_not_just_get() {
        use tower::ServiceExt;
        for m in ["POST", "PATCH", "DELETE", "PUT", "GET"] {
            let app = routes().with_state(state(Some("tok")));
            let res = app
                .oneshot(
                    axum::http::Request::builder()
                        .method(m)
                        // The real specimen, not a convenient one.
                        .uri("/api/board/AF-49/backlog")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{m} must 404, not 405");
            assert_eq!(
                res.headers()
                    .get(header::CONTENT_TYPE)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "application/json",
                "{m} must get JSON a caller can parse"
            );
        }
        // A non-GET to an unknown NON-api path must still NOT get the SPA shell:
        // handing back HTML for a POST would be worse than the 405 it replaces.
        let app = routes().with_state(state(Some("tok")));
        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/some/client/route")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "no SPA shell for a POST"
        );
    }

    /// A caching proxy in front must never store the shell: it can carry the
    /// owner bearer, and a missing file's name must not get it at all.
    #[tokio::test]
    async fn the_shell_is_never_cached_and_a_missing_file_is_a_404() {
        use tower::ServiceExt;
        let app = routes().with_state(state(Some("tok123")));
        let get = |uri: &str| {
            let mut r = axum::http::Request::builder().uri(uri).body(axum::body::Body::empty()).unwrap();
            r.extensions_mut().insert(ConnectInfo("127.0.0.1:50000".parse::<SocketAddr>().unwrap()));
            app.clone().oneshot(r)
        };
        for uri in ["https://amux.example.com/", "https://amux.example.com/some/route"] {
            let res = get(uri).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
            assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store", "{uri}");
            assert_eq!(res.headers()[header::VARY], "Cookie", "{uri}");
        }
        // The iPhone app keeps its own copy, signed in; anyone else by that name is not.
        const APP: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X) AppleWebKit/605.1.15 AmuxApp/412";
        for (peer, want) in [("127.0.0.1:50000", "private, no-cache"), ("203.0.113.9:50000", "no-store")] {
            let mut r = axum::http::Request::builder().uri("https://amux.example.com/").header(header::USER_AGENT, APP).body(axum::body::Body::empty()).unwrap();
            r.extensions_mut().insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            let res = app.clone().oneshot(r).await.unwrap();
            assert_eq!(res.headers()[header::CACHE_CONTROL], want, "{peer}");
        }
        for uri in ["https://amux.example.com/x/a.css", "https://amux.example.com/old-icon.png"] {
            let res = get(uri).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            assert!(!String::from_utf8_lossy(&body).contains("tok123"), "{uri}");
        }
    }

    /// A tunnel (cloudflared, ngrok, Caddy) connects from loopback. Its
    /// forwarding headers say the browser is elsewhere, so the shell it
    /// relays must not carry the owner bearer.
    #[tokio::test]
    async fn a_shell_relayed_through_a_loopback_proxy_withholds_the_owner_bearer() {
        use tower::ServiceExt;
        let app = routes().with_state(state(Some("tok123")));
        for (name, value) in [
            ("cf-connecting-ip", "203.0.113.7"),
            ("x-forwarded-for", "203.0.113.7"),
            ("x-real-ip", "203.0.113.7"),
            ("forwarded", "for=203.0.113.7"),
        ] {
            let mut request = axum::http::Request::builder()
                .uri("https://amux.example.com/")
                .header(name, value)
                .body(axum::body::Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo("127.0.0.1:50000".parse::<SocketAddr>().unwrap()));
            let res = app.clone().oneshot(request).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{name}");
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(!body.contains("tok123"), "{name}: owner bearer leaked through a relay");
            assert!(body.contains("window._AMUX_AUTH_WITHHELD=true;"), "{name}");
        }
        // The same loopback peer with no relay header is still this machine.
        let local = shell(&app, "https://amux.example.com/", None, Some("127.0.0.1")).await;
        assert!(local.contains("window._AMUX_AUTH_TOKEN=\"tok123\""), "{local}");
    }

    /// The owner behind Cloudflare Access: the tunnel relays the shell from
    /// loopback, and Access forwards its signed assertion. A verified one gets
    /// the owner shell and the HttpOnly session at once, with no redirect for a
    /// PWA's service worker to cache; a forged or foreign one stays withheld.
    #[tokio::test]
    async fn a_verified_cloudflare_access_sign_in_gets_the_owner_shell_and_session() {
        use super::cf_access::tests as cf;
        use tower::ServiceExt;
        super::cf_access::install_for_test(cf::cfg("owner@example.com"), cf::keys("k1"));
        let app = routes().with_state(state(Some("tok123")));
        let ask = |assertion: String| {
            let app = app.clone();
            async move {
                let mut request = axum::http::Request::builder()
                    .uri("https://amux.example.com/")
                    .header("cf-connecting-ip", "203.0.113.7")
                    .header("cf-access-jwt-assertion", assertion)
                    .body(axum::body::Body::empty())
                    .unwrap();
                request
                    .extensions_mut()
                    .insert(ConnectInfo("127.0.0.1:50000".parse::<SocketAddr>().unwrap()));
                let res = app.oneshot(request).await.unwrap();
                assert_eq!(res.status(), StatusCode::OK, "the shell itself, never a redirect");
                let cookie = res.headers().get(header::SET_COOKIE).map(|v| v.to_str().unwrap().to_string());
                let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
                (cookie, String::from_utf8_lossy(&body).into_owned())
            }
        };
        let good = cf::token("k1", cf::claims(cf::ISS, "aud-tag", "owner@example.com", 600));
        let (cookie, body) = ask(good).await;
        let cookie = cookie.expect("a verified sign-in sets the owner session");
        assert!(cookie.starts_with("__Host-amux_owner=") && cookie.contains("HttpOnly"), "{cookie}");
        // It lasts no longer than the Access session (the token has 600 s left).
        let max_age: i64 = cookie.split("Max-Age=").nth(1).and_then(|v| v.split(';').next()).unwrap().parse().unwrap();
        assert!((1..=600).contains(&max_age), "the owner cookie outlives the Access session: {cookie}");
        assert!(body.contains("window._AMUX_AUTH_TOKEN=\"tok123\""), "owner bootstrap");
        assert!(!body.contains("window._AMUX_AUTH_WITHHELD=true;"));
        // The cookie it set is the one later loads present.
        let again = shell(&app, "https://amux.example.com/", Some(cookie.split(';').next().unwrap()), Some("127.0.0.1")).await;
        assert!(again.contains("window._AMUX_AUTH_TOKEN=\"tok123\""));

        for bad in [
            cf::token("k1", cf::claims(cf::ISS, "aud-tag", "intruder@example.com", 600)),
            cf::token("k1", cf::claims(cf::ISS, "other-app", "owner@example.com", 600)),
            cf::token("k9", cf::claims(cf::ISS, "aud-tag", "owner@example.com", 600)),
            "forged".to_string(),
        ] {
            let (cookie, body) = ask(bad).await;
            assert!(cookie.is_none(), "no session for a bad assertion");
            assert!(!body.contains("tok123"), "owner bearer leaked");
            assert!(body.contains("window._AMUX_AUTH_WITHHELD=true;"));
        }
    }

    /// Anything under the public-link prefix that is not a canonical link is a
    /// 404, never the dashboard shell: a proxy that opens `/pub/*` to everyone
    /// (case-insensitively, as Cloudflare Access does) must not open the shell.
    #[tokio::test]
    async fn non_link_paths_under_pub_are_404_not_the_shell() {
        use tower::ServiceExt;
        let app = routes().with_state(state(Some("tok123")));
        for uri in ["/pub", "/pub/", "/PUB/", "/Pub", "/pUb/x/", "/PUB/0123456789abcdef0123456789abcdef/"] {
            let mut request = axum::http::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo("127.0.0.1:50000".parse::<SocketAddr>().unwrap()));
            let res = app.clone().oneshot(request).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(!body.contains("tok123") && !body.contains("<!DOCTYPE"), "{uri}: {body}");
        }
        // Paths that merely start with the letters are untouched.
        let shell_page = shell(&app, "/public", None, Some("127.0.0.1")).await;
        assert!(shell_page.contains("AMUX-BOOTSTRAP"), "/public still falls back to the shell");
    }

    #[tokio::test]
    async fn unknown_api_path_is_a_json_404_not_the_spa_shell() {
        use tower::ServiceExt;
        let app = routes().with_state(state(Some("tok")));
        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/definitely-not-a-route?x=1")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap(),
            "application/json"
        );
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v, serde_json::json!({ "error": "not found" }));

        // Non-API unknown paths still get the SPA shell (client routing).
        let res = routes()
            .with_state(state(Some("tok")))
            .oneshot(
                axum::http::Request::builder()
                    .uri("/some/client/route")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let ct = res
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.starts_with("text/html"), "{ct}");
    }
}
