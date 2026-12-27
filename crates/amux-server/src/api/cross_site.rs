//! Refuse state-changing requests a browser sends on behalf of another site.
//!
//! On an amux Cloud server the API is authorized by the cloud door's cookie
//! (`AMUX_AUTH_TOKEN=none` behind Caddy), and that cookie is `SameSite=Lax`.
//! Every customer server lives under amux.io, so to a browser
//! `tailspin.amux.io` and `sandbox.amux.io` are the SAME site: a page on one
//! could make the owner's browser POST to the other's /api/ with the door
//! cookie attached, and amux acted on it (2026-10-25: no Origin or Sec-Fetch
//! check existed anywhere). A body-less POST such as an approve or a stop needs
//! no CORS preflight, and a WebSocket handshake is never subject to CORS.
//!
//! The rule is about what a BROWSER says: `Sec-Fetch-Site: cross-site` or
//! `same-site` on a write (or a WebSocket upgrade) is refused; when that header
//! is absent, an `Origin` that is not this server's own is refused. A request
//! with neither header is not a browser acting for a page (the CLI, workers,
//! webhooks, the native apps) and passes, as before. A sign-in cookie does not change
//! that: the iPhone's share extension writes with the owner's and names no origin
//! (ios/AmuxShare), and a cloud server's door adds the member's to a script's request.
//!
//! A sign-in cookie sent twice is settled before anything reads it: the one that signs
//! somebody in stays and the rest are dropped. Cookies ignore ports, so any page on this
//! machine can plant one beside the real one, and refusing the pair let such a page lock a
//! person out of amux until they cleared their cookies (mixpeek-security, 2026-12-26). Two
//! that sign in two DIFFERENT people are still refused: nothing says whose request it is.
//!
//! `/pub/` and `/app/` are exempt: they relay to apps whose own requests are the
//! app's business, and they never carry the owner's authority.
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Each value is looked up, so a request may not name thousands. Chrome keeps about 180
/// cookies for a site, so no browser's own sign-in falls past this.
const MOST_VALUES: usize = 200;

/// The different values the request sends for the cookie `name`, in order. An empty one
/// signs nobody in and nothing reads it.
fn values_sent(headers: &HeaderMap, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')) {
        if let Some((k, v)) = v.trim().split_once('=') {
            if k == name && !v.is_empty() && out.len() < MOST_VALUES && !out.iter().any(|o| o == v) {
                out.push(v.to_string());
            }
        }
    }
    out
}

/// Leaves `value` as the request's one cookie called `name`.
fn keep_only(headers: &mut HeaderMap, name: &str, value: &str) {
    let mut kept = false;
    let fields: Vec<HeaderValue> = headers.get_all(header::COOKIE).iter().filter_map(|field| {
        // Nothing reads a field that is not text, so it cannot carry a sign-in.
        let Ok(text) = field.to_str() else { return Some(field.clone()) };
        let parts: Vec<&str> = text.split(';').map(str::trim).filter(|part| match part.split_once('=') {
            Some((k, v)) if k == name => v == value && !std::mem::replace(&mut kept, true),
            _ => !part.is_empty(),
        }).collect();
        if parts.is_empty() { None } else { HeaderValue::from_str(&parts.join("; ")).ok() }
    }).collect();
    headers.remove(header::COOKIE);
    for field in fields {
        headers.append(header::COOKIE, field);
    }
}

/// Which of several values to keep. `whose` answers, for each, who it signs in.
/// None when they sign in different people. When none signs anybody in the first
/// stays, so a session that has ended still reads as one that ended.
fn genuine(values: &[String], whose: &[Option<String>]) -> Option<String> {
    let mut live = values.iter().zip(whose).filter_map(|(v, w)| w.as_ref().map(|w| (v, w)));
    let Some((value, who)) = live.next() else { return values.first().cloned() };
    live.all(|(_, w)| w == who).then(|| value.clone())
}

/// Settles a sign-in cookie sent more than once. False when two of them sign in
/// different people; the headers are then as they came.
async fn settle_sign_ins(state: &super::AppState, headers: &mut HeaderMap) -> bool {
    use super::{org::MEMBER_COOKIE, static_files::OWNER_COOKIE};
    for name in [OWNER_COOKIE, MEMBER_COOKIE] {
        let values = values_sent(headers, name);
        if values.len() < 2 {
            continue;
        }
        let mut whose = Vec::with_capacity(values.len());
        for value in &values {
            whose.push(if name == MEMBER_COOKIE {
                super::org::member_of_token(state, value).await
            } else {
                let mut one = HeaderMap::new();
                if let Ok(v) = HeaderValue::from_str(&format!("{name}={value}")) {
                    one.insert(header::COOKIE, v);
                }
                super::owner_sessions::current(state, &one).map(|_| "owner".to_string())
            });
        }
        let Some(keep) = genuine(&values, &whose) else { return false };
        tracing::warn!(cookie = name, measured = true, n_considered = values.len(),
            verdict = "planted_sign_in_cookie_dropped", "a sign-in cookie came more than once; the one that signs somebody in was kept");
        keep_only(headers, name, &keep);
    }
    true
}

/// Why a request is refused, or None to let it through.
pub(crate) fn refusal(method: &Method, path: &str, authority: Option<&str>, headers: &HeaderMap) -> Option<&'static str> {
    if path.starts_with("/pub/") || path.starts_with("/app/") {
        return None;
    }
    browser_refusal(method, authority, headers)
}

/// The same rule with no path exempt: why a browser's write or WebSocket
/// upgrade was sent for a page of another origin, or None. The apps listener
/// applies it to apps inside amux, whose session cookie names the person who
/// opened them (apps_origin.rs).
pub(crate) fn browser_refusal(method: &Method, authority: Option<&str>, headers: &HeaderMap) -> Option<&'static str> {
    let upgrade = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let writes = !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    if !writes && !upgrade {
        return None;
    }
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        return match site.trim().to_ascii_lowercase().as_str() {
            "cross-site" => Some("cross-site"),
            "same-site" => Some("same-site"),
            _ => None, // same-origin, none (typed URL, bookmark)
        };
    }
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok())?.trim();
    if origin.eq_ignore_ascii_case("null") {
        return Some("opaque-origin");
    }
    // HTTP/2 carries the host as :authority (in the URI), not a Host header.
    let own = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .or(authority)
        .map(|h| h.split(',').next().unwrap_or("").trim())
        .unwrap_or("");
    match authority_of(origin) {
        Some(o) if same_authority(&o, own, origin.starts_with("https://")) => None,
        _ => Some("foreign-origin"),
    }
}

/// `https://Host:port` -> `host:port` (lowercase), None if not an http(s) origin.
fn authority_of(origin: &str) -> Option<String> {
    let rest = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://"))?;
    let a = rest.split('/').next().unwrap_or("");
    (!a.is_empty()).then(|| a.to_ascii_lowercase())
}

/// Same host and port, filling in the scheme's default port on either side.
fn same_authority(origin: &str, own: &str, https: bool) -> bool {
    let default = if https { "443" } else { "80" };
    let split = |a: &str| -> (String, String) {
        let a = a.to_ascii_lowercase();
        match a.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && !a.ends_with(']') && p.bytes().all(|b| b.is_ascii_digit()) => (h.to_string(), p.to_string()),
            _ => (a.clone(), default.to_string()),
        }
    };
    !own.is_empty() && split(origin) == split(own)
}

/// Marks a request whose sign-in cookies name two different people.
#[derive(Clone)]
struct TwoPeople;

/// The outermost layer: org.rs reads the member cookie before any other, so a planted
/// one has to be gone by then. `guard` refuses what this marks, inside the request log.
pub(crate) async fn settle(State(state): State<super::AppState>, mut req: Request, next: Next) -> Response {
    if !settle_sign_ins(&state, req.headers_mut()).await {
        req.extensions_mut().insert(TwoPeople);
    }
    next.run(req).await
}

pub(crate) async fn guard(req: Request, next: Next) -> Response {
    let one_person = req.extensions().get::<TwoPeople>().is_none();
    let mut why = refusal(req.method(), req.uri().path(), req.uri().authority().map(|a| a.as_str()), req.headers());
    if !one_person && !req.uri().path().starts_with("/pub/") && !req.uri().path().starts_with("/app/") {
        why = Some("two-people-signed-in");
    }
    if let Some(site) = why {
        tracing::warn!(method = %req.method(), path = %req.uri().path(), site, measured = true, n_considered = 1,
            verdict = "cross_site_request_refused",
            "a request that another site may have sent, or that carries two sign-ins, was refused");
        if site == "two-people-signed-in" {
            return (StatusCode::FORBIDDEN, [(header::CONTENT_TYPE, "application/json")],
                r#"{"error":"this browser is signed in to amux as two different people. Clear this site's cookies and sign in again.","code":"sign_in_cookie_twice"}"#).into_response();
        }
        return (StatusCode::FORBIDDEN, [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"cross-site request refused: open amux at its own address and try again"}"#).into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.insert(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
        }
        m
    }

    #[test]
    fn the_decision_table() {
        let post = Method::POST;
        let api = "/api/page-links/x/approve";
        // A browser on another site, or another origin of the same site.
        assert_eq!(refusal(&post, api, None, &h(&[("sec-fetch-site", "cross-site")])), Some("cross-site"));
        assert_eq!(refusal(&post, api, None, &h(&[("sec-fetch-site", "same-site")])), Some("same-site"));
        assert_eq!(refusal(&Method::DELETE, api, None, &h(&[("sec-fetch-site", "same-site")])), Some("same-site"));
        // The dashboard itself, and a typed URL.
        assert_eq!(refusal(&post, api, None, &h(&[("sec-fetch-site", "same-origin")])), None);
        assert_eq!(refusal(&post, api, None, &h(&[("sec-fetch-site", "none")])), None);
        // No browser headers: the CLI, a worker, a webhook, a native app.
        assert_eq!(refusal(&post, api, None, &HeaderMap::new()), None);
        // Reads pass; a WebSocket handshake is checked like a write.
        assert_eq!(refusal(&Method::GET, api, None, &h(&[("sec-fetch-site", "cross-site")])), None);
        assert_eq!(refusal(&Method::GET, "/api/rt", None, &h(&[("upgrade", "websocket"), ("sec-fetch-site", "same-site")])), Some("same-site"));
        assert_eq!(refusal(&Method::GET, "/api/rt", None, &h(&[("upgrade", "websocket"), ("origin", "https://tailspin.amux.io"), ("host", "sandbox.amux.io")])), Some("foreign-origin"));
        // Without Sec-Fetch-Site, Origin decides.
        assert_eq!(refusal(&post, api, None, &h(&[("origin", "https://sandbox.amux.io"), ("host", "sandbox.amux.io")])), None);
        assert_eq!(refusal(&post, api, None, &h(&[("origin", "https://sandbox.amux.io"), ("host", "127.0.0.1:8824"), ("x-forwarded-host", "sandbox.amux.io")])), None);
        assert_eq!(refusal(&post, api, None, &h(&[("origin", "https://tailspin.amux.io"), ("host", "sandbox.amux.io")])), Some("foreign-origin"));
        assert_eq!(refusal(&post, api, None, &h(&[("origin", "https://sandbox.amux.io:8443"), ("host", "sandbox.amux.io")])), Some("foreign-origin"));
        assert_eq!(refusal(&post, api, None, &h(&[("origin", "null"), ("host", "sandbox.amux.io")])), Some("opaque-origin"));
        assert_eq!(refusal(&post, api, None, &h(&[("origin", "https://localhost:8824"), ("host", "localhost:8824")])), None);
        // HTTP/2: no Host header, the authority comes from the URI.
        assert_eq!(refusal(&post, api, Some("sandbox.amux.io"), &h(&[("origin", "https://sandbox.amux.io")])), None);
        assert_eq!(refusal(&post, api, Some("sandbox.amux.io"), &h(&[("origin", "https://other.amux.io")])), Some("foreign-origin"));
        // The iPhone's share extension, and a script behind a cloud door: a sign-in, no origin.
        for one in ["__Host-amux_owner=abc", "amux_member=abc"] {
            assert_eq!(refusal(&post, api, None, &h(&[("cookie", one)])), None, "{one}");
        }
        assert_eq!(refusal(&Method::GET, api, None, &h(&[("cookie", "amux_member=a; __Host-amux_owner=b; x_amux_member=c")])), None);
        // Relays to apps are the app's business.
        assert_eq!(refusal(&post, "/pub/abc/form", None, &h(&[("sec-fetch-site", "cross-site")])), None);
        assert_eq!(refusal(&post, "/app/abc/form", None, &h(&[("sec-fetch-site", "same-site")])), None);
    }

    #[test]
    fn the_genuine_sign_in_is_the_one_kept() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let who = |x: &[&str]| x.iter().map(|s| (!s.is_empty()).then(|| s.to_string())).collect::<Vec<_>>();
        assert_eq!(genuine(&v(&["junk", "real"]), &who(&["", "ann"])), Some("real".into()));
        assert_eq!(genuine(&v(&["old", "new"]), &who(&["ann", "ann"])), Some("old".into()), "one person twice is one person");
        assert_eq!(genuine(&v(&["ended", "junk"]), &who(&["", ""])), Some("ended".into()));
        assert_eq!(genuine(&v(&["a", "b"]), &who(&["ann", "bob"])), None);

        let mut m = h(&[("cookie", "amux_member=junk; theme=dark; amux_member=real")]);
        m.append(header::COOKIE, "amux_member=junk".parse().unwrap());
        m.append(header::COOKIE, "amux_member=real; x_amux_member=c".parse().unwrap());
        assert_eq!(values_sent(&m, "amux_member"), v(&["junk", "real"]));
        keep_only(&mut m, "amux_member", "real");
        let left: Vec<&str> = m.get_all(header::COOKIE).iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(left, ["theme=dark; amux_member=real", "x_amux_member=c"]);
        let many = (0..5000).map(|i| format!("amux_member={i}")).collect::<Vec<_>>().join("; ");
        assert_eq!(values_sent(&h(&[("cookie", &many)]), "amux_member").len(), MOST_VALUES);
    }
}
