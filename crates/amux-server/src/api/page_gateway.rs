//! The gateway in front of an app's API: policies that run on every call, and
//! the `proxy` handler, which answers a route from a service elsewhere.
//!
//! The model is Kong's (docs/research/wix-kong.md): a policy is a named plugin
//! with a config, attached to the whole app, one route, one API key, or a key
//! on a route. Of several instances of one plugin, only the most specific runs.
//! All of it lives in the app's `routes.json`, beside the routes it governs:
//!
//! ```json
//! { "plugins": [{ "name": "rate-limiting", "config": { "minute": 60 } }],
//!   "routes": [{ "method": "GET", "path": "/weather/:city", "handler": "proxy",
//!     "upstream": { "targets": [{ "url": "https://api.example.com/v1/:city" }] },
//!     "plugins": [{ "name": "proxy-cache", "config": { "cache_ttl": 300 } }] }] }
//! ```
//!
//! Policies fail closed: one that cannot be read refuses the call. Counters,
//! windows, cached answers and target health are in memory and start empty with
//! the server.
//!
//! Log signal: `page_gateway_refused` with the plugin that said no,
//! `page_gateway_misconfigured`, `page_gateway_upstream_failed`,
//! `page_gateway_target_out` when a target stops being tried.

use super::page_api::{self, RouteSpec, RoutesConfig};
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The caller's address, set by the server over anything a client sent.
pub(crate) const IP_HEADER: &str = "x-amux-client-ip";

pub(crate) fn stamp_ip(headers: &mut HeaderMap, ip: &str) {
    headers.remove(IP_HEADER);
    if let Some(v) = HeaderValue::from_str(ip).ok().filter(|v| !v.is_empty()) {
        headers.insert(IP_HEADER, v);
    }
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ── Config ──────────────────────────────────────────────────────────────────

fn yes() -> bool {
    true
}
fn is_true(b: &bool) -> bool {
    *b
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plugin {
    pub name: String,
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// The id of the API key it is for; absent, every caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default)]
    pub config: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
}

/// Where a `proxy` route's answers come from.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    pub targets: Vec<Target>,
    /// Tries after the first. A call that may have changed something is only
    /// retried when it never connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Failures in a row before a target is left alone for [`OUT_FOR`]. 0: never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_failures: Option<u32>,
}

const RETRIES: u32 = 2;
const MAX_FAILURES: u32 = 5;
const OUT_FOR: Duration = Duration::from_secs(30);

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RateLimiting {
    second: Option<u32>,
    minute: Option<u32>,
    hour: Option<u32>,
    day: Option<u32>,
    limit_by: LimitBy,
}
#[derive(Deserialize, Default, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum LimitBy {
    /// The API key, or the address of a caller without one.
    #[default]
    Key,
    Ip,
    /// One count for everyone together.
    Everyone,
}
impl RateLimiting {
    fn windows(&self) -> Vec<(u64, u32)> {
        [(1, self.second), (60, self.minute), (3600, self.hour), (86400, self.day)].into_iter().filter_map(|(s, n)| n.map(|n| (s, n))).collect()
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct IpRestriction {
    allow: Vec<String>,
    deny: Vec<String>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Cache {
    cache_ttl: u64,
    vary_headers: Vec<String>,
}
impl Default for Cache {
    fn default() -> Self {
        Cache { cache_ttl: 300, vary_headers: vec![] }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Termination {
    status_code: u16,
    message: String,
}
impl Default for Termination {
    fn default() -> Self {
        Termination { status_code: 503, message: "This API is not available right now".into() }
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RequestTransformer {
    remove_headers: Vec<String>,
    add_headers: Vec<String>,
    remove_query: Vec<String>,
    add_query: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ResponseTransformer {
    remove_headers: Vec<String>,
    add_headers: Vec<String>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CorrelationId {
    header_name: String,
    echo_downstream: bool,
}
impl Default for CorrelationId {
    fn default() -> Self {
        CorrelationId { header_name: "X-Request-Id".into(), echo_downstream: true }
    }
}

fn read<T: serde::de::DeserializeOwned + Default>(p: &Plugin) -> Result<T, String> {
    if p.config.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(p.config.clone()).map_err(|e| format!("{}: {e}", p.name))
}

/// What each policy is and takes. The dashboard draws its forms from this, so a
/// new policy needs no page change.
pub(crate) fn catalog() -> Value {
    let f = |key: &str, label: &str, kind: &str, default: Value, help: &str| json!({ "key": key, "label": label, "type": kind, "default": default, "help": help });
    let names = |key: &str, label: &str| f(key, label, "list", json!([]), "One name per line.");
    json!([
        { "name": "rate-limiting", "title": "Rate limit", "help": "Refuse a caller past a number of requests, with 429 and Retry-After.", "fields": [
            f("second", "Requests a second", "number", Value::Null, ""), f("minute", "Requests a minute", "number", json!(60), ""),
            f("hour", "Requests an hour", "number", Value::Null, ""), f("day", "Requests a day", "number", Value::Null, ""),
            { "key": "limit_by", "label": "Counted for", "type": "select", "default": "key", "help": "",
              "options": [["key", "Each API key, or address without one"], ["ip", "Each address"], ["everyone", "Everyone together"]] }] },
        { "name": "proxy-cache", "title": "Cache answers", "help": "Keep a good GET answer and give it again to the same caller without asking the backend.", "fields": [
            f("cache_ttl", "Seconds to keep an answer", "number", json!(300), ""),
            f("vary_headers", "Request headers that change the answer", "list", json!([]), "One per line, such as Accept-Language.")] },
        { "name": "ip-restriction", "title": "Allow or block addresses", "help": "Addresses or ranges, such as 203.0.113.0/24.", "fields": [
            f("allow", "Only these addresses", "list", json!([]), "One per line. Empty lets in everyone who is not blocked."),
            f("deny", "Never these addresses", "list", json!([]), "One per line. Blocking wins over allowing.")] },
        { "name": "request-termination", "title": "Turn off with a message", "help": "Answer every call with this, for maintenance or a retired route.", "fields": [
            f("status_code", "Status", "number", json!(503), ""), f("message", "Message", "text", json!("This API is not available right now"), "")] },
        { "name": "request-transformer", "title": "Change the request", "help": "Remove, then add, before the backend sees it. Values are kept as plain text in routes.json.", "fields": [
            names("remove_headers", "Remove headers"), f("add_headers", "Add headers", "list", json!([]), "One Name: value per line."),
            names("remove_query", "Remove query parameters"), f("add_query", "Add query parameters", "list", json!([]), "One name=value per line.")] },
        { "name": "response-transformer", "title": "Change the answer", "help": "Remove, then add, headers of the answer.", "fields": [
            names("remove_headers", "Remove headers"), f("add_headers", "Add headers", "list", json!([]), "One Name: value per line.")] },
        { "name": "correlation-id", "title": "Request id", "help": "Give every call an id the backend also gets, kept when the caller sent one.", "fields": [
            f("header_name", "Header", "text", json!("X-Request-Id"), ""), f("echo_downstream", "Send it back to the caller", "bool", json!(true), "")] },
    ])
}

/// Headers a policy may not touch: amux's own, and the ones that frame a message.
fn header_name(k: &str) -> Result<HeaderName, String> {
    let n = HeaderName::from_bytes(k.trim().as_bytes()).map_err(|_| format!("{k:?} is not a header name"))?;
    let s = n.as_str();
    if s.starts_with("x-amux-") || HOP.contains(&s) || ["content-length", "host", "set-cookie"].contains(&s) {
        return Err(format!("{s} is set by amux and cannot be changed here"));
    }
    Ok(n)
}
fn header_line(line: &str) -> Result<(HeaderName, HeaderValue), String> {
    let (k, v) = line.split_once(':').ok_or_else(|| format!("{line:?}: write it as Name: value"))?;
    Ok((header_name(k)?, HeaderValue::from_str(v.trim()).map_err(|_| format!("{line:?}: not a header value"))?))
}

/// An address or a range: `(network, prefix length)`.
fn cidr(s: &str) -> Result<(IpAddr, u8), String> {
    let (ip, len) = s.trim().split_once('/').map_or((s.trim(), None), |(a, b)| (a, Some(b)));
    let ip: IpAddr = ip.parse().map_err(|_| format!("{s:?} is not an address or a range"))?;
    let most = if ip.is_ipv4() { 32 } else { 128 };
    let len = match len {
        None => most,
        Some(l) => l.parse().ok().filter(|l| *l <= most).ok_or_else(|| format!("{s:?}: the part after / is 0 to {most}"))?,
    };
    Ok((ip, len))
}
fn within(ip: IpAddr, (net, len): (IpAddr, u8)) -> bool {
    match (ip.to_canonical(), net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => len == 0 || (u32::from(a) ^ u32::from(n)) >> (32 - u32::from(len)) == 0,
        (IpAddr::V6(a), IpAddr::V6(n)) => len == 0 || (u128::from(a) ^ u128::from(n)) >> (128 - u32::from(len)) == 0,
        _ => false,
    }
}

fn check_plugin(p: &Plugin) -> Result<(), String> {
    match p.name.as_str() {
        "rate-limiting" => {
            let w = read::<RateLimiting>(p)?.windows();
            if w.is_empty() || w.iter().any(|(_, n)| *n == 0) {
                return Err("rate-limiting: set at least one limit, each above 0".into());
            }
        }
        "ip-restriction" => {
            let c = read::<IpRestriction>(p)?;
            if c.allow.is_empty() && c.deny.is_empty() {
                return Err("ip-restriction: list an address to allow or block".into());
            }
            for s in c.allow.iter().chain(&c.deny) {
                cidr(s)?;
            }
        }
        "proxy-cache" => {
            let c = read::<Cache>(p)?;
            if !(1..=86_400).contains(&c.cache_ttl) {
                return Err("proxy-cache: cache_ttl is 1 to 86400 seconds".into());
            }
        }
        "request-termination" => {
            if !(200..=599).contains(&read::<Termination>(p)?.status_code) {
                return Err("request-termination: status_code is 200 to 599".into());
            }
        }
        "request-transformer" => {
            let c = read::<RequestTransformer>(p)?;
            c.remove_headers.iter().try_for_each(|h| header_name(h).map(|_| ()))?;
            c.add_headers.iter().try_for_each(|h| header_line(h).map(|_| ()))?;
            if let Some(bad) = c.add_query.iter().find(|q| !q.contains('=')) {
                return Err(format!("request-transformer: {bad:?}: write it as name=value"));
            }
        }
        "response-transformer" => {
            let c = read::<ResponseTransformer>(p)?;
            c.remove_headers.iter().try_for_each(|h| header_name(h).map(|_| ()))?;
            c.add_headers.iter().try_for_each(|h| header_line(h).map(|_| ()))?;
        }
        "correlation-id" => {
            header_name(&read::<CorrelationId>(p)?.header_name)?;
        }
        other => return Err(format!("no policy named {other:?}")),
    }
    Ok(())
}

/// Refuse a config that could not be carried out, when it is saved.
pub(crate) fn validate(plugins: &[Plugin], routes: &[RouteSpec]) -> Result<(), String> {
    for list in std::iter::once(plugins).chain(routes.iter().map(|r| r.plugins.as_slice())) {
        for (i, p) in list.iter().enumerate() {
            check_plugin(p)?;
            if list[..i].iter().any(|q| q.name == p.name && q.key == p.key) {
                return Err(format!("{} is there twice for the same callers", p.name));
            }
        }
    }
    for r in routes {
        if r.path.trim_matches('/').split('/').rev().skip(1).any(|s| s == "*") {
            return Err(format!("route {}: * is only the last part of a path", r.path));
        }
        if r.handler == "proxy" {
            let up = r.upstream.as_ref().filter(|u| !u.targets.is_empty()).ok_or_else(|| format!("route {} has handler=proxy but no upstream target", r.path))?;
            for t in &up.targets {
                parse_target(&t.url)?;
            }
        }
    }
    Ok(())
}

// ── One call ────────────────────────────────────────────────────────────────

pub(crate) type Plan<'a> = BTreeMap<&'a str, &'a Plugin>;

/// The policies that apply to this route and caller, one per name.
/// Most specific first: key on the route, key, route, app.
pub(crate) fn plan<'a>(cfg: &'a RoutesConfig, route: &'a RouteSpec, key_id: &str) -> Plan<'a> {
    let mut on: BTreeMap<&str, (u8, &Plugin)> = BTreeMap::new();
    for (p, on_route) in cfg.plugins.iter().map(|p| (p, false)).chain(route.plugins.iter().map(|p| (p, true))) {
        let rank = match (&p.key, on_route) {
            (Some(k), _) if k != key_id || key_id.is_empty() => continue,
            (Some(_), true) => 4,
            (Some(_), false) => 3,
            (None, true) => 2,
            (None, false) => 1,
        };
        if on.get(p.name.as_str()).is_none_or(|(r, _)| rank > *r) {
            on.insert(&p.name, (rank, p));
        }
    }
    // A disabled instance still hides a wider one: that is how a route opts out.
    on.into_iter().filter(|(_, (_, p))| p.enabled).map(|(n, (_, p))| (n, p)).collect()
}

/// One call as it goes through the gateway.
pub(crate) struct Pass {
    pub headers: HeaderMap,
    pub query: String,
    /// Put on the answer, whoever gives it.
    out: Vec<(HeaderName, HeaderValue)>,
    remove_out: Vec<HeaderName>,
    cache: Option<(String, u64)>,
}

/// Who is calling, as the policies see it.
pub(crate) struct Caller<'a> {
    pub page: &'a str,
    pub key_id: &'a str,
    /// Everything that says who this is: a cached answer is given only to the same one.
    pub identity: String,
}

struct Window {
    start: Instant,
    count: u32,
}
static WINDOWS: LazyLock<Mutex<HashMap<String, Window>>> = LazyLock::new(Default::default);

struct Kept {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    at: Instant,
    ttl: Duration,
}
static CACHE: LazyLock<Mutex<HashMap<String, Kept>>> = LazyLock::new(Default::default);
const CACHE_ENTRIES: usize = 512;
const CACHE_BODY: usize = 256 * 1024;

#[derive(Default)]
struct Health {
    failures: u32,
    out_until: Option<Instant>,
}
static HEALTH: LazyLock<Mutex<HashMap<String, Health>>> = LazyLock::new(Default::default);

static COUNTS: LazyLock<Mutex<BTreeMap<(String, String), u64>>> = LazyLock::new(Default::default);
fn count(page: &str, what: &str) {
    *locked(&COUNTS).entry((page.into(), what.into())).or_default() += 1;
}

/// Everything one page holds in memory is under `<page>\n`.
fn scoped(page: &str, rest: &str) -> String {
    format!("{page}\n{rest}")
}

/// Count one call against every window, or none when one is full. `Ok` is the
/// tightest window: its limit, what is left, seconds until it opens again.
fn take(page: &str, scope: &str, who: &str, limits: &[(u64, u32)], now: Instant) -> Result<(u32, u32, u64), (u32, u64)> {
    let mut map = locked(&WINDOWS);
    if map.len() > 20_000 {
        map.retain(|k, w| {
            let secs = k.rsplit('\n').next().and_then(|s| s.parse().ok()).unwrap_or(0);
            now.duration_since(w.start) < Duration::from_secs(secs)
        });
    }
    let key = |secs: u64| scoped(page, &format!("{scope}\n{who}\n{secs}"));
    let mut tightest = (0, u32::MAX, 0);
    for &(secs, limit) in limits {
        let len = Duration::from_secs(secs);
        let (used, left) = match map.get(&key(secs)) {
            Some(w) if now.duration_since(w.start) < len => (w.count, (len - now.duration_since(w.start)).as_secs_f64().ceil() as u64),
            _ => (0, secs),
        };
        if used >= limit {
            return Err((limit, left.max(1)));
        }
        if limit - used - 1 < tightest.1 {
            tightest = (limit, limit - used - 1, left);
        }
    }
    for &(secs, _) in limits {
        let w = map.entry(key(secs)).or_insert(Window { start: now, count: 0 });
        if now.duration_since(w.start) >= Duration::from_secs(secs) {
            *w = Window { start: now, count: 0 };
        }
        w.count += 1;
    }
    Ok(tightest)
}

fn num(n: impl std::fmt::Display) -> HeaderValue {
    HeaderValue::from_str(&n.to_string()).unwrap_or(HeaderValue::from_static("0"))
}

/// Run the policies that act before the backend. `Err` is the answer.
pub(crate) fn admit(plan: &Plan, route: &RouteSpec, who: &Caller, method: &Method, path: &str, query: &str, headers: &HeaderMap) -> Result<Pass, Box<Response>> {
    let mut pass = Pass { headers: headers.clone(), query: query.to_string(), out: vec![], remove_out: vec![], cache: None };
    match run(plan, route, who, method, path, &mut pass) {
        Ok(None) => Ok(pass),
        Ok(Some((what, r))) => {
            count(who.page, what);
            if what != "cache-hit" {
                tracing::info!(target: "amux::page_api", page = %who.page, method = %method, path = %path, key_id = %who.key_id, plugin = what,
                    status = r.status().as_u16(), measured = true, n_considered = plan.len(), verdict = "page_gateway_refused", "a gateway policy answered the call");
            }
            Err(Box::new(finish_headers(r, &pass)))
        }
        Err(why) => {
            count(who.page, "misconfigured");
            tracing::warn!(target: "amux::page_api", page = %who.page, path = %path, why, measured = true, n_considered = plan.len(),
                verdict = "page_gateway_misconfigured", "a gateway policy could not be read; the call was refused");
            Err(Box::new(page_api::problem(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error", "a policy on this API could not be read")))
        }
    }
}

fn run(plan: &Plan, route: &RouteSpec, who: &Caller, method: &Method, path: &str, pass: &mut Pass) -> Result<Option<(&'static str, Response)>, String> {
    // A hand-edited routes.json can hold what the API would have refused.
    for p in plan.values() {
        check_plugin(p)?;
    }
    if let Some(p) = plan.get("correlation-id") {
        let c: CorrelationId = read(p)?;
        let name = header_name(&c.header_name)?;
        let id = pass.headers.get(&name).filter(|v| v.len() <= 200).cloned()
            .unwrap_or_else(|| HeaderValue::from_str(&ulid::Ulid::new().to_string().to_lowercase()).unwrap_or(HeaderValue::from_static("0")));
        pass.headers.insert(name.clone(), id.clone());
        if c.echo_downstream {
            pass.out.push((name, id));
        }
    }
    if let Some(p) = plan.get("response-transformer") {
        let c: ResponseTransformer = read(p)?;
        pass.remove_out = c.remove_headers.iter().map(|h| header_name(h)).collect::<Result<_, _>>()?;
        for h in &c.add_headers {
            pass.out.push(header_line(h)?);
        }
    }
    let ip: Option<IpAddr> = pass.headers.get(IP_HEADER).and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
    if let Some(p) = plan.get("ip-restriction") {
        let c: IpRestriction = read(p)?;
        let any = |ip: IpAddr, l: &[String]| l.iter().filter_map(|s| cidr(s).ok()).any(|r| within(ip, r));
        // An address nobody can name is refused: the rule cannot be shown to allow it.
        if !ip.is_some_and(|ip| !any(ip, &c.deny) && (c.allow.is_empty() || any(ip, &c.allow))) {
            return Ok(Some(("ip-restriction", page_api::problem(StatusCode::FORBIDDEN, "Forbidden", "this address may not call this API"))));
        }
    }
    if let Some(p) = plan.get("rate-limiting") {
        let c: RateLimiting = read(p)?;
        let id = match c.limit_by {
            LimitBy::Everyone => "everyone".to_string(),
            LimitBy::Key if !who.key_id.is_empty() => format!("key:{}", who.key_id),
            LimitBy::Key | LimitBy::Ip => format!("ip:{}", ip.map(|i| i.to_string()).unwrap_or_default()),
        };
        // A route's own limit counts that route; the app's counts every route together.
        let scope = if route.plugins.iter().any(|q| std::ptr::eq(q, *p)) { format!("{} {}", route.method, route.path) } else { "app".into() };
        let h = |n: &'static str| HeaderName::from_static(n);
        match take(who.page, &scope, &id, &c.windows(), Instant::now()) {
            Ok((limit, left, reset)) => pass.out.extend([(h("ratelimit-limit"), num(limit)), (h("ratelimit-remaining"), num(left)), (h("ratelimit-reset"), num(reset))]),
            Err((limit, wait)) => {
                pass.out.extend([(h("ratelimit-limit"), num(limit)), (h("ratelimit-remaining"), num(0)), (h("ratelimit-reset"), num(wait)), (header::RETRY_AFTER, num(wait))]);
                return Ok(Some(("rate-limiting", page_api::problem(StatusCode::TOO_MANY_REQUESTS, "Too Many Requests", format!("rate limit exceeded; try again in {wait} s")))));
            }
        }
    }
    if let Some(p) = plan.get("request-termination") {
        let c: Termination = read(p)?;
        let status = StatusCode::from_u16(c.status_code).map_err(|e| e.to_string())?;
        return Ok(Some(("request-termination", (status, Json(json!({ "message": c.message }))).into_response())));
    }
    if let Some(p) = plan.get("request-transformer") {
        let c: RequestTransformer = read(p)?;
        for h in &c.remove_headers {
            pass.headers.remove(header_name(h)?);
        }
        for h in &c.add_headers {
            let (k, v) = header_line(h)?;
            pass.headers.insert(k, v);
        }
        if !c.remove_query.is_empty() || !c.add_query.is_empty() {
            let mut q = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in url::form_urlencoded::parse(pass.query.as_bytes()).filter(|(k, _)| !c.remove_query.iter().any(|r| r == k)) {
                q.append_pair(&k, &v);
            }
            for (k, v) in c.add_query.iter().filter_map(|a| a.split_once('=')) {
                q.append_pair(k.trim(), v.trim());
            }
            pass.query = q.finish();
        }
    }
    if let Some(p) = plan.get("proxy-cache") {
        let c: Cache = read(p)?;
        let streaming = pass.headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("text/event-stream"));
        if *method != Method::GET || streaming || route.handler == "auth" {
            pass.out.push((HeaderName::from_static("x-cache-status"), HeaderValue::from_static("Bypass")));
            return Ok(None);
        }
        let mut q: Vec<(String, String)> = url::form_urlencoded::parse(pass.query.as_bytes()).filter(|(k, _)| k != "api_key").map(|(k, v)| (k.into(), v.into())).collect();
        q.sort();
        let vary: Vec<_> = c.vary_headers.iter().map(|h| pass.headers.get(h.as_str()).map(|v| v.as_bytes().to_vec())).collect();
        let key = scoped(who.page, &page_api::hash_key(&format!("{:?}", (&route.method, &route.path, path.trim_matches('/'), q, &who.identity, vary))));
        if let Some(k) = locked(&CACHE).get(&key).filter(|k| k.at.elapsed() < k.ttl) {
            let mut r = (k.status, k.body.clone()).into_response();
            *r.headers_mut() = k.headers.clone();
            r.headers_mut().insert("x-cache-status", HeaderValue::from_static("Hit"));
            r.headers_mut().insert(header::AGE, num(k.at.elapsed().as_secs()));
            return Ok(Some(("cache-hit", r)));
        }
        pass.cache = Some((key, c.cache_ttl));
    }
    Ok(None)
}

fn finish_headers(mut r: Response, pass: &Pass) -> Response {
    for h in &pass.remove_out {
        r.headers_mut().remove(h);
    }
    for (k, v) in &pass.out {
        r.headers_mut().insert(k.clone(), v.clone());
    }
    r
}

/// Keep the backend's answer when a policy asks for it, then change its headers.
pub(crate) async fn finish(page: &str, r: Response, pass: &Pass) -> Response {
    let Some((key, ttl)) = &pass.cache else { return finish_headers(r, pass) };
    // In a block: a borrow of the answer held over the await below would make this future not Send.
    let (control, kind) = {
        let text = |h: HeaderName| r.headers().get(h).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        (text(header::CACHE_CONTROL), text(header::CONTENT_TYPE))
    };
    let keep = r.status() == StatusCode::OK
        && !["no-store", "no-cache", "private"].iter().any(|n| control.contains(n))
        && (kind.contains("json") || kind.starts_with("text/") && !kind.contains("event-stream"));
    if !keep {
        let mut r = finish_headers(r, pass);
        r.headers_mut().insert("x-cache-status", HeaderValue::from_static("Bypass"));
        return r;
    }
    let (parts, body) = r.into_parts();
    let body = match axum::body::to_bytes(body, MAX_ANSWER).await {
        Ok(b) => b,
        Err(_) => return page_api::problem(StatusCode::BAD_GATEWAY, "Bad Gateway", "the answer could not be read"),
    };
    count(page, "cache-miss");
    if body.len() <= CACHE_BODY {
        let mut map = locked(&CACHE);
        if map.len() >= CACHE_ENTRIES {
            map.retain(|_, k| k.at.elapsed() < k.ttl);
        }
        if map.len() >= CACHE_ENTRIES {
            if let Some(old) = map.iter().min_by_key(|(_, k)| k.at).map(|(k, _)| k.clone()) {
                map.remove(&old);
            }
        }
        map.insert(key.clone(), Kept { status: parts.status, headers: parts.headers.clone(), body: body.clone(), at: Instant::now(), ttl: Duration::from_secs(*ttl) });
    }
    let mut r = finish_headers(Response::from_parts(parts, Body::from(body)), pass);
    r.headers_mut().insert("x-cache-status", HeaderValue::from_static("Miss"));
    r
}

/// Forget what a page's API kept: its routes changed, or someone asked.
pub(crate) fn clear_cache(page: &str) -> usize {
    let mut map = locked(&CACHE);
    let before = map.len();
    map.retain(|k, _| !k.starts_with(&scoped(page, "")));
    before - map.len()
}

/// What the gateway has done for one page since the server started.
pub(crate) fn status(page: &str, cfg: &RoutesConfig) -> Value {
    let counts: BTreeMap<String, u64> = locked(&COUNTS).iter().filter(|((p, _), _)| p == page).map(|((_, w), n)| (w.clone(), *n)).collect();
    let kept = locked(&CACHE).iter().filter(|(k, v)| k.starts_with(&scoped(page, "")) && v.at.elapsed() < v.ttl).count();
    let health = locked(&HEALTH);
    let mut targets = vec![];
    for r in cfg.routes.iter().filter(|r| r.handler == "proxy") {
        for t in r.upstream.iter().flat_map(|u| &u.targets) {
            let h = health.get(&scoped(page, &t.url));
            let out = h.and_then(|h| h.out_until).and_then(|t| t.checked_duration_since(Instant::now())).map(|d| d.as_secs() + 1);
            targets.push(json!({ "route": format!("{} {}", r.method, r.path), "url": t.url, "failures": h.map_or(0, |h| h.failures), "out_for_s": out }));
        }
    }
    let n = cfg.plugins.len() + cfg.routes.iter().map(|r| r.plugins.len()).sum::<usize>();
    json!({ "catalog": catalog(), "counts": counts, "cached": kept, "targets": targets, "since": "the server started", "measured": true, "n_considered": n })
}

// ── The proxy handler ───────────────────────────────────────────────────────

const HOP: &[&str] = &["connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "te", "trailer", "transfer-encoding", "upgrade"];
/// What of a service's answer reaches the caller. Not its cookies or its policy headers.
const PASSED_BACK: &[&str] = &["content-type", "content-language", "content-disposition", "cache-control", "etag", "last-modified", "link", "location", "retry-after", "x-request-id"];
const MAX_ANSWER: usize = 16 * 1024 * 1024;

/// Take the caller's credentials for THIS API off before policies run, so what
/// a policy adds is sent on and what the caller signed in with is not.
pub(crate) fn drop_credentials(headers: &mut HeaderMap) {
    for h in ["authorization", "cookie", "origin", "referer", "x-consumer-id"] {
        headers.remove(h);
    }
}

fn parse_target(url: &str) -> Result<url::Url, String> {
    let u = url::Url::parse(url.trim()).map_err(|e| format!("{url:?} is not an address: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err(format!("{url:?}: use an http or https address"));
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(format!("{}: an address may not carry a password", u.host_str().unwrap_or("")));
    }
    Ok(u)
}

/// One path segment with its `%xx` read, or refused when it could leave its place.
fn segment(s: &str) -> Result<String, String> {
    let v = super::fs::parse_qs(&format!("s={}", s.replace('+', "%2B").replace('&', "%26"))).pop().map(|(_, v)| v).unwrap_or_default();
    if v == "." || v == ".." || v.contains(['/', '\\', '\0']) {
        return Err("the path is not allowed".into());
    }
    Ok(v)
}

/// The service's address for this call: its path with the route's `:params`
/// put in, then whatever matched the route's `*`, then the caller's query.
/// Every part a caller controls stays one path segment.
fn address(target: &str, route: &str, path: &str, query: &str) -> Result<url::Url, String> {
    let base = parse_target(target)?;
    let (route, path): (Vec<&str>, Vec<&str>) = (route.trim_matches('/').split('/').collect(), path.trim_matches('/').split('/').collect());
    let mut params = HashMap::new();
    let mut rest: &[&str] = &[];
    for (i, r) in route.iter().enumerate() {
        if *r == "*" {
            rest = path.get(i..).unwrap_or(&[]);
        } else if let (Some(name), Some(v)) = (r.strip_prefix(':'), path.get(i)) {
            params.insert(name, *v);
        }
    }
    let mut out = base.clone();
    {
        let mut segs = out.path_segments_mut().map_err(|_| "the address has no path".to_string())?;
        segs.clear();
        for s in base.path_segments().into_iter().flatten().filter(|s| !s.is_empty()) {
            let s = match s.strip_prefix(':') {
                Some(name) => params.get(name).copied().ok_or_else(|| format!("the route has no :{name}"))?,
                None => s,
            };
            segs.push(&segment(s)?);
        }
        for s in rest.iter().filter(|s| !s.is_empty()) {
            segs.push(&segment(s)?);
        }
    }
    let theirs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes()).filter(|(k, _)| k != "api_key").map(|(k, v)| (k.into(), v.into())).collect();
    if !theirs.is_empty() {
        out.query_pairs_mut().extend_pairs(theirs);
    }
    Ok(out)
}

/// Private addresses the owner lets the gateway reach, `host:port` each, in
/// server.env. Without this a public app could be pointed at this machine's own
/// services, which trust callers from this machine.
const PRIVATE_ENV: &str = "AMUX_GATEWAY_PRIVATE_UPSTREAMS";

fn reachable(host: &str, port: u16, private: &str) -> Result<std::net::SocketAddr, String> {
    use std::net::ToSocketAddrs;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<_> = (bare, port).to_socket_addrs().map_err(|e| format!("{host} was not found: {e}"))?.collect();
    let first = *addrs.first().ok_or_else(|| format!("{host} was not found"))?;
    let named = private.split(',').any(|p| p.trim() == format!("{host}:{port}"));
    if named || addrs.iter().all(|a| super::conversations::public_ip(a.ip())) {
        return Ok(first);
    }
    Err(format!("{host} is a private address; the owner can allow it with {PRIVATE_ENV}={host}:{port} in server.env"))
}

struct Failed {
    connected: bool,
    timeout: bool,
    why: String,
}

/// Targets in the order to try them: weighted turns, the ones that keep failing left out.
fn order(page: &str, up: &Upstream, turn: u64) -> Vec<String> {
    let now = Instant::now();
    let health = locked(&HEALTH);
    let live: Vec<(&Target, u64)> = up.targets.iter().map(|t| (t, u64::from(t.weight.unwrap_or(1))))
        .filter(|(t, w)| *w > 0 && health.get(&scoped(page, &t.url)).and_then(|h| h.out_until).is_none_or(|u| u <= now)).collect();
    let total: u64 = live.iter().map(|(_, w)| w).sum();
    if total == 0 {
        return vec![];
    }
    let mut at = turn % total;
    let mut first = 0;
    for (i, (_, w)) in live.iter().enumerate() {
        if at < *w {
            first = i;
            break;
        }
        at -= w;
    }
    live.iter().cycle().skip(first).take(live.len()).map(|(t, _)| t.url.clone()).collect()
}

fn note(page: &str, url: &str, max: u32, failed: bool) {
    let mut map = locked(&HEALTH);
    let h = map.entry(scoped(page, url)).or_default();
    if !failed {
        *h = Health::default();
        return;
    }
    h.failures += 1;
    if max > 0 && h.failures >= max {
        h.out_until = Some(Instant::now() + OUT_FOR);
        tracing::warn!(target: "amux::page_api", page, url, failures = h.failures, out_s = OUT_FOR.as_secs(), measured = true, n_considered = 1,
            verdict = "page_gateway_target_out", "a service failed several times in a row and is left alone for a while");
    }
}

/// The caller hears that the service failed; the reason, which can name it, goes to the log.
fn no_answer(page: &str, path: &str, why: &str, status: StatusCode) -> Response {
    count(page, "upstream-failed");
    tracing::warn!(target: "amux::page_api", page, path, why, status = status.as_u16(), measured = true, n_considered = 1,
        verdict = "page_gateway_upstream_failed", "a proxied route got no usable answer");
    page_api::problem(status, status.canonical_reason().unwrap_or("Bad Gateway"), "the service behind this API did not answer")
}

/// Answer a route from its service.
pub(crate) async fn proxy(page: &str, route: &RouteSpec, method: &Method, path: &str, pass: &Pass, body: Bytes, key_id: &str) -> Response {
    static TURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(up) = route.upstream.as_ref() else {
        return page_api::problem(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error", "this route has no service");
    };
    let private = super::settings::effective_env(&crate::config::amux_home(), PRIVATE_ENV).unwrap_or_default();
    let targets = order(page, up, TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    if targets.is_empty() {
        return no_answer(page, path, "every target has failed several times in a row", StatusCode::SERVICE_UNAVAILABLE);
    }
    let max = up.max_failures.unwrap_or(MAX_FAILURES);
    let tries = up.retries.unwrap_or(RETRIES).min(5) as usize + 1;
    let idempotent = matches!(*method, Method::GET | Method::HEAD | Method::PUT | Method::DELETE);
    let mut last = Failed { connected: false, timeout: false, why: String::new() };
    for (i, target) in targets.iter().cycle().take(tries).enumerate() {
        let url = match address(target, &route.path, path, &pass.query) {
            Ok(u) => u,
            Err(e) => return page_api::problem(StatusCode::BAD_REQUEST, "Bad Request", e),
        };
        match once(&url, up, method, &pass.headers, body.clone(), key_id, &private).await {
            Ok(r) => {
                let failed = matches!(r.status().as_u16(), 500 | 502..=504);
                note(page, target, max, failed);
                if !(failed && idempotent && i + 1 < tries) {
                    return r;
                }
            }
            Err(f) => {
                note(page, target, max, true);
                let stop = f.connected && !idempotent;
                last = f;
                if stop {
                    break;
                }
            }
        }
    }
    no_answer(page, path, &last.why, if last.timeout { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY })
}

async fn once(url: &url::Url, up: &Upstream, method: &Method, headers: &HeaderMap, body: Bytes, key_id: &str, private: &str) -> Result<Response, Failed> {
    let not = |why: String| Failed { connected: false, timeout: false, why };
    let host = url.host_str().unwrap_or("").to_string();
    let port = url.port_or_known_default().unwrap_or(443);
    let (h, p) = (host.clone(), private.to_string());
    let addr = tokio::task::spawn_blocking(move || reachable(&h, port, &p)).await.map_err(|e| not(e.to_string()))?.map_err(not)?;
    // Pinned to the address just checked, and no redirects: neither can lead somewhere private.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(up.timeout_secs.unwrap_or(30).clamp(1, 120)))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve(host.trim_start_matches('[').trim_end_matches(']'), addr)
        .build()
        .map_err(|e| not(e.to_string()))?;
    let mut send = HeaderMap::new();
    for (k, v) in headers {
        let n = k.as_str();
        let ours = ["host", "content-length", "accept-encoding", "expect", "forwarded", "x-real-ip"].contains(&n)
            || ["x-amux-", "x-forwarded-", "cf-"].iter().any(|p| n.starts_with(p));
        if !ours && !HOP.contains(&n) {
            send.append(k.clone(), v.clone());
        }
    }
    if let Some(v) = HeaderValue::from_str(key_id).ok().filter(|v| !v.is_empty()) {
        send.insert("x-consumer-id", v);
    }
    let fail = |e: reqwest::Error| Failed { connected: !e.is_connect(), timeout: e.is_timeout(), why: e.without_url().to_string() };
    let mut r = client.request(method.clone(), url.clone()).headers(send).body(body).send().await.map_err(fail)?;
    let mut out = HeaderMap::new();
    for (k, v) in r.headers().iter().filter(|(k, _)| PASSED_BACK.contains(&k.as_str())) {
        out.append(k.clone(), v.clone());
    }
    // Inside amux this answer is on the dashboard's own address: whatever the
    // service sent must not run there.
    out.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'"));
    out.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    let status = r.status();
    let mut bytes = Vec::new();
    while let Some(c) = r.chunk().await.map_err(fail)? {
        if bytes.len() + c.len() > MAX_ANSWER {
            return Err(Failed { connected: true, timeout: false, why: format!("the answer is over {MAX_ANSWER} bytes") });
        }
        bytes.extend_from_slice(&c);
    }
    let mut resp = (status, bytes).into_response();
    *resp.headers_mut() = out;
    Ok(resp)
}

#[cfg(test)]
#[path = "page_gateway_tests.rs"]
mod tests;
