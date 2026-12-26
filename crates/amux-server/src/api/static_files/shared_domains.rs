//! The domains list in Settings: one place to give any part of amux that the
//! public can open an address of its own (owner, 2026-12-25: "configure domain
//! names in a repeatable way (scheduling, apps, etc.)").
//!
//! An app keeps its domains on its own link (domains.rs); this list shows them
//! too. Everything else, a booking page or the analytics address, has no link,
//! so its domains live in `~/.amux/domains.json`: a host, what it opens (`use`),
//! and for a booking page the name in its address (`cal.example.com/ada/30`).
//! A new use is one arm in `inside`.
//!
//! The service that makes certificates, the apps listener that answers and the
//! rules for a hostname are domains.rs's. A private machine is the same as a
//! public one from here on: `cloud/domains/deploy.sh tunnel` gives it a public
//! origin.
//!
//! Only a person adds a domain. A worker's request is kept as asked for.
use super::domains::{ask_service, manual, owner_of, parse_host, service, suffix, Domain};
use super::public_links::{self, bad, person_of};
use super::{app_relay, AppState};
use axum::body::Body;
use axum::extract::{Path as AxPath, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tower::ServiceExt;

pub(crate) const SCHEDULING: &str = "scheduling";
pub(crate) const ANALYTICS: &str = "analytics";
pub(crate) const SIGNATURES: &str = "signatures";
/// Everything shared with a public link: apps, APIs, sites and files with no domain of their own.
pub(crate) const LINKS: &str = "links";
const USES: [&str; 4] = [SCHEDULING, ANALYTICS, SIGNATURES, LINKS];
const MAX: usize = 50;
/// Answered on every domain here, so amux can tell a name that reaches it from one that does not.
const PROOF_PATH: &str = "/.well-known/amux-domain";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct Entry {
    #[serde(flatten)]
    pub domain: Domain,
    #[serde(rename = "use")]
    pub used_for: String,
    /// The name in a booking page's address: `ada` in `cal.example.com/ada/30`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// A worker asked for it and nobody has said yes: it opens nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asked: bool,
}

fn file(home: &Path) -> std::path::PathBuf {
    home.join("domains.json")
}

pub(crate) fn load(home: &Path) -> Vec<Entry> {
    let Ok(t) = std::fs::read_to_string(file(home)) else { return vec![] };
    serde_json::from_str::<Value>(&t).and_then(|v| serde_json::from_value(v["domains"].clone())).unwrap_or_else(|e| {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "domains_file_unreadable", "the domains list could not be read; none of them open");
        vec![]
    })
}

type Fail = (StatusCode, String);
fn update<T>(home: &Path, f: impl FnOnce(&mut Vec<Entry>) -> Result<T, Fail>) -> Result<T, Fail> {
    static ONE: Mutex<()> = Mutex::new(());
    let _g = ONE.lock().unwrap_or_else(|e| e.into_inner());
    // A file that is there and cannot be read is never written over.
    if let Ok(t) = std::fs::read_to_string(file(home)) {
        serde_json::from_str::<Value>(&t).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "the domains list on this server is damaged; nothing was changed".to_string()))?;
    }
    let mut all = load(home);
    let r = f(&mut all)?;
    let text = serde_json::to_string_pretty(&json!({ "domains": all })).unwrap_or_default();
    public_links::write_atomic(&file(home), &text).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("the domains list could not be saved: {e}")))?;
    Ok(r)
}

/// Whether this list holds `host`, so an app cannot take it too.
pub(crate) fn holds(home: &Path, host: &str) -> bool {
    load(home).iter().any(|e| e.domain.host == host)
}

/// The working address for `used_for`: `https://<host>`, and the name on it.
pub(crate) fn live(home: &Path, used_for: &str) -> Option<(String, String)> {
    load(home).into_iter().find(|e| e.used_for == used_for && !e.asked && e.domain.status == "active").map(|e| (format!("https://{}", e.domain.host), e.name))
}

fn clean_name(raw: &str) -> Result<String, String> {
    let n = raw.trim().trim_matches('/').to_ascii_lowercase();
    if n.len() > 60 || !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') || ["a", "m", "api", "poll", "pub"].contains(&n.as_str()) {
        return Err("the name in the address uses letters, numbers and dashes".into());
    }
    Ok(n)
}

// ── Does it reach this amux? ────────────────────────────────────────────────

fn proof() -> &'static str {
    static P: OnceLock<String> = OnceLock::new();
    P.get_or_init(|| public_links::new_id().unwrap_or_default())
}

/// Open the domain from here the way a visitor would.
async fn reaches(host: &str) -> bool {
    let Ok(c) = reqwest::Client::builder().timeout(Duration::from_secs(6)).redirect(reqwest::redirect::Policy::none()).build() else { return false };
    match c.get(format!("https://{host}{PROOF_PATH}")).send().await {
        Ok(r) if r.status().is_success() => r.text().await.is_ok_and(|t| !t.is_empty() && t == proof()),
        _ => false,
    }
}

/// What the service says about a domain, checked by opening it. The second
/// value is the status to keep: one failed look never turns a working domain off.
async fn look(home: &Path, e: &Entry) -> (Value, String) {
    let host = &e.domain.host;
    let mut seen = match ask_service(home, Method::GET, host, "").await {
        None => manual(host),
        Some(Ok(v)) => v,
        Some(Err(f)) => json!({ "status": if f.status == StatusCode::NOT_FOUND { "error" } else { e.domain.status.as_str() }, "detail": f.message, "managed": false, "records": [] }),
    };
    let status = seen["status"].as_str().unwrap_or("").to_string();
    if status == "manual" && reaches(host).await {
        seen["status"] = json!("active");
        return (seen, "active".into());
    }
    if status == "active" && !reaches(host).await {
        tracing::warn!(host, measured = true, n_considered = 1, verdict = "domain_not_reaching", "a domain has its certificate, and opening it did not reach this amux");
        seen["status"] = json!("unreachable");
        seen["detail"] = json!("The domain is set up, but opening it did not reach this amux. On a private machine, check that its tunnel is running.");
        // New, it is not used in links yet. In use, it stays.
        return (seen, if e.domain.status == "active" { "active".into() } else { "unreachable".into() });
    }
    (seen, status)
}

fn row(e: &Entry, seen: &Value) -> Value {
    let path = if e.name.is_empty() { String::new() } else { format!("{}/", e.name) };
    json!({ "host": e.domain.host, "url": format!("https://{}/{path}", e.domain.host), "use": e.used_for, "name": e.name, "asked": e.asked,
        "added_by": e.domain.added_by, "added_at": e.domain.added_at,
        "status": if e.asked { "asked" } else { seen["status"].as_str().unwrap_or(&e.domain.status) }, "detail": seen["detail"], "managed": seen["managed"],
        "records": seen["records"].as_array().cloned().unwrap_or_default() })
}

// ── The API ─────────────────────────────────────────────────────────────────

/// `GET /api/domains`: every domain here, an app's included, and what is left to do for it.
pub(crate) async fn list(State(_): State<AppState>) -> Response {
    let home = crate::config::amux_home();
    let mine = load(&home);
    let seen: Vec<(Value, String)> = futures::future::join_all(mine.iter().map(|e| {
        let home = home.clone();
        async move { if e.asked { (Value::Null, e.domain.status.clone()) } else { look(&home, e).await } }
    })).await;
    let news: Vec<(String, String)> = mine.iter().zip(&seen).filter(|(e, (_, s))| e.domain.status != *s).map(|(e, (_, s))| (e.domain.host.clone(), s.clone())).collect();
    if !news.is_empty() {
        let saved = update(&home, |all| {
            for e in all.iter_mut() {
                if let Some((_, s)) = news.iter().find(|(h, _)| *h == e.domain.host) {
                    e.domain.status = s.clone();
                }
            }
            Ok(())
        });
        tracing::info!(changed = ?news, saved = saved.is_ok(), measured = true, n_considered = mine.len(), verdict = "domain_status", "domains changed state");
    }
    let mut rows: Vec<Value> = mine.iter().zip(&seen).map(|(e, (v, _))| row(e, v)).collect();
    let links = public_links::load(&home);
    let theirs = futures::future::join_all(links.iter().map(|l| super::domains::rows(&home, l))).await;
    for (l, seen) in links.iter().zip(theirs) {
        let app = json!({ "id": l.id, "title": l.title });
        rows.extend(seen.into_iter().map(|mut v| { v["use"] = json!("app"); v["app"] = app.clone(); v }));
        // Its worker asked, and nobody has said yes. One still waiting to be public is decided in Apps.
        for h in l.domains_requested.iter().filter(|_| l.is_live()) {
            rows.push(json!({ "host": h, "url": format!("https://{h}/"), "use": "app", "status": "asked", "asked": true, "added_by": l.worker_of(), "app": app, "records": [] }));
        }
    }
    let n = rows.len();
    Json(json!({ "domains": rows, "service": service(&home).is_some(), "suffix": suffix(&home), "measured": true, "n_considered": n })).into_response()
}

#[derive(Deserialize)]
pub(crate) struct AddBody {
    host: String,
    #[serde(rename = "use")]
    used_for: String,
    #[serde(default)]
    name: String,
}

fn only_a_person(host: &str) -> Response {
    tracing::warn!(host, measured = true, n_considered = 1, verdict = "domain_refused", "a domain change came from something other than a signed-in person");
    bad(StatusCode::FORBIDDEN, "only the owner, signed in to the dashboard, can change domains")
}

/// `POST /api/domains {"host", "use", "name"}`. From a worker it is kept as asked for.
pub(crate) async fn add(State(state): State<AppState>, headers: HeaderMap, body: Option<Json<AddBody>>) -> Response {
    let Some(Json(b)) = body else { return bad(StatusCode::BAD_REQUEST, "send {\"host\": \"cal.example.com\", \"use\": \"scheduling\"}") };
    let home = crate::config::amux_home();
    let host = match parse_host(&home, &b.host) { Ok(h) => h, Err(e) => return bad(StatusCode::BAD_REQUEST, &e) };
    if !USES.contains(&b.used_for.as_str()) {
        return bad(StatusCode::BAD_REQUEST, "a domain opens \"scheduling\", \"analytics\", \"signatures\" or \"links\"; one app's domain is added at /api/page-links/<id>/domains");
    }
    let name = match clean_name(if b.used_for == SCHEDULING { &b.name } else { "" }) { Ok(n) => n, Err(e) => return bad(StatusCode::BAD_REQUEST, &e) };
    let person = person_of(&state, &headers);
    let Some(by) = person.clone().or_else(|| crate::api::email::hdr_lane(&headers)) else { return only_a_person(&host) };
    let e = Entry { domain: Domain { host: host.clone(), added_by: by, added_at: crate::config::now_f64() as i64, ..Default::default() }, used_for: b.used_for, name, asked: person.is_none() };
    match attach(&home, e).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err((s, why)) => bad(s, &why),
    }
}

async fn attach(home: &Path, mut e: Entry) -> Result<Value, Fail> {
    let host = e.domain.host.clone();
    let free = |all: &[Entry]| -> Result<(), Fail> {
        if owner_of(&public_links::load(home), &host).is_some() {
            return Err((StatusCode::CONFLICT, "an app here already uses that domain".into()));
        }
        // Asking again, or for something else, must not change one that is on.
        if all.iter().any(|x| x.domain.host == host && !x.asked && (e.asked || x.used_for != e.used_for)) {
            return Err((StatusCode::CONFLICT, "that domain is already used here; remove it first".into()));
        }
        if all.len() >= MAX && !all.iter().any(|x| x.domain.host == host) {
            return Err((StatusCode::BAD_REQUEST, format!("this amux can have at most {MAX} domains")));
        }
        Ok(())
    };
    free(&load(home))?;
    let seen = if e.asked { Value::Null } else {
        match ask_service(home, Method::PUT, &host, "").await {
            None => manual(&host),
            Some(Ok(v)) => v,
            Some(Err(f)) => return Err((f.status, f.message)),
        }
    };
    e.domain.status = match seen["status"].as_str() {
        // Not used in links until opening it has worked (`look`).
        Some("active") => "certificate".into(),
        s => s.unwrap_or("").into(),
    };
    let kept = update(home, |all| {
        free(all)?;
        all.retain(|x| x.domain.host != host);
        all.push(e.clone());
        Ok(())
    });
    if let Err(why) = kept {
        if !e.asked && !holds(home, &host) {
            let given_back = matches!(ask_service(home, Method::DELETE, &host, "").await, Some(Ok(_)));
            tracing::warn!(host, given_back, measured = true, n_considered = 1, verdict = "domain_not_kept", "the domain was not added, so its certificate request was withdrawn");
        }
        return Err(why);
    }
    tracing::warn!(host, used_for = %e.used_for, by = %e.domain.added_by, asked = e.asked, measured = true, n_considered = 1, verdict = if e.asked { "domain_asked" } else { "domain_added" }, "a domain was added to the list");
    Ok(row(&e, &seen))
}

/// `POST /api/domains/<host>`: say yes to one a worker asked for, or check it again now.
pub(crate) async fn check(State(state): State<AppState>, headers: HeaderMap, AxPath(host): AxPath<String>) -> Response {
    let Some(person) = person_of(&state, &headers) else { return only_a_person(&host) };
    let home = crate::config::amux_home();
    let Some(mut e) = load(&home).into_iter().find(|e| e.domain.host == host) else { return bad(StatusCode::NOT_FOUND, "no such domain") };
    let lost = match e.asked {
        true => true,
        // Removed at the service by hand: make it again.
        false => matches!(ask_service(&home, Method::POST, &host, "/verify").await, Some(Err(f)) if f.status == StatusCode::NOT_FOUND),
    };
    if lost {
        (e.asked, e.domain.added_by) = (false, person);
        return match attach(&home, e).await { Ok(v) => Json(v).into_response(), Err((s, why)) => bad(s, &why) };
    }
    let (seen, status) = look(&home, &e).await;
    e.domain.status = status.clone();
    let saved = update(&home, |all| { for x in all.iter_mut().filter(|x| x.domain.host == host) { x.domain.status = status.clone(); } Ok(()) });
    match saved { Ok(()) => Json(row(&e, &seen)).into_response(), Err((s, why)) => bad(s, &why) }
}

/// `DELETE /api/domains/<host>`. It stops here first, so it is off even when the service is down.
pub(crate) async fn remove(State(state): State<AppState>, headers: HeaderMap, AxPath(host): AxPath<String>) -> Response {
    let Some(person) = person_of(&state, &headers) else { return only_a_person(&host) };
    let home = crate::config::amux_home();
    let gone = update(&home, |all| {
        let i = all.iter().position(|e| e.domain.host == host).ok_or((StatusCode::NOT_FOUND, "no such domain".to_string()))?;
        Ok(all.remove(i))
    });
    let e = match gone { Ok(e) => e, Err((s, why)) => return bad(s, &why) };
    let released = e.asked || !matches!(ask_service(&home, Method::DELETE, &host, "").await, Some(Err(_)));
    tracing::warn!(host, by = %person, released, measured = true, n_considered = 1, verdict = "domain_removed", "a domain no longer opens anything here");
    Json(json!({ "ok": true, "released": released })).into_response()
}

// ── Serving ─────────────────────────────────────────────────────────────────

/// Where a path on one of these domains lands inside amux, or None for nothing.
/// The addresses under `/pub/` work too: pages and calendar invitations use them.
fn inside(e: &Entry, path: &str) -> Option<String> {
    match e.used_for.as_str() {
        SCHEDULING => {
            if path.starts_with("/pub/book/") {
                return Some(path.into());
            }
            let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
            Some(match parts[..] {
                [] => "/pub/book/".into(),
                [slug] => format!("/pub/book/{slug}"),
                [k @ ("m" | "poll"), id] => format!("/pub/book/{k}/{id}"),
                [n, slug] if n == e.name && !e.name.is_empty() => format!("/pub/book/{slug}"),
                _ => return None,
            })
        }
        ANALYTICS => Some(if path.starts_with("/pub/t/") { path.into() } else { format!("/pub/t{path}") }),
        SIGNATURES => Some(if path.starts_with("/pub/sign/") { path.into() } else { format!("/pub/sign{path}") }),
        // Under /pub/, where a shared app is boxed in: these share one address, so none may act as another.
        LINKS => {
            let rest = path.strip_prefix("/pub/")?;
            let id = rest.split('/').next().unwrap_or("");
            (public_links::valid_id(id) && !public_links::RESERVED_NAMES.contains(&id)).then(|| path.into())
        }
        _ => None,
    }
}

/// The public halves of the apps these domains open, and nothing else of amux.
fn public_router() -> Option<Router> {
    static R: OnceLock<Router> = OnceLock::new();
    if let Some(r) = R.get() {
        return Some(r.clone());
    }
    let state = crate::api::page_api::app_state()?;
    Some(R.get_or_init(|| routes().with_state(state.clone())).clone())
}
fn routes() -> Router<AppState> {
    crate::api::bookings::public_routes().merge(crate::api::analytics::public_routes(&crate::config::amux_home()))
        .merge(crate::api::signatures::public_routes())
        .route("/pub/{id}", axum::routing::any(public_links::serve_routed))
        .route("/pub/{id}/", axum::routing::any(public_links::serve_routed))
        .route("/pub/{id}/{*rest}", axum::routing::any(public_links::serve_routed))
}

/// The apps listener's answer for a host on this list; `Err` hands the request on.
pub(crate) async fn try_serve(home: &Path, host: &str, req: Request) -> Result<Response, Box<Request>> {
    let host = app_relay::host_only(host.trim()).trim_end_matches('.').to_ascii_lowercase();
    let Some(e) = load(home).into_iter().find(|e| e.domain.host == host && !e.asked) else { return Err(Box::new(req)) };
    let (headers, path) = (req.headers().clone(), req.uri().path().to_string());
    if path == PROOF_PATH {
        return Ok(([(header::CACHE_CONTROL, "no-store")], proof()).into_response());
    }
    let r = match public_router() {
        Some(app) => serve(app, &e, req).await,
        None => public_links::not_found(),
    };
    public_links::access_log(&host, r.status(), &headers, &path);
    Ok(r)
}

async fn serve(app: Router, e: &Entry, req: Request<Body>) -> Response {
    let (mut parts, body) = req.into_parts();
    // `/ada` is the booking page's front door, which lives at `/`.
    if !e.name.is_empty() && parts.uri.path().trim_matches('/') == e.name {
        return (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, "/")]).into_response();
    }
    let Some(to) = inside(e, parts.uri.path()) else {
        // A shared link's short form: `/demo` and `/demo/x` open `/pub/demo/x`.
        let long = format!("/pub{}{}", parts.uri.path(), if parts.uri.path().matches('/').count() < 2 { "/" } else { "" });
        return match e.used_for == LINKS && !parts.uri.path().starts_with("/pub") && inside(e, &long).is_some() {
            true => (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, format!("{long}{}", parts.uri.query().map(|q| format!("?{q}")).unwrap_or_default()))]).into_response(),
            false => public_links::not_found(),
        };
    };
    let q = parts.uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let Ok(uri) = format!("{to}{q}").parse::<Uri>() else { return public_links::not_found() };
    parts.uri = uri;
    // Nothing a visitor sends may say who they are inside amux.
    let own: Vec<_> = parts.headers.keys().filter(|k| k.as_str().starts_with("x-amux-")).cloned().collect();
    for k in own.into_iter().chain([header::COOKIE, header::AUTHORIZATION]) {
        parts.headers.remove(k);
    }
    // Behind Cloudflare every visitor arrives from its address; limits are per visitor.
    if let Some(ip) = parts.headers.get("cf-connecting-ip").cloned() {
        parts.headers.insert("x-forwarded-for", ip);
    }
    let mut r = app.oneshot(Request::from_parts(parts, body)).await.unwrap_or_else(|e| match e {});
    r.headers_mut().insert(header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::standing_approvals::tests::{call, test_state};

    fn on(used_for: &str, host: &str, name: &str) -> Entry {
        Entry { domain: Domain { host: host.into(), status: "active".into(), ..Default::default() }, used_for: used_for.into(), name: name.into(), asked: false }
    }

    #[test]
    fn a_booking_address_reads_the_way_it_was_asked_for() {
        let e = on(SCHEDULING, "cal.example.com", "ada");
        let at = |p: &str| inside(&e, p);
        for (from, to) in [("/", "/pub/book/"), ("/ada/30", "/pub/book/30"), ("/30", "/pub/book/30"),
            ("/m/x.y", "/pub/book/m/x.y"), ("/poll/p", "/pub/book/poll/p"), ("/pub/book/api/type/30", "/pub/book/api/type/30"), ("/pub/book/a/book.js", "/pub/book/a/book.js")] {
            assert_eq!(at(from).as_deref(), Some(to), "{from}");
        }
        assert_eq!(at("/bob/30"), None, "someone else's name is not this page");
        assert_eq!(at("/ada/30/x"), None);
        // Without a name, two parts are nobody's.
        assert_eq!(inside(&on(SCHEDULING, "c.example.com", ""), "/ada/30"), None);
        let a = on(ANALYTICS, "e.example.com", "");
        let s = on(SIGNATURES, "sign.example.com", "");
        assert_eq!((inside(&s, "/").as_deref(), inside(&s, "/pub/sign/api/open").as_deref()), (Some("/pub/sign/"), Some("/pub/sign/api/open")));
        let l = on(LINKS, "share.example.com", "");
        assert_eq!(inside(&l, "/pub/demo/x").as_deref(), Some("/pub/demo/x"));
        for no in ["/", "/api/board", "/pub/", "/pub/sign/", "/pub/t/a.js", "/pub/book/30", "/pub/api/board", "/pub/../api/board"] { assert_eq!(inside(&l, no), None, "{no}"); }
        assert_eq!((inside(&a, "/a.js").as_deref(), inside(&a, "/pub/t/batch/").as_deref()), (Some("/pub/t/a.js"), Some("/pub/t/batch/")));
    }

    /// Whatever the path, a domain reaches only the public halves.
    #[tokio::test]
    async fn a_domain_never_opens_the_rest_of_amux() {
        let app = routes().with_state(test_state());
        let e = on(ANALYTICS, "e.example.com", "");
        let ask = |e: Entry, p: &str| { let (app, r) = (app.clone(), Request::builder().uri(p).header("x-amux-session", "w").body(Body::empty()).unwrap()); async move { serve(app, &e, r).await.status() } };
        assert_eq!(ask(e.clone(), "/a.js").await, StatusCode::OK);
        for p in ["/api/analytics", "/api/board", "/pub/t/../../api/board", "/pub/book/", "/"] {
            assert_eq!(ask(e.clone(), p).await, StatusCode::NOT_FOUND, "{p}");
        }
        let s = on(SIGNATURES, "sign.example.com", "");
        assert_eq!(ask(s.clone(), "/").await, StatusCode::OK);
        for p in ["/api/signatures", "/pub/t/a.js", "/pub/book/"] {
            assert_eq!(ask(s.clone(), p).await, StatusCode::NOT_FOUND, "{p}");
        }
        let l = on(LINKS, "share.example.com", "");
        assert_eq!(ask(l.clone(), "/demo").await, StatusCode::TEMPORARY_REDIRECT);
        for p in ["/", "/api/board", "//evil.example/x", "/pub/sign/", "/pub/nobody-has-this/"] {
            assert_eq!(ask(l.clone(), p).await, StatusCode::NOT_FOUND, "{p}");
        }
        let c = on(SCHEDULING, "cal.example.com", "ada");
        assert_eq!(ask(c.clone(), "/ada/30").await, StatusCode::OK);
        assert_eq!(ask(c.clone(), "/ada").await, StatusCode::TEMPORARY_REDIRECT);
        for p in ["/pub/t/a.js", "/api/bookings", "/bob/30"] {
            assert_eq!(ask(c.clone(), p).await, StatusCode::NOT_FOUND, "{p}");
        }
    }

    #[tokio::test]
    async fn one_host_has_one_use_and_a_request_opens_nothing() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        let asked = Entry { asked: true, ..on(SCHEDULING, "cal.example.com", "ada") };
        attach(home, asked.clone()).await.unwrap();
        assert_eq!(live(home, SCHEDULING), None);
        let r = try_serve(home, "cal.example.com", Request::builder().uri("/").body(Body::empty()).unwrap()).await;
        assert!(r.is_err(), "one nobody approved is not served");
        // No service here: it is the owner's own proxy, and is not in links until it has been opened.
        let v = attach(home, Entry { asked: false, ..asked.clone() }).await.unwrap();
        assert_eq!((v["status"].as_str(), live(home, SCHEDULING)), (Some("manual"), None));
        assert_eq!(attach(home, asked).await.unwrap_err().0, StatusCode::CONFLICT, "asking again does not turn it off");
        assert_eq!(attach(home, on(ANALYTICS, "cal.example.com", "")).await.unwrap_err().0, StatusCode::CONFLICT);
        update(home, |all| { all[0].domain.status = "active".into(); Ok(()) }).unwrap();
        assert_eq!(live(home, SCHEDULING), Some(("https://cal.example.com".into(), "ada".into())));
        assert_eq!(load(home).len(), 1);
    }

    #[tokio::test]
    async fn a_damaged_list_is_never_written_over() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(file(d.path()), "{broken").unwrap();
        assert!(attach(d.path(), on(ANALYTICS, "e.example.com", "")).await.is_err());
        assert_eq!(std::fs::read_to_string(file(d.path())).unwrap(), "{broken");
    }

    #[tokio::test]
    async fn only_a_person_changes_domains() {
        let app = Router::new().route("/api/domains", axum::routing::post(add)).route("/api/domains/{host}", axum::routing::post(check).delete(remove)).with_state(test_state());
        let body = || Some(json!({ "host": "cal.example.com", "use": "scheduling" }));
        assert_eq!(call(&app, "POST", "/api/domains", &[], body()).await.0, StatusCode::FORBIDDEN);
        for m in ["POST", "DELETE"] {
            assert_eq!(call(&app, m, "/api/domains/cal.example.com", &[("x-amux-session", "w")], None).await.0, StatusCode::FORBIDDEN);
        }
    }
}
