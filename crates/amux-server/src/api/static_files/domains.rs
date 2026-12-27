//! Hostnames for a published app: `https://<name>.<this server's domain>/` or
//! the owner's own domain, set per app in Apps (owner, 2026-12-23: "configure
//! custom hostnames ... on a per-application basis, similar to what Render"
//! does).
//!
//! An app on a hostname is served at `/`, as itself: isolated from amux and
//! from other apps by origin, with its own cookies, and without the
//! opaque-origin sandbox `/pub/<id>/` needs (public_origin.rs says why). Every
//! public kind works: an app on a port, an HTML app with its API, a folder as a
//! website, an endpoint.
//!
//! The certificate and any DNS record are made by the domain service
//! (cloud/domains/worker.mjs), which holds the Cloudflare token so this server,
//! which runs AI workers, does not. `AMUX_DOMAINS_URL` and `AMUX_DOMAINS_KEY`
//! name it, and `AMUX_DOMAINS_SUFFIX` the domain it makes names under. Without them a hostname can still be added: the apps listener
//! answers for it, and the owner points their own proxy at that.
//!
//! Requests arrive at the apps listener (apps_origin.rs) and are told apart by
//! Host. Only a person adds or removes a hostname. A worker may ask for one
//! when it publishes; approving the app approves the names it asked for.
use super::public_links::{self, bad, person_of, Link};
use super::{app_relay, public_origin, AppState};
use axum::body::Body;
use axum::extract::{Path as AxPath, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

const URL_KEY: &str = "AMUX_DOMAINS_URL";
const TOKEN_KEY: &str = "AMUX_DOMAINS_KEY";
/// The domain this server can make names under with no DNS work, `box.example`.
const SUFFIX_KEY: &str = "AMUX_DOMAINS_SUFFIX";
const PER_APP: usize = 10;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct Domain {
    pub host: String,
    #[serde(default)]
    pub added_by: String,
    #[serde(default)]
    pub added_at: i64,
    /// The one address visitors end on: the app's other hostnames redirect here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub primary: bool,
    /// As last answered: `active`, `setup`, `dns`, `certificate`, `error` or
    /// `manual` (this server has no domain service).
    #[serde(default)]
    pub status: String,
}

/// A hostname as typed, made plain; or why it cannot be one.
pub(crate) fn parse_host(home: &Path, raw: &str) -> Result<String, String> {
    if raw.contains('*') {
        return Err("name one hostname; wildcards are not supported".into());
    }
    let host = public_origin::normalize_domain(raw)
        .filter(|h| h.rsplit('.').next().is_some_and(|t| !t.bytes().all(|b| b.is_ascii_digit())))
        .ok_or("that is not a hostname: use one like app.example.com")?;
    let own = |u: Option<String>| u.is_some_and(|u| {
        let h = u.split("://").nth(1).unwrap_or(&u).to_ascii_lowercase();
        app_relay::host_only(h.trim_end_matches('/')) == host
    });
    if own(public_links::public_url(home)) || own(crate::api::settings::effective_env(home, "AMUX_APPS_URL")) || public_origin::domain(home).as_deref() == Some(host.as_str()) {
        return Err("that is this amux's own address".into());
    }
    Ok(host)
}

/// Hostnames a worker asks for when it publishes.
pub(crate) fn parse_asked(home: &Path, asked: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for a in asked {
        let h = parse_host(home, a)?;
        if !out.contains(&h) {
            out.push(h);
        }
    }
    if out.len() > PER_APP {
        return Err(format!("an app can have at most {PER_APP} domains"));
    }
    Ok(out)
}

/// The address to hand out: the primary hostname once it works, else any that does.
pub(crate) fn live_url(l: &Link) -> Option<String> {
    let live = |d: &&Domain| d.status == "active";
    l.domains.iter().filter(|d| d.primary).find(live).or_else(|| l.domains.iter().find(live)).map(|d| format!("https://{}/", d.host))
}

pub(crate) fn owner_of<'a>(links: &'a [Link], host: &str) -> Option<&'a Link> {
    links.iter().find(|l| l.domains.iter().any(|d| d.host == host))
}

// ── The domain service ──────────────────────────────────────────────────────

pub(crate) fn service(home: &Path) -> Option<(String, String)> {
    let get = |k| crate::api::settings::effective_env(home, k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    Some((get(URL_KEY)?.trim_end_matches('/').to_string(), get(TOKEN_KEY)?))
}

pub(crate) struct Failed {
    pub status: StatusCode,
    pub message: String,
}

/// One call to the domain service. `None`: this server has none.
pub(crate) async fn ask_service(home: &Path, method: Method, host: &str, verb: &str) -> Option<Result<Value, Failed>> {
    let (url, key) = service(home)?;
    let fail = |status, message: String| {
        tracing::warn!(host, method = %method, error = %message, measured = true, n_considered = 1, verdict = "domain_service_failed",
            "the domain service did not do what was asked");
        Some(Err(Failed { status, message }))
    };
    let sent = reqwest::Client::new().request(method.clone(), format!("{url}/v1/domains/{host}{verb}")).bearer_auth(key).timeout(Duration::from_secs(25)).send().await;
    let r = match sent {
        Ok(r) => r,
        Err(_) => return fail(StatusCode::BAD_GATEWAY, "the domain service could not be reached; try again".into()),
    };
    let code = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let body: Value = r.json().await.unwrap_or(Value::Null);
    if code.is_success() {
        return Some(Ok(body));
    }
    let why = body["error"].as_str().unwrap_or("the domain service refused").to_string();
    // Its 401 is about this server's key; passed on, it would read as the owner being signed out.
    fail(if code == StatusCode::UNAUTHORIZED { StatusCode::BAD_GATEWAY } else { code }, why)
}

/// The domain this server can make names under, when it has a service to make them.
pub(crate) fn suffix(home: &Path) -> Option<String> {
    crate::api::settings::effective_env(home, SUFFIX_KEY).as_deref().and_then(public_origin::normalize_domain).filter(|_| service(home).is_some())
}

pub(crate) fn manual(host: &str) -> Value {
    json!({ "host": host, "status": "manual", "managed": false, "records": [],
        "detail": "This amux has no domain service. Point your own web server at the amux apps listener and keep the Host header." })
}

fn row(d: &Domain, seen: &Value) -> Value {
    json!({ "host": d.host, "url": format!("https://{}/", d.host), "primary": d.primary, "added_by": d.added_by, "added_at": d.added_at,
        "status": seen["status"].as_str().unwrap_or(&d.status), "detail": seen["detail"], "managed": seen["managed"], "records": seen["records"] })
}

/// Ask the service for `host`, then keep it on the app. The name is checked
/// again under the lock, and given back if it cannot be kept.
async fn attach(home: &Path, id: &str, host: &str, person: &str) -> Result<Value, (StatusCode, String)> {
    // A name a worker asked for at publish is stored as written; judge it again here.
    let parsed = parse_host(home, host).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let host = parsed.as_str();
    let free = |links: &[Link]| -> Result<(), (StatusCode, String)> {
        let l = links.iter().find(|l| l.id == id).ok_or((StatusCode::NOT_FOUND, "no such link".to_string()))?;
        if l.kind == "internal" {
            return Err((StatusCode::BAD_REQUEST, "make the app public first: a domain opens it to anyone".into()));
        }
        if owner_of(links, host).is_some_and(|o| o.id != id) {
            return Err((StatusCode::CONFLICT, "another app here already uses that domain".into()));
        }
        if super::shared_domains::holds(home, host) {
            return Err((StatusCode::CONFLICT, "that domain is already used here (Settings, Domains)".into()));
        }
        // `<id>.<apps domain>` already belongs to the app published with --origin under that name.
        let named = public_origin::domain(home).and_then(|d| public_origin::label_for(host, &d));
        if named.is_some_and(|n| links.iter().any(|o| o.origin && o.id != id && (o.id == n || o.aliases.contains(&n)))) {
            return Err((StatusCode::CONFLICT, "another app here already uses that domain".into()));
        }
        if l.domains.len() >= PER_APP && !l.domains.iter().any(|d| d.host == host) {
            return Err((StatusCode::BAD_REQUEST, format!("an app can have at most {PER_APP} domains")));
        }
        Ok(())
    };
    free(&public_links::load(home))?;
    let seen = match ask_service(home, Method::PUT, host, "").await {
        None => manual(host),
        Some(Ok(v)) => v,
        Some(Err(f)) => return Err((f.status, f.message)),
    };
    let kept = public_links::update(home, |links| {
        free(links)?;
        let Some(l) = links.iter_mut().find(|l| l.id == id) else { return Err((StatusCode::NOT_FOUND, "no such link".into())) };
        l.domains_requested.retain(|h| h != host);
        let status = seen["status"].as_str().unwrap_or("").to_string();
        if let Some(d) = l.domains.iter_mut().find(|d| d.host == host) {
            d.status = status;
            return Ok(row(d, &seen));
        }
        let d = Domain { host: host.into(), added_by: person.into(), added_at: crate::config::now_f64() as i64, primary: l.domains.is_empty(), status };
        l.domains.push(d.clone());
        Ok(row(&d, &seen))
    });
    match &kept {
        Ok(_) => tracing::warn!(id, host, by = person, measured = true, n_considered = 1, verdict = "app_domain_added", "a domain now opens an app"),
        Err(_) if owner_of(&public_links::load(home), host).is_none() => {
            // Why it failed, if it did, is logged by ask_service.
            let given_back = matches!(ask_service(home, Method::DELETE, host, "").await, Some(Ok(_)));
            tracing::warn!(id, host, given_back, measured = true, n_considered = 1, verdict = "app_domain_not_kept", "the domain was not added, so its certificate request was withdrawn");
        }
        Err(_) => {}
    }
    kept
}

/// Names a worker asked for, once a person approved the app.
pub(crate) fn attach_requested(home: &Path, link: &Link, person: &str) {
    for host in link.domains_requested.clone() {
        let (home, id, person) = (home.to_path_buf(), link.id.clone(), person.to_string());
        tokio::spawn(async move {
            if let Err((_, why)) = attach(&home, &id, &host, &person).await {
                tracing::warn!(id, host, error = %why, measured = true, n_considered = 1, verdict = "app_domain_not_added",
                    "a domain asked for with an app could not be added; it stays listed as asked for");
            }
        });
    }
}

/// Give back every hostname of a removed app.
pub(crate) fn release(home: &Path, domains: Vec<Domain>) {
    for d in domains {
        let home = home.to_path_buf();
        tokio::spawn(async move { ask_service(&home, Method::DELETE, &d.host, "").await.map(|r| r.is_ok()) });
    }
}

// ── The owner's API ─────────────────────────────────────────────────────────

fn person_or_refuse(state: &AppState, headers: &HeaderMap, id: &str) -> Result<String, Box<Response>> {
    person_of(state, headers).ok_or_else(|| {
        tracing::warn!(id, measured = true, n_considered = 1, verdict = "app_domain_refused", "a domain change came from something other than a signed-in person");
        Box::new(bad(StatusCode::FORBIDDEN, "only the owner, signed in to the dashboard, can change an app's domains"))
    })
}

/// An app's domains as the service sees them now; a change is kept on its link.
pub(crate) async fn rows(home: &Path, link: &Link) -> Vec<Value> {
    let seen: Vec<Value> = futures::future::join_all(link.domains.iter().map(|d| (d, home)).map(|(d, home)| async move {
        match ask_service(home, Method::GET, &d.host, "").await {
            None => manual(&d.host),
            Some(Ok(v)) => v,
            // The last known state stands; a failed look is not a broken domain.
            Some(Err(f)) => json!({ "status": if f.status == StatusCode::NOT_FOUND { "error" } else { d.status.as_str() },
                "detail": f.message, "managed": false, "records": [] }),
        }
    }))
    .await;
    let news: Vec<(String, String)> = link.domains.iter().zip(&seen)
        .filter_map(|(d, v)| v["status"].as_str().filter(|s| *s != d.status).map(|s| (d.host.clone(), s.to_string()))).collect();
    if !news.is_empty() {
        let saved = public_links::update(home, |links| {
            for d in links.iter_mut().filter(|l| l.id == link.id).flat_map(|l| l.domains.iter_mut()) {
                if let Some((_, s)) = news.iter().find(|(h, _)| *h == d.host) {
                    d.status = s.clone();
                }
            }
            Ok(())
        });
        tracing::info!(id = %link.id, changed = ?news, saved = saved.is_ok(), measured = true, n_considered = link.domains.len(), verdict = "app_domain_status", "an app's domains changed state");
    }
    link.domains.iter().zip(&seen).map(|(d, v)| row(d, v)).collect()
}

/// Whether `host` is shown to be this app's, so a sign-in may be sent to it. A name only
/// typed in may belong to anyone. A stored `active` is taken; anything else is asked again,
/// since it may have gone live with nobody looking. Without a domain service there is
/// nothing to ask, and the owner's own web server decides what reaches this app.
pub(crate) async fn proven(home: &Path, link: &Link, host: &str) -> bool {
    let Some(d) = link.domains.iter().find(|d| d.host == host) else { return false };
    d.status == "active" || service(home).is_none() || rows(home, link).await.iter().any(|r| r["host"] == host && r["status"] == "active")
}

/// `GET /api/page-links/<id>/domains`: each hostname's state right now, and
/// what is left to do for it.
pub(crate) async fn list(State(_): State<AppState>, AxPath(id): AxPath<String>) -> Response {
    let home = crate::config::amux_home();
    let Some(link) = public_links::load(&home).into_iter().find(|l| l.id == id) else { return bad(StatusCode::NOT_FOUND, "no such link") };
    let rows = rows(&home, &link).await;
    Json(json!({
        "domains": rows,
        "requested": link.domains_requested, "domains_only": link.domains_only,
        "service": service(&home).is_some(),
        "suffix": suffix(&home),
        "measured": true, "n_considered": link.domains.len(),
    }))
    .into_response()
}

#[derive(Deserialize)]
pub(crate) struct AddBody {
    host: String,
}

pub(crate) async fn add(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>, body: Option<Json<AddBody>>) -> Response {
    let person = match person_or_refuse(&state, &headers, &id) { Ok(p) => p, Err(r) => return *r };
    let Some(Json(body)) = body else { return bad(StatusCode::BAD_REQUEST, "send {\"host\": \"app.example.com\"}") };
    let home = crate::config::amux_home();
    let host = match parse_host(&home, &body.host) { Ok(h) => h, Err(e) => return bad(StatusCode::BAD_REQUEST, &e) };
    match attach(&home, &id, &host, &person).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err((status, why)) => bad(status, &why),
    }
}

#[derive(Deserialize)]
pub(crate) struct ChangeBody {
    #[serde(default)]
    verify: bool,
    #[serde(default)]
    primary: bool,
}

/// `POST .../domains/<host>` with `{"verify": true}` to check again now, or
/// `{"primary": true}` to send the app's other hostnames here.
pub(crate) async fn change(State(state): State<AppState>, headers: HeaderMap, AxPath((id, host)): AxPath<(String, String)>, body: Option<Json<ChangeBody>>) -> Response {
    let person = match person_or_refuse(&state, &headers, &id) { Ok(p) => p, Err(r) => return *r };
    let home = crate::config::amux_home();
    let Some(d) = public_links::load(&home).into_iter().find(|l| l.id == id).and_then(|l| l.domains.into_iter().find(|d| d.host == host)) else {
        return bad(StatusCode::NOT_FOUND, "this app has no such domain");
    };
    match body {
        Some(Json(ChangeBody { primary: true, .. })) => {
            let r = public_links::update(&home, |links| {
                for d in links.iter_mut().filter(|l| l.id == id).flat_map(|l| l.domains.iter_mut()) {
                    d.primary = d.host == host;
                }
                Ok(())
            });
            tracing::info!(id, host, by = %person, measured = true, n_considered = 1, verdict = "app_domain_primary", "an app's main domain was set");
            match r { Ok(()) => Json(json!({ "ok": true })).into_response(), Err((s, e)) => bad(s, &e) }
        }
        Some(Json(ChangeBody { verify: true, .. })) => match ask_service(&home, Method::POST, &host, "/verify").await {
            None => Json(row(&d, &manual(&host))).into_response(),
            // Lost at the service (removed there by hand): make it again.
            Some(Err(f)) if f.status == StatusCode::NOT_FOUND => match attach(&home, &id, &host, &person).await {
                Ok(v) => Json(v).into_response(),
                Err((s, e)) => bad(s, &e),
            },
            Some(Ok(v)) => Json(row(&d, &v)).into_response(),
            Some(Err(f)) => bad(f.status, &f.message),
        },
        _ => bad(StatusCode::BAD_REQUEST, "send {\"verify\": true} or {\"primary\": true}"),
    }
}

/// The name stops here first, so it is off even when the service is down.
pub(crate) async fn remove(State(state): State<AppState>, headers: HeaderMap, AxPath((id, host)): AxPath<(String, String)>) -> Response {
    let person = match person_or_refuse(&state, &headers, &id) { Ok(p) => p, Err(r) => return *r };
    let home = crate::config::amux_home();
    let r = public_links::update(&home, |links| {
        let Some(l) = links.iter_mut().find(|l| l.id == id) else { return Err((StatusCode::NOT_FOUND, "no such link".into())) };
        let before = l.domains.len() + l.domains_requested.len();
        l.domains.retain(|d| d.host != host);
        l.domains_requested.retain(|h| *h != host);
        if before == l.domains.len() + l.domains_requested.len() {
            return Err((StatusCode::NOT_FOUND, "this app has no such domain".into()));
        }
        if !l.domains.iter().any(|d| d.primary) {
            if let Some(d) = l.domains.first_mut() { d.primary = true; }
        }
        if l.domains.is_empty() { l.domains_only = false; }
        Ok(())
    });
    if let Err((s, e)) = r {
        return bad(s, &e);
    }
    let released = !matches!(ask_service(&home, Method::DELETE, &host, "").await, Some(Err(_)));
    tracing::warn!(id, host, by = %person, released, measured = true, n_considered = 1, verdict = "app_domain_removed", "a domain no longer opens an app");
    Json(json!({ "ok": true, "released": released })).into_response()
}

// ── Serving ─────────────────────────────────────────────────────────────────

/// The apps listener's answer for a hostname some app has; `Err` hands the
/// request on. A name whose app is pending or off looks like nothing at all.
pub(crate) async fn try_serve(home: &Path, host: &str, req: Request) -> Result<Response, Box<Request>> {
    let host = app_relay::host_only(host.trim()).trim_end_matches('.').to_ascii_lowercase();
    let links = public_links::load(home);
    let Some(link) = owner_of(&links, &host).cloned() else { return Err(Box::new(req)) };
    let (headers, path) = (req.headers().clone(), req.uri().path().to_string());
    let r = serve(&links, &link, &host, req).await;
    public_links::access_log(&link.id, r.status(), &headers, &path);
    Ok(r)
}

async fn serve(links: &[Link], link: &Link, host: &str, req: Request) -> Response {
    if !link.is_live() {
        return public_links::not_found();
    }
    let tail = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| "/".into());
    // Only to a primary that works, or the app would be unreachable while its certificate is made.
    if let Some(p) = link.domains.iter().find(|d| d.primary && d.host != host && d.status == "active") {
        return (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, format!("https://{}{tail}", p.host))]).into_response();
    }
    match link.kind.as_str() {
        "app" => public_origin::relay(link, host, &tail, req).await,
        "page" => {
            let (mut parts, body) = req.into_parts();
            let peer = parts.extensions.get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().cloned().map(axum::Extension);
            let from = crate::api::signatures::client_ip(&parts.headers, &peer);
            crate::api::page_gateway::stamp_ip(&mut parts.headers, &from);
            let r = public_links::serve_page(link, &format!("https://{host}/"), &tail, parts.method, &parts.headers, body).await;
            plain(r, link)
        }
        super::endpoint_links::KIND => {
            let Some(state) = crate::api::page_api::app_state() else { return public_links::not_found() };
            let (parts, body) = req.into_parts();
            let Ok(uri) = format!("/pub/{}{tail}", link.id).parse::<Uri>() else { return public_links::not_found() };
            match super::endpoint_links::try_serve(state, &parts.method, &parts.headers, &uri, body).await {
                Ok(r) => plain(r, link),
                Err(_) => public_links::not_found(),
            }
        }
        _ => {
            let (parts, body) = req.into_parts();
            if let Some(sub) = super::counted::sub(&tail) {
                return plain(super::counted::intake(link, &parts.method, sub, &parts.headers, body).await, link);
            }
            if parts.uri.path().starts_with("/_amux/") {
                return plain(visitors(links, link, host, &parts.method, &parts.headers, parts.uri.path(), body).await, link);
            }
            let r = site(link, &parts.method, &parts.headers, &tail).await;
            plain(super::counted::page(link, "/", &parts.method, r).await, link)
        }
    }
}

/// What a "locked" site may load: its own files. For a page about a named
/// company or person, which is shared by link and never indexed.
const LOCKED_CSP: &str = "default-src 'self'; img-src 'self' data:; media-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self'; \
    connect-src 'self'; font-src 'self' data:; frame-src 'self'; frame-ancestors 'self'; base-uri 'self'; form-action 'none'";

/// Which websites may show this app in a frame, when its settings name any.
fn embed_rule(link: &Link) -> Option<String> {
    (link.kind == "page").then(|| crate::api::pages::site(&crate::api::pages::root().join(&link.path)).frame_rule()).flatten()
}

/// Headers for what amux itself serves on an app's hostname.
fn plain(mut r: Response, link: &Link) -> Response {
    let h = r.headers_mut();
    let set = |h: &mut HeaderMap, k: header::HeaderName, v: &'static str| { h.insert(k, HeaderValue::from_static(v)); };
    set(h, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(h, header::REFERRER_POLICY, "strict-origin-when-cross-origin");
    set(h, header::STRICT_TRANSPORT_SECURITY, "max-age=31536000");
    if link.locked {
        set(h, header::HeaderName::from_static("x-robots-tag"), "noindex, nofollow");
        set(h, header::CONTENT_SECURITY_POLICY, LOCKED_CSP);
        // Named websites may show it all the same: the owner listed them.
        if let Some(rule) = embed_rule(link) {
            if let Ok(v) = HeaderValue::from_str(&LOCKED_CSP.replace("frame-ancestors 'self'", &rule)) {
                h.insert(header::CONTENT_SECURITY_POLICY, v);
            }
        }
        set(h, header::HeaderName::from_static("permissions-policy"), "camera=(), microphone=(), geolocation=()");
    } else {
        h.remove(header::CONTENT_SECURITY_POLICY);
        if let Some(v) = embed_rule(link).and_then(|r| HeaderValue::from_str(&r).ok()) {
            h.insert(header::CONTENT_SECURITY_POLICY, v);
        }
    }
    h.remove(header::SET_COOKIE);
    r
}

/// A shared folder as a website: clean addresses (`/pricing` is
/// `pricing/index.html` or `pricing.html`), its own `404.html`, no file
/// listing, and nothing whose name starts with `_` or `.`.
async fn site(link: &Link, method: &Method, headers: &HeaderMap, tail: &str) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let (path, query) = tail.split_once('?').map(|(p, q)| (p, format!("?{q}"))).unwrap_or((tail, String::new()));
    let Some(root) = Path::new(&link.path).canonicalize().ok().filter(|r| public_links::file_refused(r).is_none()) else { return public_links::not_found() };
    if root.is_file() {
        return public_links::serve_link_file(link, path, tail, method, headers).await;
    }
    // Never "//host": that is another site.
    let to = |p: &str| (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, format!("/{}{query}", p.trim_start_matches('/')))]).into_response();
    let hidden = |p: &Path| p.strip_prefix(&root).is_ok_and(|r| r.components().any(|c| c.as_os_str().to_string_lossy().starts_with(['_', '.'])));
    let file = |p: &str| public_links::resolve_shared(&root, p).filter(|f| f.is_file() && !hidden(f));
    let found = if let Some(dir) = path.strip_suffix('/') {
        file(&format!("{dir}/index.html"))
    } else if let Some(p) = path.strip_suffix("/index.html") {
        if file(path).is_some() { return to(&format!("{p}/")); }
        None
    } else if let Some(p) = path.strip_suffix(".html") {
        if file(path).is_some() { return to(p); }
        None
    } else {
        // Served in place, not redirected: relative links in a folder's page need the slash, so say so.
        if file(path).is_none() && file(&format!("{path}.html")).is_none() && file(&format!("{path}/index.html")).is_some() { return to(&format!("{path}/")); }
        file(path).or_else(|| file(&format!("{path}.html")))
    };
    if let Some(f) = found {
        return public_links::serve_shared_file(&f, headers).await;
    }
    match file("/404.html") {
        Some(f) => {
            let mut r = public_links::serve_shared_file(&f, &HeaderMap::new()).await;
            *r.status_mut() = StatusCode::NOT_FOUND;
            r
        }
        None => public_links::not_found(),
    }
}

/// `/_amux/*` on a site: its page views, clicks and questions, handed to the
/// worker behind the endpoint the owner chose for it. The browser talks only to
/// the site's own host, so no key is ever in a page.
async fn visitors(links: &[Link], link: &Link, host: &str, method: &Method, headers: &HeaderMap, path: &str, body: Body) -> Response {
    let off = |s: StatusCode, e: &str| (s, [(header::CACHE_CONTROL, "no-store")], Json(json!({ "error": e }))).into_response();
    if path == "/_amux/demo.js" && method == Method::GET {
        return ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=300")], include_str!("site_visitors.js")).into_response();
    }
    let endpoint = links.iter().find(|l| !link.visitors.is_empty() && l.id == link.visitors && l.kind == super::endpoint_links::KIND && l.is_live());
    let (Some(ep), Some(state)) = (endpoint, crate::api::page_api::app_state()) else { return off(StatusCode::NOT_FOUND, "off") };
    let value = |h: &str| headers.get(h).and_then(|v| v.to_str().ok()).unwrap_or("");
    // A browser always says where a POST came from; only this site's own pages may send one.
    if method == Method::POST && value("origin") != format!("https://{host}") {
        return off(StatusCode::FORBIDDEN, "origin");
    }
    let cut = |v: &Value, n: usize| v.as_str().unwrap_or("").chars().take(n).collect::<String>();
    let country = value("cf-ipcountry").chars().take(2).collect::<String>();
    let sent = if method == Method::POST {
        let cap = if path == "/_amux/e" { 8 * 1024 } else { 6 * 1024 };
        let Ok(b) = axum::body::to_bytes(body, cap).await else { return off(StatusCode::PAYLOAD_TOO_LARGE, "too_large") };
        let Ok(v) = serde_json::from_slice::<Value>(&b) else { return off(StatusCode::BAD_REQUEST, "json") };
        v
    } else {
        Value::Null
    };
    let (method, tail, body) = match (method.as_str(), path) {
        ("POST", "/_amux/e") => {
            let device = if value("user-agent").contains("Mobi") { "mobile" } else { "desktop" };
            // Only what a usage chart needs: no address, no cookie, short labels.
            let list = if let Value::Array(a) = sent { a } else { vec![sent] };
            let events: Vec<Value> = list.iter().take(50).map(|e| json!({ "site": link.id, "type": cut(&e["type"], 32), "page": cut(&e["page"], 200),
                "target": cut(&e["target"], 120), "value": e["value"].as_f64(), "visit": cut(&e["visit"], 40), "t": e["t"].as_f64(),
                "country": country, "device": device })).collect();
            (Method::POST, "/log".to_string(), Value::from(events).to_string())
        }
        ("POST", "/_amux/ask") => (Method::POST, "/ask".into(), json!({ "text": cut(&sent["text"], 4000),
            "context": { "site": link.id, "page": cut(&sent["page"], 200), "country": country } }).to_string()),
        ("GET", p) if p.starts_with("/_amux/answer/") => (Method::GET, p["/_amux".len()..].to_string(), String::new()),
        _ => return off(StatusCode::NOT_FOUND, "not_found"),
    };
    super::endpoint_links::dispatch(state, &method, &tail, ep, Body::from(body)).await
}

#[cfg(test)]
mod tests;
