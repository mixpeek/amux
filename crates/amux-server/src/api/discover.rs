//! Discovery: everything amux can do, for an agent pointed at it (owner,
//! 2026-11-27: "make sure all amux capabilities/apis/featuers are
//! discoverable via api and mcp. We should be able to point an agent to amux
//! and it should be able to figure everything out and how to use amux
//! appropriately and troubleshoot").
//!
//! The catalog is the code's own words: build.rs reads every API module's
//! `//!` doc and the routes it defines, and the route table
//! (`request_log::ROUTE_TABLE`) gives every route and its methods. Nothing here
//! is a second description to keep in step (A10); a new module or route shows
//! up on the next build. The one hand-written page is `docs/agents.md` (what
//! amux is, auth, conventions, troubleshooting), served as the guide.
//!
//!   GET  /llms.txt                     the guide and the family index, as markdown (no data in it, so no login)
//!   GET  /api/discover                 the guide, every family with a summary and its route count, coverage
//!   GET  /api/discover/{family}        one family: its routes and methods, and the docs of the modules that serve them
//!   GET  /api/discover/search?q=       families and modules whose docs or paths match the words
//!   GET  /api/openapi.json             every route as an OpenAPI 3.1 document, for codegen and importers
//!   POST /api/mcp-server               the same as an MCP server (JSON-RPC over HTTP): tools discover,
//!                                      search, call, troubleshoot, session, ask, events; resources amux://guide and
//!                                      amux://family/<name>
//!
//! The MCP `call` tool reaches any /api route on loopback with the CALLER's own
//! identity headers (bearer, worker header, cookie), so every gate, owner-only
//! refusal and attribution applies exactly as if the caller had called the
//! route itself; it never acts as the owner on a worker's behalf.
//!
//! Coverage is measured, not claimed: `/api/discover` says how many routes map
//! to a documented module and lists the ones that do not.

use super::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

mod catalog {
    include!(concat!(env!("OUT_DIR"), "/api_catalog.rs"));
}

pub const GUIDE: &str = include_str!("../../../../docs/agents.md");

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/discover", get(index_route))
        .route("/api/openapi.json", get(openapi_route))
        .route("/api/discover/search", get(search_route))
        .route("/api/discover/{family}", get(family_route))
        .route("/api/mcp-server", post(mcp_route))
}

pub fn public_routes() -> Router<AppState> {
    Router::new().route("/llms.txt", get(llms_route))
}

/// The family a route belongs to: `/api/<family>/...`, else its first segment.
pub(crate) fn family_of(path: &str) -> String {
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if segs.first() == Some(&"api") && segs.len() > 1 {
        segs[1].to_string()
    } else {
        segs.first().map(|s| s.to_string()).unwrap_or_default()
    }
}

fn norm(p: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in p.chars() {
        match c {
            '{' => { inside = true; out.push_str("{}"); }
            '}' => inside = false,
            _ if inside => {}
            _ => out.push(c),
        }
    }
    let t = out.trim_end_matches('/');
    if t.is_empty() { "/".into() } else { t.to_string() }
}

fn doc_of(module: &str) -> Option<&'static str> {
    catalog::MODULE_DOCS.iter().find(|(m, _)| *m == module).map(|(_, d)| *d)
}

/// The first paragraph of a doc, on one line and at most ~240 characters.
fn summary_of(doc: &str) -> String {
    let para: Vec<&str> = doc.lines().take_while(|l| !l.trim().is_empty()).map(str::trim).collect();
    let s = para.join(" ");
    if s.chars().count() > 240 { format!("{}...", s.chars().take(237).collect::<String>()) } else { s }
}

/// One route of the table with the modules that serve it.
#[derive(Clone)]
struct Route {
    path: &'static str,
    methods: Vec<&'static str>,
    modules: Vec<String>,
}

/// Every route, grouped by family, each with its modules: the module that
/// defines it, else the modules of the family's other routes, else a module
/// named for the family.
fn families() -> BTreeMap<String, Vec<Route>> {
    let mut by_path: HashMap<&str, Vec<&str>> = HashMap::new();
    for (p, m) in catalog::ROUTE_MODULES {
        by_path.entry(p).or_default().push(m);
    }
    let mut out: BTreeMap<String, Vec<Route>> = BTreeMap::new();
    for r in super::request_log::ROUTE_TABLE {
        let n = norm(r.path);
        let mods: Vec<String> = by_path.get(n.as_str()).map(|v| v.iter().map(|s| s.to_string()).collect()).unwrap_or_default();
        out.entry(family_of(r.path)).or_default().push(Route { path: r.path, methods: r.methods.to_vec(), modules: mods });
    }
    for routes in out.values_mut() {
        let fam_mods: BTreeSet<String> = routes.iter().flat_map(|r| r.modules.clone()).collect();
        for r in routes.iter_mut() {
            if r.modules.is_empty() {
                r.modules = fam_mods.iter().cloned().collect();
            }
        }
    }
    for (fam, routes) in out.iter_mut() {
        let guess = fam.replace('-', "_");
        if routes.iter().all(|r| r.modules.is_empty()) && doc_of(&guess).is_some() {
            for r in routes.iter_mut() {
                r.modules = vec![guess.clone()];
            }
        }
    }
    out
}

fn family_summary(routes: &[Route]) -> (String, Vec<String>) {
    let mods: BTreeSet<String> = routes.iter().flat_map(|r| r.modules.clone()).collect();
    let mods: Vec<String> = mods.into_iter().collect();
    let summary = mods.iter().filter_map(|m| doc_of(m)).map(summary_of).next().unwrap_or_default();
    (summary, mods)
}

/// The index: the guide, every family with its summary, and how much of the
/// route table maps to a documented module.
pub(crate) fn index() -> Value {
    let fams = families();
    let mut list = Vec::new();
    let (mut total, mut documented) = (0usize, 0usize);
    let mut undocumented = Vec::new();
    for (fam, routes) in &fams {
        let (summary, mods) = family_summary(routes);
        for r in routes {
            total += 1;
            if r.modules.iter().any(|m| doc_of(m).is_some()) {
                documented += 1;
            } else {
                undocumented.push(r.path);
            }
        }
        list.push(json!({ "family": fam, "summary": summary, "routes": routes.len(), "modules": mods, "detail": format!("/api/discover/{fam}") }));
    }
    json!({
        "about": "amux runs a fleet of coding-agent workers on one machine and gives them and you an HTTP API over everything they share. Read `guide` first; then GET /api/discover/<family> for any family below, or GET /api/discover/search?q=<words>.",
        "guide": GUIDE,
        "families": list,
        "coverage": { "routes": total, "documented": documented, "undocumented": undocumented, "modules_with_docs": catalog::MODULE_DOCS.len() },
        "mcp": { "endpoint": "/api/mcp-server", "transport": "streamable-http (JSON-RPC over POST)", "tools": tool_defs().as_array().map(|t| t.iter().filter_map(|d| d["name"].as_str().map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default() },
        "troubleshoot": ["GET /health", "GET /api/pull", "GET /api/health/invariants", "GET /api/logs/analyze?since_h=1", "GET /api/debug/routes"],
        "events": "GET /api/subscriptions/catalog",
        "measured": true, "n_considered": total,
    })
}

/// The index without the guide's text or module lists: each family as one
/// line, `name (route count): summary`, the guide's headings, and how to read
/// more. What the MCP `discover` tool returns with no family (AF-1730: the full
/// index was 122 KB per call); `full: true` returns [`index`].
pub(crate) fn index_compact() -> Value {
    let fams = families();
    let list: Vec<Value> = fams
        .iter()
        .map(|(fam, routes)| {
            let (summary, _) = family_summary(routes);
            let line = clip(first_sentence(&summary), 72);
            Value::String(if line.is_empty() { format!("{fam} ({})", routes.len()) } else { format!("{fam} ({}): {line}", routes.len()) })
        })
        .collect();
    let headings: Vec<&str> = GUIDE.lines().filter_map(|l| l.strip_prefix("## ")).map(str::trim).collect();
    json!({
        "about": "amux runs a fleet of coding-agent workers on one machine and gives them and you an HTTP API over everything they share.",
        "families_format": "name (route count): summary",
        "families": list,
        "guide_headings": headings,
        "more": {
            "family": "discover with family=<name>: its routes, methods and the docs of the code that serves them",
            "guide": "the amux://guide resource, or discover with full=true (the guide, every family's modules and route coverage)",
            "search": "search with q=<words> (limit, default 8)",
            "session": "session with worker=<name>: is it working, idle or waiting on the owner",
            "troubleshoot": "troubleshoot: one verdict (ok, wait, degraded) and its reason",
        },
        "mcp_tools": tool_defs().as_array().map(|t| t.iter().filter_map(|d| d["name"].as_str().map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default(),
        "measured": true, "n_considered": fams.len(),
    })
}

/// The first sentence of a summary (up to the first ". ").
fn first_sentence(s: &str) -> &str {
    match s.find(". ") {
        Some(i) => &s[..=i],
        None => s,
    }
}

pub(crate) fn family(name: &str) -> Option<Value> {
    let fams = families();
    let routes = fams.get(name)?;
    let (summary, mods) = family_summary(routes);
    let docs: Vec<Value> = mods.iter().filter_map(|m| doc_of(m).map(|d| json!({ "module": m, "doc": d }))).collect();
    Some(json!({
        "family": name, "summary": summary,
        "routes": routes.iter().map(|r| json!({ "path": r.path, "methods": r.methods, "modules": r.modules })).collect::<Vec<_>>(),
        "modules": docs,
        "measured": true, "n_considered": routes.len(),
    }))
}

/// How many search results to return: `limit` (a number or a numeric string),
/// default 8, at least 1 and at most 30 (AF-1730: `{"limit":2}` was ignored
/// and every call carried 12 results, about 16 KB).
pub(crate) fn search_limit(raw: Option<&Value>) -> usize {
    let n = match raw {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match n.filter(|n| n.is_finite()) {
        Some(n) => (n as i64).clamp(SEARCH_LIMIT_MIN, SEARCH_LIMIT_MAX) as usize,
        None => SEARCH_LIMIT_DEFAULT,
    }
}

const SEARCH_LIMIT_DEFAULT: usize = 8;
const SEARCH_LIMIT_MIN: i64 = 1;
const SEARCH_LIMIT_MAX: i64 = 30;

/// A line cut to `max` characters, marked when it was cut.
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() > max { format!("{}...", s.chars().take(max.saturating_sub(3)).collect::<String>()) } else { s.to_string() }
}

/// Families and modules whose docs or route paths hold the words, best first,
/// each compact: its summary, up to 3 matching routes and 2 matching lines,
/// and where to read the rest. At most `limit` results (see [`search_limit`]).
pub(crate) fn search(q: &str, limit: usize) -> Value {
    let words: Vec<String> = q.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '.' && c != '-').filter(|w| w.len() > 1).map(str::to_lowercase).collect();
    if words.is_empty() {
        return json!({ "query": q, "results": [], "measured": false, "n_considered": 0, "why_unmeasured": "give q some words" });
    }
    let fams = families();
    // Each family's searchable text: its route paths and its modules' doc lines.
    let texts: Vec<(&String, String, &Vec<Route>, Vec<String>)> = fams
        .iter()
        .map(|(fam, routes)| {
            let (summary, mods) = family_summary(routes);
            (fam, summary, routes, mods)
        })
        .collect();
    let lowered: Vec<String> = texts
        .iter()
        .map(|(_, _, routes, mods)| {
            let mut t: String = routes.iter().map(|r| r.path.to_lowercase()).collect::<Vec<_>>().join(" ");
            for m in mods {
                t.push(' ');
                t.push_str(&doc_of(m).unwrap_or("").to_lowercase());
            }
            t
        })
        .collect();
    // How many families each word reaches. A word nearly every family
    // mentions ("worker") says little about where to look; one few do
    // ("history") says a lot. Each hit is weighted by ln(N / reach), so
    // "worker message history" is a question about history (AF-1717).
    let n = fams.len().max(1);
    let reach: Vec<usize> = words
        .iter()
        .map(|w| {
            texts.iter().zip(&lowered).filter(|((fam, ..), t)| fam.contains(w.as_str()) || t.contains(w.as_str())).count()
        })
        .collect();
    let weight: Vec<f64> = reach.iter().map(|&r| ((n as f64 + 1.0) / (r as f64 + 1.0)).ln().max(0.1)).collect();
    let mut results: Vec<(f64, Value)> = Vec::new();
    for (fam, summary, routes, mods) in &texts {
        let mut lines: Vec<String> = Vec::new();
        let mut paths: Vec<&str> = Vec::new();
        // Per word: does the family's name hold it, and on how many routes and
        // doc lines. Counts saturate (ln), so a family is ranked by how much
        // it is ABOUT each word rather than by how big it is: "workers" has
        // the most routes and mentions "worker" on nearly all of them.
        let mut n_paths = vec![0usize; words.len()];
        let mut n_lines = vec![0usize; words.len()];
        for r in routes.iter() {
            let p = r.path.to_lowercase();
            let mut any = false;
            for (i, w) in words.iter().enumerate() {
                if p.contains(w.as_str()) {
                    n_paths[i] += 1;
                    any = true;
                }
            }
            if any {
                paths.push(r.path);
            }
        }
        for m in mods {
            if let Some(d) = doc_of(m) {
                for l in d.lines() {
                    let ll = l.to_lowercase();
                    let mut any = false;
                    for (i, w) in words.iter().enumerate() {
                        if ll.contains(w.as_str()) {
                            n_lines[i] += 1;
                            any = true;
                        }
                    }
                    if any && lines.len() < 2 {
                        lines.push(clip(&format!("{m}: {}", l.trim()), 200));
                    }
                }
            }
        }
        // A family named by ANY word of the query counts, not only the first.
        let score: f64 = words
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let named = if fam.contains(w.as_str()) { 10.0 } else { 0.0 };
                weight[i] * (named + 3.0 * (n_paths[i] as f64).ln_1p() + 2.0 * (n_lines[i] as f64).ln_1p())
            })
            .sum();
        if score > 0.0 {
            results.push((score, json!({ "family": fam, "summary": summary, "matching_routes": paths.into_iter().take(3).collect::<Vec<_>>(), "matching_lines": lines, "detail": format!("/api/discover/{fam}"), "score": (score * 10.0).round() / 10.0 })));
        }
    }
    results.sort_by(|a, b| b.0.total_cmp(&a.0));
    let matched = results.len();
    json!({ "query": q, "limit": limit, "matched": matched, "results": results.into_iter().take(limit).map(|(_, v)| v).collect::<Vec<_>>(), "measured": true, "n_considered": fams.len(),
        "word_reach": words.iter().zip(&reach).map(|(w, r)| (w.clone(), json!(r))).collect::<serde_json::Map<String, Value>>() })
}

/// The guide and the family index as markdown: what an agent reads first.
pub(crate) fn llms_txt() -> String {
    let mut s = String::from(GUIDE);
    s.push_str("\n## Machine-readable\n\n- MCP server: `POST /api/mcp-server` (JSON-RPC 2.0 over HTTP), tools discover, search, call, troubleshoot, session, ask, events. Use it when you work in turns.\n- OpenAPI 3.1: `GET /api/openapi.json`, every route, for codegen and importers.\n");
    s.push_str("\n## Every family\n\nEach links to its routes and the docs of the code that serves it (`GET /api/discover/<family>`).\n\n");
    for (fam, routes) in families() {
        let (summary, _) = family_summary(&routes);
        s.push_str(&format!("- `{fam}` ({} route{}): {}\n", routes.len(), if routes.len() == 1 { "" } else { "s" }, if summary.is_empty() { "no module docs".into() } else { summary }));
    }
    s
}

async fn index_route() -> Response {
    Json(index()).into_response()
}

async fn family_route(Path(name): Path<String>) -> Response {
    match family(&name) {
        Some(v) => Json(v).into_response(),
        None => {
            let close: Vec<String> = families().keys().filter(|f| f.contains(&name) || name.contains(f.as_str())).cloned().collect();
            (StatusCode::NOT_FOUND, Json(json!({ "error": format!("no family {name}"), "code": "discover_unknown_family",
                "close": close, "next": "GET /api/discover for every family, or /api/discover/search?q=<words>" }))).into_response()
        }
    }
}

async fn search_route(Query(q): Query<HashMap<String, String>>) -> Response {
    let limit = search_limit(q.get("limit").map(|l| Value::String(l.clone())).as_ref());
    Json(search(q.get("q").map(String::as_str).unwrap_or(""), limit)).into_response()
}

// ---- OpenAPI ------------------------------------------------------------------
//
// THE HTTP CONTRACT, IN THE STANDARD FORM (owner, 2026-12-15: discovery across
// MCP and OpenAPI, whichever is best practice). They answer different callers:
// an agent that works in turns uses the MCP server (progressive discovery:
// discover, search, then call), and anything that reads a machine contract
// (codegen, an OpenAPI importer, GPT Actions, another agent framework) reads
// this. It is generated from the same route table and module docs as
// /api/discover, so it cannot drift from what the server mounts. Request and
// response bodies are mostly untyped JSON in the handlers, so it does not
// invent schemas: each operation names the family docs that describe its body.

fn openapi_path(path: &str) -> String {
    path.replace("{*", "{")
}

fn path_params(path: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = path;
    while let Some(i) = rest.find('{') {
        let Some(j) = rest[i..].find('}') else { break };
        let name = rest[i + 1..i + j].trim_start_matches('*');
        out.push(json!({ "name": name, "in": "path", "required": true, "schema": { "type": "string" } }));
        rest = &rest[i + j + 1..];
    }
    out
}

fn operation_id(method: &str, path: &str) -> String {
    let mut id = method.to_ascii_lowercase();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        let seg = seg.trim_start_matches('{').trim_end_matches('}').trim_start_matches('*');
        id.push('_');
        id.extend(seg.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }));
    }
    id
}

/// The OpenAPI 3.1 document for every routed path.
pub(crate) fn openapi() -> Value {
    let mut paths = serde_json::Map::new();
    let mut tags = Vec::new();
    let mut operations = 0usize;
    for (fam, routes) in families() {
        let (summary, _) = family_summary(&routes);
        tags.push(json!({ "name": fam, "description": summary,
            "externalDocs": { "description": "this family's routes and the docs of the code that serves them",
                              "url": format!("/api/discover/{fam}") } }));
        for r in routes {
            let p = openapi_path(r.path);
            let item = paths.entry(p.clone()).or_insert_with(|| json!({})).as_object_mut().cloned().unwrap_or_default();
            let mut item = item;
            // "*" is a route mounted for any method: document the usual two.
            let methods: Vec<&str> = if r.methods.contains(&"*") { vec!["GET", "POST"] } else { r.methods.clone() };
            for m in methods {
                let mut op = json!({
                    "operationId": operation_id(m, r.path),
                    "tags": [fam],
                    "summary": format!("{m} {}", r.path),
                    "description": format!("Served by {}. Request fields, refusal codes and examples: GET /api/discover/{fam}.",
                                           if r.modules.is_empty() { "(no documented module)".to_string() } else { r.modules.join(", ") }),
                    "parameters": path_params(r.path),
                    "responses": { "default": { "description": "JSON. A refusal names its code and why; see the family docs.",
                                                "content": { "application/json": { "schema": {} } } } },
                });
                if matches!(m, "POST" | "PUT" | "PATCH") {
                    op["requestBody"] = json!({ "required": false, "description": format!("JSON fields per GET /api/discover/{fam}."),
                        "content": { "application/json": { "schema": { "type": "object" } } } });
                }
                if r.methods.contains(&"*") {
                    op["x-amux-any-method"] = json!(true);
                }
                item.insert(m.to_ascii_lowercase(), op);
                operations += 1;
            }
            paths.insert(p, Value::Object(item));
        }
    }
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "amux",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Every route this amux server mounts, generated from its route table and module docs. Agents that work in turns should use the MCP server instead (x-amux-mcp): discover, search, then call.",
        },
        "servers": [{ "url": "/" }],
        "security": [{ "owner": [] }, { "worker": [], "workerToken": [] }],
        "components": { "securitySchemes": {
            "owner": { "type": "http", "scheme": "bearer", "description": "The owner's token (~/.amux/auth_token); the dashboard sends it." },
            "worker": { "type": "apiKey", "in": "header", "name": "X-Amux-Session", "description": "The calling worker's name." },
            "workerToken": { "type": "apiKey", "in": "header", "name": "X-Amux-Worker-Token", "description": "That worker's minted token (AMUX_WORKER_TOKEN); the amux CLI sends it." },
        } },
        "tags": tags,
        "paths": paths,
        "x-amux-mcp": { "endpoint": "/api/mcp-server", "transport": "JSON-RPC 2.0 over HTTP POST",
                        "tools": tool_defs().as_array().map(|a| a.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect::<Vec<_>>()).unwrap_or_default() },
        "x-amux-operations": operations,
    })
}

async fn openapi_route() -> Response {
    let doc = openapi();
    tracing::debug!(measured = true, n_considered = doc["x-amux-operations"].as_u64().unwrap_or(0),
        verdict = "openapi_served", "discover: the OpenAPI document was served");
    Json(doc).into_response()
}

async fn llms_route() -> Response {
    ([(axum::http::header::CONTENT_TYPE, "text/markdown; charset=utf-8")], llms_txt()).into_response()
}

// ---- MCP ----------------------------------------------------------------------------------

const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// A tool result carries its value once (AF-1730). `structuredContent` holds
/// all of it; the text item is the minified JSON when that is small, else a
/// one-line headline that points at `structuredContent`. It used to be the
/// whole value pretty-printed beside the same value, so every call paid twice.
pub(crate) fn text_result(v: &Value, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": result_text(v) }], "structuredContent": v, "isError": is_error })
}

/// At or under this many bytes, the text item is the minified JSON itself.
const TEXT_INLINE_MAX: usize = 1500;

fn result_text(v: &Value) -> String {
    let min = serde_json::to_string(v).unwrap_or_default();
    if min.len() <= TEXT_INLINE_MAX {
        return min;
    }
    format!("{} ({} bytes; full result in structuredContent)", headline(v), min.len())
}

/// One line that says what a result is, from the fields the tools return.
fn headline(v: &Value) -> String {
    let str_of = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    if let Some(e) = str_of("error") {
        return format!("error: {}", clip(e, 300));
    }
    if let (Some(verdict), Some(reason)) = (str_of("verdict"), str_of("reason")) {
        let line = if reason.starts_with(verdict) { reason.to_string() } else { format!("{verdict}: {reason}") };
        return clip(&line, 400);
    }
    if let Some(rs) = v.get("results").and_then(Value::as_array) {
        let names: Vec<&str> = rs.iter().filter_map(|r| r["family"].as_str()).collect();
        return format!("{} result(s): {}", rs.len(), names.join(", "));
    }
    if let Some(fs) = v.get("families").and_then(Value::as_array) {
        return format!("{} API families; discover with family=<name> for one", fs.len());
    }
    if let Some(f) = str_of("family") {
        let n = v.get("routes").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
        return format!("family {f}: {n} route(s)");
    }
    if let Some(st) = v.get("status").and_then(Value::as_u64) {
        return format!("HTTP {st}");
    }
    let keys: Vec<&str> = v.as_object().map(|o| o.keys().map(String::as_str).take(12).collect()).unwrap_or_default();
    format!("fields: {}", keys.join(", "))
}

pub(crate) fn tool_defs() -> Value {
    let ro = json!({ "readOnlyHint": true, "destructiveHint": false, "openWorldHint": false });
    json!([
        { "name": "discover", "title": "What amux can do",
          "description": "With no family: every API family with its route count and a one-line summary, the guide's headings and how to read more (full=true adds the whole guide and each family's modules). With a family (for example crm, board, workers, schedules): its routes, methods and the docs of the code that serves them, including request bodies and refusal codes.",
          "inputSchema": { "type": "object", "properties": { "family": { "type": "string" }, "full": { "type": "boolean", "description": "with no family: the full index, guide text included" } } }, "annotations": ro },
        { "name": "search", "title": "Find where something is",
          "description": "Families and modules whose docs or routes match the words, best first, each with its summary, up to 3 matching routes and 2 matching lines. Use it for a task (\"send email\", \"schedule a shell command\") or a refusal code you got back.",
          "inputSchema": { "type": "object", "properties": { "q": { "type": "string" }, "limit": { "type": "number", "description": "results to return, default 8, 1 to 30" } }, "required": ["q"] }, "annotations": ro },
        { "name": "call", "title": "Call the amux API",
          "description": "Call any amux route (a path starting /api/ or /health) as yourself: your identity headers go with it, so every gate, owner-only refusal and attribution applies. Returns the status and the JSON body. Read the family's docs first with discover.",
          "inputSchema": { "type": "object", "properties": {
              "method": { "type": "string", "enum": ["GET", "POST", "PATCH", "PUT", "DELETE"] },
              "path": { "type": "string", "description": "for example /api/board?all=1" },
              "body": { "type": "object" } }, "required": ["method", "path"] },
          "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false } },
        { "name": "troubleshoot", "title": "What is wrong right now",
          "description": "One verdict, ok, wait or degraded, with its reason, from /health, /api/pull, the invariants, the log errors over since_h hours (default 1) and the machine's pressure (/api/resources); then the counts behind it. wait means the machine or a deploy is busy and heavy work should wait; degraded means something is broken. detail=true adds every source's full payload.",
          "inputSchema": { "type": "object", "properties": { "since_h": { "type": "number" }, "detail": { "type": "boolean" } } }, "annotations": ro },
        { "name": "session", "title": "Is this worker working or waiting on the owner",
          "description": "One worker in one answer: its status and who decided it, its current card and task, its goal (text, active, met), what it is blocked on (its needsyou cards and any menu waiting at its terminal), when it last made progress, its steering queue depth and its background jobs. state is needs_owner, working, idle, or the worker's status.",
          "inputSchema": { "type": "object", "properties": { "worker": { "type": "string", "description": "the worker's name" } }, "required": ["worker"] }, "annotations": ro },
        { "name": "ask", "title": "Ask a worker and wait for its answer",
          "description": "Send text to a worker as yourself (POST /api/sessions/<worker>/send, or /steer with via=steer) and wait up to wait_s seconds (default 120, 5 to 600) for that worker's reply to this message (GET /api/history/<history_id>/reply, read every 3 s). Returns history_id, found, reply_text, ended and waited_s. When the worker has not answered in time, found is false: keep the history_id and read GET /api/history/<history_id>/reply later with call.",
          "inputSchema": { "type": "object", "properties": {
              "worker": { "type": "string", "description": "the worker's name" },
              "text": { "type": "string" },
              "wait_s": { "type": "number", "description": "seconds to wait for the reply, default 120, 5 to 600" },
              "via": { "type": "string", "enum": ["send", "steer"], "description": "send (default) delivers now or queues behind a busy worker; steer always queues for the next turn boundary" } }, "required": ["worker", "text"] },
          "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false } },
        { "name": "work", "title": "Start a Work terminal, or check on one",
          "description": "Home > Work: a fresh Claude Code terminal for one task, with nothing tied to it (no board, groups or schedules). It shuts down after expire_minutes idle (30 when a worker started it, never when a person did, unless set) and wakes on the next send. action=start with text opens one already working on text and returns its name; list shows every one with its status (starting, working, waiting, ready, finished); read returns a name's status and recent conversation; send says more to it.",
          "inputSchema": { "type": "object", "properties": {
              "action": { "type": "string", "enum": ["start", "list", "read", "send"] },
              "text": { "type": "string", "description": "start: the task; send: the message" },
              "name": { "type": "string", "description": "read, send: the name start returned" },
              "model": { "type": "string", "description": "start: a model id; empty is the default" },
              "provider": { "type": "string", "description": "start: claude, codex, gemini, ...; needed when the model is not Claude's" },
              "expire_minutes": { "type": "number", "description": "start: idle minutes before it shuts down, 1 to 10080; 0 is never" } }, "required": ["action"] },
          "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false } },
        { "name": "events", "title": "Events you can subscribe to",
          "description": "Every event type amux emits: count, meaning and fields. Pass type for one type with an example. Subscribe with POST /api/subscriptions instead of polling.",
          "inputSchema": { "type": "object", "properties": { "type": { "type": "string" } } }, "annotations": ro },
    ])
}

fn resources() -> Value {
    let mut list = vec![json!({ "uri": "amux://guide", "name": "guide", "title": "amux for agents", "mimeType": "text/markdown" })];
    for (fam, routes) in families() {
        let (summary, _) = family_summary(&routes);
        list.push(json!({ "uri": format!("amux://family/{fam}"), "name": fam, "description": summary, "mimeType": "application/json" }));
    }
    json!({ "resources": list })
}

/// The caller's identity, carried on the loopback hop so the call is theirs,
/// plus which MCP client made it (mcp_lineage), so it is not read as the owner.
fn identity(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut id: Vec<(String, String)> = ["authorization", "x-amux-session", "x-amux-worker", "cookie"]
        .iter()
        .filter_map(|h| headers.get(*h).and_then(|v| v.to_str().ok()).map(|v| (h.to_string(), v.to_string())))
        .collect();
    id.extend(super::mcp_lineage::hop_headers(headers));
    id
}

pub(crate) async fn local(ident: &[(String, String)], method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let client = reqwest::Client::builder().danger_accept_invalid_certs(true).timeout(std::time::Duration::from_secs(60)).build().unwrap_or_default();
    let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET);
    let url = format!("https://127.0.0.1:{}{path}", crate::legacy_port::canonical_port());
    let mut rb = client.request(m, &url);
    if !ident.iter().any(|(k, _)| k == "x-amux-client") {
        rb = rb.header("x-amux-client", "amux-mcp-server");
    }
    for (k, v) in ident {
        rb = rb.header(k.as_str(), v.as_str());
    }
    if let Some(b) = body {
        rb = rb.json(&b);
    }
    match rb.send().await {
        Ok(r) => {
            let code = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            (code, serde_json::from_str(&text).unwrap_or(json!({ "body": text.chars().take(4000).collect::<String>() })))
        }
        Err(e) => (0, json!({ "error": format!("amux API unreachable on loopback: {e}") })),
    }
}

/// Why `call` refuses a path, or None when it may go.
pub(crate) fn call_refusal(method: &str, path: &str) -> Option<&'static str> {
    if !["GET", "POST", "PATCH", "PUT", "DELETE"].contains(&method) {
        return Some("method is GET, POST, PATCH, PUT or DELETE");
    }
    // Checked on the path as it will be sent: a client normalizes `..`, `.`
    // and encoded dots after this check, so any of them could step outside
    // /api (land review F1: `/api/../oauth/token`). A plain path needs none.
    let p = path.split('?').next().unwrap_or("");
    let lower = p.to_ascii_lowercase();
    if p.split('/').any(|seg| seg == ".." || seg == ".") || p.contains("//") || p.contains('\\') || lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return Some("path is a plain path: no `.` or `..` segments, doubled slashes, backslashes or encoded dots and slashes");
    }
    if !(p.starts_with("/api/") || p == "/health") {
        return Some("path starts with /api/ or is /health");
    }
    if path.starts_with("/api/mcp-server") {
        return Some("the MCP server does not call itself");
    }
    None
}

/// The ask tool's arguments: worker, text, how long to wait and which route
/// delivers it (`send`, or `steer` to queue behind a busy worker), or why not.
pub(crate) fn ask_args(args: &Value) -> Result<(String, String, u64, &'static str), &'static str> {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let worker = s("worker");
    if worker.is_empty() {
        return Err("worker is the worker's name");
    }
    // It becomes a path segment of the send route.
    if !worker.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) || worker.starts_with('.') {
        return Err("worker is a worker name: letters, digits, '-', '_' and '.'");
    }
    let text = args.get("text").and_then(Value::as_str).unwrap_or("").to_string();
    if text.trim().is_empty() {
        return Err("text is what to ask the worker");
    }
    let wait = args.get("wait_s").and_then(Value::as_f64).filter(|w| w.is_finite()).unwrap_or(120.0).clamp(5.0, 600.0);
    let via = match s("via").as_str() {
        "" | "send" => "send",
        "steer" => "steer",
        _ => return Err("via is send (the default) or steer"),
    };
    Ok((worker, text, wait as u64, via))
}

/// Ask: the send (or steer) route, then the correlated reply route, both as the caller.
/// No new primitive: a send and a history read an agent could make with
/// `call`, joined so a question is not fire-and-forget (AF-1719).
async fn ask(id: &[(String, String)], args: &Value) -> Value {
    let (worker, text, wait_s, via) = match ask_args(args) {
        Ok(a) => a,
        Err(why) => return text_result(&json!({ "error": why, "code": "mcp_ask_refused" }), true),
    };
    let (code, sent) = local(id, "POST", &format!("/api/sessions/{worker}/{via}"), Some(json!({ "text": text }))).await;
    if !(200..300).contains(&code) || sent.get("ok").and_then(Value::as_bool) == Some(false) {
        return text_result(&json!({ "error": format!("the {via} did not go"), "status": code, "response": sent }), true);
    }
    // The Messages row; a steer's queue id also resolves at the reply route.
    let hid: Value = match (sent.get("history_id").and_then(Value::as_i64), sent.get("id").and_then(Value::as_str)) {
        (Some(h), _) => json!(h),
        (None, Some(q)) if via == "steer" && q.starts_with("steer-") => json!(q),
        _ => {
            tracing::warn!(target: "amux::discover", worker = %worker, via, measured = false, n_considered = 0, verdict = "mcp_ask_unrecorded",
                "ask: the send answered without a history_id, so no reply can be correlated");
            return text_result(&json!({ "error": format!("the {via} recorded no history row, so its reply cannot be read"), "response": sent }), true);
        }
    };
    let hid_s = hid.as_i64().map(|h| h.to_string()).unwrap_or_else(|| hid.as_str().unwrap_or("").to_string());
    let reply_path = format!("/api/history/{hid_s}/reply");
    let started = std::time::Instant::now();
    let deadline = std::time::Duration::from_secs(wait_s);
    loop {
        let (rc, r) = local(id, "GET", &reply_path, None).await;
        let waited_s = started.elapsed().as_secs();
        let measured = r.get("measured").and_then(Value::as_bool).unwrap_or(false);
        let n_considered = r.get("n_considered").and_then(Value::as_u64).unwrap_or(0);
        if rc == 200 && r.get("found").and_then(Value::as_bool) == Some(true) {
            tracing::info!(target: "amux::discover", worker = %worker, history_id = %hid_s, via, waited_s, measured, n_considered,
                verdict = "mcp_ask_answered", "ask: the worker answered");
            return text_result(&json!({ "history_id": hid.clone(), "found": true, "reply_text": r.get("text").cloned().unwrap_or(Value::Null),
                "ended": r.get("ended").cloned().unwrap_or(Value::Null), "at": r.get("at").cloned().unwrap_or(Value::Null),
                "waited_s": waited_s, "measured": measured, "n_considered": n_considered }), false);
        }
        if started.elapsed() + std::time::Duration::from_secs(3) > deadline {
            tracing::info!(target: "amux::discover", worker = %worker, history_id = %hid_s, via, waited_s, measured, n_considered,
                verdict = "mcp_ask_timed_out", "ask: no reply within the wait");
            let mut out = json!({ "history_id": hid.clone(), "found": false, "reply_text": Value::Null, "ended": Value::Null,
                "waited_s": waited_s, "measured": measured, "n_considered": n_considered,
                "next": format!("GET {reply_path} later (call), or ask again with a longer wait_s") });
            if let Some(why) = r.get("why_unmeasured").or_else(|| r.get("error")) {
                out["why_unmeasured"] = why.clone();
            }
            return text_result(&out, false);
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

async fn call_tool(headers: &HeaderMap, name: &str, args: &Value) -> Value {
    // A published app is held to its own allowlist, and its token is consumed
    // before this handler, so the loopback hop could not carry it: the call
    // would reach the API as nobody. An app calls the API directly instead.
    if matches!(name, "call" | "ask" | "troubleshoot" | "events" | "session" | "work") && headers.contains_key(super::app_identity::ACTOR_HEADER) {
        tracing::warn!(target: "amux::discover", tool = name, measured = true, n_considered = 1, verdict = "mcp_call_app_refused",
            "a published app asked the MCP server to call the API for it; refused");
        return text_result(&json!({ "error": "a published app calls the amux API directly, within its allowlist", "code": "mcp_call_app_refused" }), true);
    }
    call_tool_as(&identity(headers), name, args).await
}

/// The MCP tools, run with an explicit hop identity. The MCP route passes the
/// caller's own headers; Converse (converse.rs) passes the worker's.
pub(crate) async fn call_tool_as(ident: &[(String, String)], name: &str, args: &Value) -> Value {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match name {
        "discover" => {
            let f = s("family");
            if f.is_empty() {
                let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
                let (v, verdict) = if full { (index(), "mcp_discover_full") } else { (index_compact(), "mcp_discover_compact") };
                tracing::info!(target: "amux::discover", full, bytes = v.to_string().len(), measured = true, n_considered = v["n_considered"].as_u64().unwrap_or(0),
                    verdict, "discover with no family");
                text_result(&v, false)
            } else {
                match family(&f) {
                    Some(v) => text_result(&v, false),
                    None => text_result(&json!({ "error": format!("no family {f}"), "next": "call discover with no family for the list, or search" }), true),
                }
            }
        }
        // `q` is the schema's name; `query` is what clients guess (AF-1717).
        "search" => {
            let limit = search_limit(args.get("limit"));
            let v = search(&if s("q").is_empty() { s("query") } else { s("q") }, limit);
            tracing::info!(target: "amux::discover", limit, returned = v["results"].as_array().map(Vec::len).unwrap_or(0), matched = v["matched"].as_u64().unwrap_or(0),
                measured = v["measured"].as_bool().unwrap_or(false), n_considered = v["n_considered"].as_u64().unwrap_or(0), verdict = "mcp_search", "search");
            text_result(&v, false)
        }
        "session" => session_tool(ident, &s("worker")).await,
        "work" => match work_call(&s("action"), &s("name"), &s("text")) {
            Ok((method, path, mut body)) => {
                if let Some(b) = body.as_mut().filter(|_| s("action") == "start") {
                    b["provider"] = json!(s("provider"));
                    b["model"] = json!(s("model"));
                    b["expire_minutes"] = args["expire_minutes"].clone();
                }
                let (code, v) = local(ident, method, &path, body).await;
                tracing::info!(target: "amux::discover", action = %s("action"), status = code, measured = true, n_considered = 1, verdict = "mcp_work", "an MCP client used Work");
                text_result(&v, !(200..300).contains(&code))
            }
            Err(why) => text_result(&json!({ "error": why }), true),
        },
        "call" => {
            let (method, path) = (s("method").to_uppercase(), s("path"));
            if let Some(why) = call_refusal(&method, &path) {
                return text_result(&json!({ "error": why, "code": "mcp_call_refused" }), true);
            }
            let (code, body) = local(ident, &method, &path, args.get("body").cloned().filter(|b| !b.is_null())).await;
            tracing::info!(target: "amux::discover", method = %method, path = %path, status = code, measured = true, n_considered = 1, verdict = "mcp_call", "an MCP client called the amux API");
            text_result(&json!({ "status": code, "body": body }), !(200..300).contains(&code))
        }
        "ask" => ask(ident, args).await,
        "troubleshoot" => {
            let since = args.get("since_h").and_then(Value::as_f64).filter(|s| s.is_finite()).unwrap_or(1.0).clamp(0.1, 168.0);
            let detail = args.get("detail").and_then(Value::as_bool).unwrap_or(false);
            let id = ident;
            let logs_path = format!("/api/logs/analyze?since_h={since}");
            let (h, pull, inv, logs, res) = tokio::join!(
                local(id, "GET", "/health", None),
                local(id, "GET", "/api/pull", None),
                local(id, "GET", "/api/health/invariants", None),
                local(id, "GET", &logs_path, None),
                local(id, "GET", "/api/resources", None),
            );
            let src = Sources { health: &h, pull: &pull, invariants: &inv, logs: &logs, resources: &res };
            let mut out = troubleshoot_view(&src);
            out["since_h"] = json!(since);
            tracing::info!(target: "amux::discover", verdict = %out["verdict"].as_str().unwrap_or(""), reason = %out["reason"].as_str().unwrap_or(""),
                measured = out["measured"].as_bool().unwrap_or(false), n_considered = out["n_considered"].as_u64().unwrap_or(0), detail,
                "mcp troubleshoot verdict");
            if detail {
                out["detail"] = json!({ "health": h.1, "deploy": pull.1, "invariants": inv.1, "log_errors": logs.1, "resources": res.1 });
            }
            text_result(&out, false)
        }
        "events" => {
            // Bounded: the catalog scans a week of events, and under load that
            // outlasted the client, which saw a tool that never answered
            // (Muse, 2026-12-09). The scan finishes and is cached either way.
            let call = local(ident, "GET", "/api/subscriptions/catalog", None);
            match tokio::time::timeout(std::time::Duration::from_secs(EVENTS_WAIT_S), call).await {
                Ok((code, body)) => text_result(&events_view(&body, &s("type")), !(200..300).contains(&code)),
                Err(_) => {
                    tracing::warn!(target: "amux::discover", measured = false, n_considered = 0, verdict = "mcp_events_slow",
                        wait_s = EVENTS_WAIT_S, "the MCP events tool answered before the event catalog finished; the scan continues and is cached");
                    text_result(&json!({ "error": format!("the event catalog took longer than {EVENTS_WAIT_S}s (the server is busy); it is still being computed and cached, so call events again in about 10 seconds"),
                        "code": "mcp_events_slow", "retry_after_s": 10 }), true)
                }
            }
        }
        other => text_result(&json!({ "error": format!("no tool {other}"),
            "tools": tool_defs().as_array().map(|t| t.iter().filter_map(|d| d["name"].as_str().map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default() }), true),
    }
}

const EVENTS_WAIT_S: u64 = 5;

/// What the troubleshoot tool read: each source's HTTP status (0 when it did
/// not answer) and body.
struct Sources<'a> {
    health: &'a (u16, Value),
    pull: &'a (u16, Value),
    invariants: &'a (u16, Value),
    logs: &'a (u16, Value),
    resources: &'a (u16, Value),
}

fn answered(s: &(u16, Value)) -> bool {
    (200..300).contains(&s.0) || (s.0 == 503 && s.1.is_object() && s.1.get("status").is_some())
}

/// The troubleshoot result: one `verdict` (ok, wait or degraded) with its
/// `reason`, and the counts behind it (AF-1733). Muse read status ok beside
/// confidence unhealthy, admission strained and 23 failing invariants in a
/// 366 KB payload and had to decide for itself what it meant.
///
/// The order, worst first:
/// - degraded, hard: /health did not answer, or its status is `degraded`
///   (the store is not ok) or `degraded-board`. The server is broken.
/// - wait: host pressure `critical`, admission `deny`, kernel memory pressure
///   critical (4), the store `degraded-slow`, or a deploy in progress. Busy,
///   not broken: heavy work should wait and a retry later should succeed.
/// - degraded, soft: the invariant monitor says `unhealthy`, or any other
///   non-ok /health status. Something is wrong while the server serves.
/// - ok.
///
/// A cause that did not decide the verdict is still named under `also`.
/// Log errors are counted and never decide it: some are always present.
fn troubleshoot_view(src: &Sources) -> Value {
    let (h, pull, inv, logs, res) = (&src.health.1, &src.pull.1, &src.invariants.1, &src.logs.1, &src.resources.1);
    let n_answered = [src.health, src.pull, src.invariants, src.logs, src.resources].iter().filter(|s| answered(s)).count();
    let mut unanswered: Vec<String> = Vec::new();
    for (name, s) in [("/health", src.health), ("/api/pull", src.pull), ("/api/health/invariants", src.invariants), ("/api/logs/analyze", src.logs), ("/api/resources", src.resources)] {
        if !answered(s) {
            unanswered.push(format!("{name} ({})", if s.0 == 0 { "no answer".to_string() } else { format!("HTTP {}", s.0) }));
        }
    }

    let status = h["status"].as_str().unwrap_or("");
    let store = h["store"].as_str().unwrap_or("");
    let admission = h["admission"].as_str().unwrap_or("");
    let mem_level = h["mem"]["pressure_level"].as_u64();
    let swap_pct = match (h["mem"]["swap_used_mb"].as_f64(), h["mem"]["swap_total_mb"].as_f64()) {
        (Some(u), Some(t)) if t > 0.0 => Some(u / t * 100.0),
        _ => None,
    };
    let pressure = res["pressure"]["level"].as_str().unwrap_or("");
    let pressure_reasons: Vec<String> = res["pressure"]["reasons"].as_array().map(|a| a.iter().filter_map(|r| r.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let load_per_core = match (res["host"]["load_avg"][1].as_f64(), res["host"]["cpu_count"].as_f64()) {
        (Some(l), Some(c)) if c > 0.0 => Some((l / c * 100.0).round() / 100.0),
        _ => None,
    };
    let deploy_state = pull["state"].as_str().unwrap_or("");
    let inv_fail = inv["checks"]["fail"].as_u64().unwrap_or(0);
    let confidence = inv["confidence"].as_str().or_else(|| h["confidence"].as_str()).unwrap_or("");

    let mut hard: Vec<String> = Vec::new();
    let mut wait: Vec<String> = Vec::new();
    let mut soft: Vec<String> = Vec::new();
    if !answered(src.health) {
        hard.push(format!("/health did not answer ({})", if src.health.0 == 0 { "unreachable".to_string() } else { format!("HTTP {}", src.health.0) }));
    } else if status == "degraded" || status == "degraded-board" {
        hard.push(format!("/health status {status} (store {store})"));
    }
    let heavy_refused = pressure == "critical" || admission == "deny" || mem_level == Some(4);
    if heavy_refused {
        let mut parts: Vec<String> = pressure_reasons.clone();
        if let Some(p) = swap_pct {
            parts.push(format!("swap {p:.0}%"));
        }
        if parts.is_empty() {
            parts.push(format!("pressure {pressure}, admission {admission}"));
        }
        wait.push(format!("{}; heavy work is refused", parts.join(" and ")));
    }
    if status == "degraded-slow" {
        let w = h["store_probe"]["write_wait_max_ms"].as_f64().map(|ms| format!(", writes waited up to {:.0} s", ms / 1000.0)).unwrap_or_default();
        wait.push(format!("the store is slow{w}"));
    }
    if deploy_state == "deploying" {
        wait.push(format!("a deploy is in progress: {}", pull["summary"].as_str().unwrap_or("the server restarts soon")));
    }
    if confidence == "unhealthy" {
        soft.push(format!("{inv_fail} invariant(s) failing (confidence unhealthy)"));
    }
    if answered(src.health) && !status.is_empty() && status != "ok" && !matches!(status, "degraded" | "degraded-board" | "degraded-slow") {
        soft.push(format!("/health status {status}"));
    }
    if !heavy_refused && (pressure == "strained" || admission == "strained") {
        let why = if pressure_reasons.is_empty() { String::new() } else { format!(" ({})", pressure_reasons.join("; ")) };
        soft.push(format!("the machine is strained{why}; work is admitted"));
    }

    let (verdict, primary, rest): (&str, Vec<String>, Vec<String>) = if !hard.is_empty() {
        ("degraded", hard, [wait, soft].concat())
    } else if !wait.is_empty() {
        ("wait", wait, soft)
    } else if soft.iter().any(|s| !s.starts_with("the machine is strained")) {
        let (main, strained): (Vec<String>, Vec<String>) = soft.into_iter().partition(|s| !s.starts_with("the machine is strained"));
        ("degraded", main, strained)
    } else {
        ("ok", Vec::new(), soft)
    };
    let mut reason = if primary.is_empty() { "ok: the server answers, nothing is refused and no invariant is unhealthy".to_string() } else { format!("{verdict}: {}", primary.join("; ")) };
    if !unanswered.is_empty() {
        reason.push_str(&format!(" (not read: {})", unanswered.join(", ")));
    }

    let mut failing: BTreeMap<String, u64> = BTreeMap::new();
    for f in inv["failures"].as_array().into_iter().flatten() {
        if let Some(id) = f["invariant_id"].as_str() {
            *failing.entry(id.to_string()).or_default() += 1;
        }
    }
    let mut groups: Vec<Value> = logs["groups"].as_array().into_iter().flatten().map(|g| json!({
        "family": g["family"], "method": g["method"], "count": g["count"], "status": g["sample"]["status"], "path": g["sample"]["path"],
    })).collect();
    groups.sort_by(|a, b| b["count"].as_u64().unwrap_or(0).cmp(&a["count"].as_u64().unwrap_or(0)));
    groups.truncate(5);
    let errors_5xx: u64 = logs["groups"].as_array().into_iter().flatten().filter(|g| g["sample"]["status"].as_u64().is_some_and(|s| s >= 500)).map(|g| g["count"].as_u64().unwrap_or(0)).sum();

    json!({
        "verdict": verdict,
        "reason": reason,
        "also": rest,
        "health": { "status": status, "store": store, "confidence": h["confidence"], "admission": admission, "commit": h["commit"],
                    "mem_pressure_level": mem_level, "swap_percent": swap_pct.map(|p| (p * 10.0).round() / 10.0) },
        "pressure": { "level": pressure, "reasons": pressure_reasons, "load_per_core_5m": load_per_core },
        "deploy": { "state": deploy_state, "behind": pull["behind"], "summary": pull["summary"] },
        "invariants": { "fail": inv_fail, "pass": inv["checks"]["pass"], "unknown": inv["checks"]["unknown"], "total": inv["checks"]["total"],
                        "confidence": inv["confidence"], "failing": failing },
        "log_errors": { "total": logs["total_errors"], "groups": logs["groups_total"], "errors_5xx": errors_5xx, "top": groups },
        "measured": answered(src.health), "n_considered": n_answered,
        "why_unmeasured": if answered(src.health) { Value::Null } else { json!("/health did not answer, so the verdict is the failure itself") },
        "next": ["troubleshoot with detail=true for every source's full payload", "a refusal's `code` names its rule: search it",
                 "GET /api/health/invariants: each failing invariant's evidence", "session with worker=<name>: one worker's state",
                 "raw logs: ~/.amux/logs/server-rs.log on the host (grep -a)"],
    })
}

/// The route one `work` action is.
fn work_call(action: &str, name: &str, text: &str) -> Result<(&'static str, String, Option<Value>), &'static str> {
    let named = !name.is_empty() && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    match action {
        "start" if text.trim().is_empty() => Err("start needs text: the task"),
        "start" => Ok(("POST", "/api/work".into(), Some(json!({ "text": text, "yolo": true })))),
        "list" => Ok(("GET", "/api/work".into(), None)),
        "read" | "send" if !named => Err("name is the terminal's name, from start or list"),
        "read" => Ok(("GET", format!("/api/work/{name}"), None)),
        "send" if text.trim().is_empty() => Err("send needs text"),
        "send" => Ok(("POST", format!("/api/work/{name}/send"), Some(json!({ "text": text })))),
        _ => Err("action is start, list, read or send"),
    }
}

/// The `session` tool: one worker, composed from the routes that already know
/// it (AF-1731), so "is this worker blocked on the owner or making progress"
/// is one call rather than board, goal, history and transcript reads.
async fn session_tool(id: &[(String, String)], worker: &str) -> Value {
    if worker.is_empty() || !worker.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) || worker.starts_with('.') {
        return text_result(&json!({ "error": "worker is a worker name: letters, digits, '-', '_' and '.'", "code": "mcp_session_refused" }), true);
    }
    let (sess_path, cards_path, hist_path) = (
        format!("/api/sessions/{worker}"),
        format!("/api/board?session={worker}&status=needsyou"),
        format!("/api/history?session={worker}&limit=1"),
    );
    let (sess, cards, hist) = tokio::join!(
        local(id, "GET", &sess_path, None),
        local(id, "GET", &cards_path, None),
        local(id, "GET", &hist_path, None),
    );
    if !(200..300).contains(&sess.0) {
        tracing::info!(target: "amux::discover", worker, status = sess.0, measured = false, n_considered = 0, verdict = "mcp_session_unknown", "session: the worker could not be read");
        return text_result(&json!({ "error": format!("worker {worker} could not be read"), "status": sess.0, "response": sess.1 }), true);
    }
    let out = session_summary(worker, &sess.1, &cards, &hist);
    tracing::info!(target: "amux::discover", worker, state = %out["state"].as_str().unwrap_or(""), measured = out["measured"].as_bool().unwrap_or(false),
        n_considered = out["n_considered"].as_u64().unwrap_or(0), verdict = "mcp_session", "session summary");
    text_result(&out, false)
}

/// One worker's state from its session row, its needsyou cards and its newest
/// Messages row. Pure, so its shape is testable without a server.
fn session_summary(worker: &str, s: &Value, cards: &(u16, Value), hist: &(u16, Value)) -> Value {
    let cards_ok = (200..300).contains(&cards.0) && cards.1.is_array();
    let hist_ok = (200..300).contains(&hist.0) && hist.1.is_array();
    let needsyou: Vec<Value> = cards.1.as_array().into_iter().flatten().filter(|c| c["archived"].as_bool() != Some(true))
        .map(|c| json!({ "id": c["id"], "title": c["title"] })).collect();
    // The menu waiting at its terminal, whole: its question, options and how to answer.
    let question = s.get("pending_question").filter(|q| !q.is_null()).cloned();
    let status = s["status"].as_str().unwrap_or("");
    let waiting_since = s["waiting_since"].as_f64().unwrap_or(0.0);
    let needs_owner = !needsyou.is_empty() || question.is_some() || s["credit_limited"].as_bool() == Some(true);
    let state = if needs_owner {
        "needs_owner"
    } else if status == "active" {
        "working"
    } else if status == "idle" {
        "idle"
    } else if status.is_empty() {
        "unknown"
    } else {
        status
    };
    // Newest Messages row to this worker; `ts` is in milliseconds.
    let last_message_at = hist.1.as_array().and_then(|a| a.first()).and_then(|r| r["ts"].as_f64()).map(|ms| (ms / 1000.0).round());
    let reported = s["last_progress_at"].as_f64().filter(|t| *t > 0.0);
    let last_progress_at = match (reported, last_message_at) {
        (Some(r), Some(m)) => Some(r.max(m)),
        (r, m) => r.or(m),
    };
    let goal = &s["goal"];
    let mut why_unmeasured: Vec<&str> = Vec::new();
    if !cards_ok { why_unmeasured.push("the board's needsyou cards could not be read"); }
    if !hist_ok { why_unmeasured.push("the worker's Messages could not be read"); }
    json!({
        "worker": worker,
        "state": state,
        "status": status,
        "status_authority": s["status_authority"],
        "status_reported_by": s["self_report"]["source"],
        "idle_reason": s["idle_reason"],
        "waiting_since": if waiting_since > 0.0 { json!(waiting_since) } else { Value::Null },
        "task": { "card": s["task_board_id"].as_str().filter(|c| !c.is_empty()).map(Value::from).unwrap_or_else(|| s["runtime_board"]["card_id"].clone()),
                  "title": s["task_name"] },
        "goal": if goal.is_object() && goal["condition"].is_string() {
            json!({ "text": goal["condition"], "active": goal["active"], "met": goal["met"], "state": goal["state"] })
        } else { Value::Null },
        "needs_owner": needs_owner,
        "blocked_on": { "needsyou_cards": needsyou, "pending_question": question, "credit_limited": s["credit_limited"] },
        "last_progress_at": last_progress_at,
        "last_report_at": reported,
        "last_message_at": last_message_at,
        "queue_depth": s["steering_queue"].as_array().map(Vec::len).unwrap_or(0),
        "background_jobs_total": s["background_jobs_total"],
        "background_jobs_running": s["background_jobs_running"],
        "measured": true,
        "n_considered": 1 + usize::from(cards_ok) + usize::from(hist_ok),
        "why_unmeasured": if why_unmeasured.is_empty() { Value::Null } else { json!(why_unmeasured.join("; ")) },
        "next": format!("GET /api/sessions/{worker} (call) for every field; ask with worker={worker} to message it"),
    })
}

/// What the `events` tool returns: one type in full when `type` names it,
/// otherwise every type without its example (the full catalog was 168 KB).
fn events_view(body: &Value, only: &str) -> Value {
    // A catalog that failed says why (measured: false, why_unmeasured); an
    // empty list in its place would read as a quiet week.
    let Some(types) = body["types"].as_array().cloned() else {
        return body.clone();
    };
    if !only.is_empty() {
        return match types.iter().find(|t| t["type"] == only) {
            Some(t) => t.clone(),
            None => json!({ "error": format!("no event type {only}"), "types": types.iter().filter_map(|t| t["type"].as_str()).collect::<Vec<_>>() }),
        };
    }
    let slim: Vec<Value> = types.iter().map(|t| json!({ "type": t["type"], "count": t["count"], "meaning": t["meaning"], "fields": t["fields"] })).collect();
    json!({ "measured": body["measured"], "n_considered": body["n_considered"], "days": body["days"], "count": slim.len(), "types": slim,
            "next": "events with type=<name> for its example; POST /api/subscriptions to subscribe" })
}

async fn mcp_route(State(_state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return Json(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))).into_response(),
    };
    if req.is_array() {
        return Json(rpc_error(Value::Null, -32600, "batches are not supported")).into_response();
    }
    let method = req.get("method").and_then(Value::as_str).unwrap_or("").to_string();
    let Some(id) = req.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    let mut minted: Option<String> = None;
    let out = match method.as_str() {
        "initialize" => {
            // Name the client for every later call (mcp_lineage): attribution only.
            minted = Some(super::mcp_lineage::register(&params, &headers));
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let v = if PROTOCOL_VERSIONS.contains(&asked) { asked } else { PROTOCOL_VERSIONS[0] };
            rpc_ok(id, json!({
                "protocolVersion": v,
                "capabilities": { "tools": { "listChanged": false }, "resources": { "listChanged": false } },
                "serverInfo": { "name": "amux", "title": "amux", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "amux runs a fleet of coding-agent workers and an API over everything they share (workers, board, schedules, files, groups, memories, settings, messages, and the integrations on top). Start with the discover tool, or read the amux://guide resource: it says how auth, refusals and diagnostics work. Use search to find where something is, discover with a family for its routes and docs, call to use any route as yourself, and troubleshoot when something does not work.",
            }))
        }
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": tool_defs() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            rpc_ok(id, call_tool(&headers, &name, &args).await)
        }
        "resources/list" => rpc_ok(id, resources()),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            if uri == "amux://guide" {
                rpc_ok(id, json!({ "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": GUIDE }] }))
            } else if let Some(f) = uri.strip_prefix("amux://family/").and_then(family) {
                rpc_ok(id, json!({ "contents": [{ "uri": uri, "mimeType": "application/json", "text": serde_json::to_string_pretty(&f).unwrap_or_default() }] }))
            } else {
                rpc_error(id, -32002, &format!("no resource {uri}"))
            }
        }
        other => rpc_error(id, -32601, &format!("method not found: {other}")),
    };
    let mut res = Json(out).into_response();
    if let Some(sid) = minted.and_then(|s| axum::http::HeaderValue::from_str(&s).ok()) {
        res.headers_mut().insert(super::mcp_lineage::SESSION_HEADER, sid);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The OpenAPI document is the route table in standard form: every mounted
    /// path is in it with its methods, and a path parameter is declared.
    #[test]
    fn the_openapi_document_covers_every_mounted_route() {
        let doc = openapi();
        assert_eq!(doc["openapi"], "3.1.0");
        let paths = doc["paths"].as_object().expect("paths");
        for r in super::super::request_log::ROUTE_TABLE {
            let item = paths.get(&openapi_path(r.path)).unwrap_or_else(|| panic!("{} is mounted but not in the document", r.path));
            for m in r.methods.iter().filter(|m| **m != "*") {
                assert!(item.get(m.to_ascii_lowercase()).is_some(), "{m} {} is missing", r.path);
            }
        }
        let op = &paths["/api/discover/{family}"]["get"];
        assert_eq!(op["parameters"][0]["name"], "family");
        assert_eq!(op["parameters"][0]["in"], "path");
        let rest = paths.iter().find(|(p, _)| p.contains("{rest}")).map(|(p, _)| p.clone());
        if let Some(p) = rest {
            assert!(!p.contains("{*"), "a wildcard is written the OpenAPI way: {p}");
        }
        assert_eq!(doc["x-amux-mcp"]["endpoint"], "/api/mcp-server");
        assert!(doc["x-amux-operations"].as_u64().unwrap() >= super::super::request_log::ROUTE_TABLE.len() as u64);
    }

    #[test]
    fn the_events_tool_lists_types_without_examples_and_shows_one_in_full() {
        let body = json!({"measured": true, "n_considered": 9, "days": 7, "types": [
            {"type": "a.b", "count": 5, "meaning": "m", "fields": ["x"], "example": {"big": "x".repeat(5000)}},
            {"type": "c.d", "count": 4, "meaning": null, "fields": [], "example": null}]});
        let all = events_view(&body, "");
        assert_eq!(all["count"], 2);
        assert!(all["types"][0].get("example").is_none(), "no examples in the list");
        assert!(all.to_string().len() < 600, "{}", all.to_string().len());
        assert_eq!(events_view(&body, "a.b")["example"]["big"].as_str().map(str::len), Some(5000));
        assert_eq!(events_view(&body, "zz")["types"], json!(["a.b", "c.d"]));
        let failed = json!({"measured": false, "why_unmeasured": "disk I/O error"});
        assert_eq!(events_view(&failed, ""), failed, "a failed catalog keeps its reason");
    }

    #[test]
    fn every_route_maps_to_documented_code_and_the_rest_is_named() {
        let v = index();
        let c = &v["coverage"];
        let (total, documented) = (c["routes"].as_u64().unwrap(), c["documented"].as_u64().unwrap());
        assert_eq!(total as usize, super::super::request_log::ROUTE_TABLE.len(), "the index covers the whole route table");
        assert!(c["modules_with_docs"].as_u64().unwrap() > 200, "build.rs read the module docs: {c}");
        // A route nobody can explain is a route no agent can use (owner,
        // 2026-11-27: "all amux capabilities/apis/featuers are discoverable").
        // Every route maps to a module with a `//!` doc. A new one that does not:
        // give the module that serves it a `//!` doc naming the route, or, for a
        // route declared in api/mod.rs, call a handler from that module.
        assert_eq!(documented, total, "{documented} of {total} routes map to documented code; undocumented: {}", c["undocumented"]);
    }

    #[test]
    fn a_family_carries_its_routes_and_the_docs_that_explain_them() {
        let f = family("crm").expect("crm is a family");
        let paths: Vec<&str> = f["routes"].as_array().unwrap().iter().filter_map(|r| r["path"].as_str()).collect();
        assert!(paths.contains(&"/api/crm/touches/{id}/approve"), "{paths:?}");
        let docs = f["modules"].as_array().unwrap();
        assert!(docs.iter().any(|d| d["doc"].as_str().unwrap_or("").contains("touches")), "the agent side's own doc is there");
        assert!(family("no-such-family").is_none());
    }

    #[test]
    fn search_finds_a_task_and_a_refusal_code() {
        let r = search("schedule shell command", 8);
        let fams: Vec<&str> = r["results"].as_array().unwrap().iter().filter_map(|x| x["family"].as_str()).collect();
        assert!(fams.contains(&"schedules"), "{fams:?}");
        let r = search("crm_touch_suppressed", 8);
        assert_eq!(r["results"][0]["family"], "crm", "{r}");
        assert_eq!(search("", 8)["measured"], false);
    }

    /// AF-1717: a family named by any word of the query ranks, not only by the
    /// first. "worker message history" ranked a route-aliasing module first and
    /// the history family third.
    #[test]
    fn search_ranks_the_family_any_query_word_names() {
        let r = search("worker message history", 8);
        let order: Vec<&str> = r["results"].as_array().unwrap().iter().filter_map(|x| x["family"].as_str()).collect();
        let holder = families().into_iter().find(|(_, routes)| routes.iter().any(|x| x.path == "/api/history/{id}")).map(|(f, _)| f).expect("a family holds /api/history/{id}");
        let scored: Vec<String> = r["results"].as_array().unwrap().iter().map(|x| format!("{}={}", x["family"], x["score"])).collect();
        assert_eq!(order.first().copied(), Some(holder.as_str()), "the family holding /api/history ranks first: {scored:?}, reach {}", r["word_reach"]);
    }

    #[test]
    fn the_guide_and_index_read_as_markdown_and_the_mcp_tools_are_listed() {
        let t = llms_txt();
        assert!(t.starts_with("# amux for agents"));
        assert!(t.contains("- `crm` ("), "the family index follows the guide");
        let names: Vec<String> = tool_defs().as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, vec!["discover", "search", "call", "troubleshoot", "session", "ask", "work", "events"]);
        assert_eq!(work_call("start", "", "fix it").unwrap().1, "/api/work");
        assert_eq!(work_call("read", "a-1", "").unwrap().1, "/api/work/a-1");
        assert!(work_call("read", "../x", "").is_err() && work_call("start", "", " ").is_err() && work_call("nope", "a", "b").is_err());
        let ask = &tool_defs()[5];
        assert_eq!(ask["inputSchema"]["required"], json!(["worker", "text"]));
        assert_eq!(ask["annotations"]["readOnlyHint"], false, "ask sends a message");
    }

    #[test]
    fn ask_takes_a_worker_and_text_and_a_bounded_wait() {
        assert_eq!(ask_args(&json!({"worker": "amux", "text": "hi"})), Ok(("amux".into(), "hi".into(), 120, "send")));
        assert_eq!(ask_args(&json!({"worker": "amux", "text": "hi", "via": "steer"})).unwrap().3, "steer");
        assert!(ask_args(&json!({"worker": "amux", "text": "hi", "via": "board"})).is_err(), "via names a route ask knows");
        assert_eq!(ask_args(&json!({"worker": "amux", "text": "hi", "wait_s": 1})).unwrap().2, 5);
        assert_eq!(ask_args(&json!({"worker": "amux", "text": "hi", "wait_s": 9000})).unwrap().2, 600);
        assert_eq!(ask_args(&json!({"worker": "amux", "text": "hi", "wait_s": 30})).unwrap().2, 30);
        assert!(ask_args(&json!({"text": "hi"})).is_err());
        assert!(ask_args(&json!({"worker": "amux", "text": "  "})).is_err());
        for bad in ["../oauth", "a/b", "a?x=1", ".hidden", "a b"] {
            assert!(ask_args(&json!({"worker": bad, "text": "hi"})).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn call_goes_only_to_the_api_and_never_to_itself() {
        assert!(call_refusal("GET", "/api/board").is_none());
        assert!(call_refusal("GET", "/health").is_none());
        assert!(call_refusal("GET", "https://example.com/x").is_some());
        assert!(call_refusal("GET", "/oauth/token").is_some());
        assert!(call_refusal("POST", "/api/mcp-server").is_some());
        assert!(call_refusal("TRACE", "/api/board").is_some());
        // Traversal that a URL parser would normalize past the check (land review F1).
        for p in ["/api/../oauth/token", "/api/../api/mcp-server", "/api/./x", "/api//x", "/api/%2e%2e/oauth/token", "/api/%2E%2E/x", "/api/..%2foauth", "/api\\..\\oauth"] {
            assert!(call_refusal("GET", p).is_some(), "{p} must be refused");
        }
        assert!(call_refusal("GET", "/api/board?q=a..b").is_none(), "dots in a query are not a path");
    }

    #[tokio::test]
    async fn the_mcp_server_initializes_lists_and_reads_its_resources() {
        let state = crate::api::standing_approvals::tests::test_state();
        let app = routes().with_state(state);
        let rpc = |body: Value| { let app = app.clone(); async move {
            let req = axum::http::Request::post("/api/mcp-server").header("content-type", "application/json").body(axum::body::Body::from(body.to_string())).unwrap();
            let res = tower::ServiceExt::oneshot(app, req).await.unwrap();
            let status = res.status();
            let b = axum::body::to_bytes(res.into_body(), 4 << 20).await.unwrap();
            (status, serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null))
        } };
        let (_, init) = rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}})).await;
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert!(init["result"]["instructions"].as_str().unwrap().contains("discover"));
        let (st, _) = rpc(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
        assert_eq!(st, StatusCode::ACCEPTED);
        let (_, tools) = rpc(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
        assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 8);
        assert!(tools["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "ask"), "tools/list carries ask");
        let (_, a) = rpc(json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"ask","arguments":{"text":"hi"}}})).await;
        assert_eq!((a["result"]["isError"].as_bool(), a["result"]["structuredContent"]["code"].as_str()), (Some(true), Some("mcp_ask_refused")));
        let (_, d) = rpc(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"discover","arguments":{"family":"schedules"}}})).await;
        assert_eq!(d["result"]["structuredContent"]["family"], "schedules");
        // AF-1730: limit is honoured, and the text item does not repeat the value.
        let (_, sr) = rpc(json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"search","arguments":{"q":"send email","limit":2}}})).await;
        assert_eq!(sr["result"]["structuredContent"]["results"].as_array().unwrap().len(), 2, "{}", sr["result"]["structuredContent"]);
        assert_eq!(sr["result"]["content"].as_array().unwrap().len(), 1, "one text item");
        let (_, dc) = rpc(json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"discover","arguments":{}}})).await;
        assert!(dc["result"]["structuredContent"].get("guide").is_none(), "compact by default");
        let (_, df) = rpc(json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"discover","arguments":{"full":true}}})).await;
        assert!(df["result"]["structuredContent"]["guide"].as_str().unwrap().starts_with("# amux for agents"), "full=true is the whole index");
        assert!(df["result"]["content"][0]["text"].as_str().unwrap().len() < 300, "the full index is not repeated as text");
        let (_, c) = rpc(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"call","arguments":{"method":"GET","path":"/oauth/token"}}})).await;
        assert_eq!((c["result"]["isError"].as_bool(), c["result"]["structuredContent"]["code"].as_str()), (Some(true), Some("mcp_call_refused")));
        for tool in ["call", "ask", "troubleshoot", "events", "session"] {
            let req = axum::http::Request::post("/api/mcp-server").header("content-type", "application/json")
                .header(super::super::app_identity::ACTOR_HEADER, "app:x")
                .body(axum::body::Body::from(json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":tool,"arguments":{"method":"GET","path":"/api/board","worker":"amux","text":"hi"}}}).to_string())).unwrap();
            let res = tower::ServiceExt::oneshot(app.clone(), req).await.unwrap();
            let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 4 << 20).await.unwrap()).unwrap();
            assert_eq!(v["result"]["structuredContent"]["code"], "mcp_call_app_refused", "{tool}: an app's call never takes the loopback hop");
        }
        let (_, res) = rpc(json!({"jsonrpc":"2.0","id":5,"method":"resources/list"})).await;
        assert!(res["result"]["resources"].as_array().unwrap().iter().any(|r| r["uri"] == "amux://family/crm"));
        let (_, g) = rpc(json!({"jsonrpc":"2.0","id":6,"method":"resources/read","params":{"uri":"amux://guide"}})).await;
        assert!(g["result"]["contents"][0]["text"].as_str().unwrap().contains("## Troubleshoot"));
        let (_, e) = rpc(json!({"jsonrpc":"2.0","id":7,"method":"nope"})).await;
        assert_eq!(e["error"]["code"], -32601);
    }

    #[test]
    fn the_index_lists_every_mcp_tool_the_server_serves() {
        let listed: Vec<String> = index()["mcp"]["tools"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().to_string()).collect();
        let served: Vec<String> = tool_defs().as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(listed, served);
        assert!(listed.iter().any(|t| t == "ask"), "{listed:?}");
    }

    /// AF-1730: `limit` is read (number or string), defaults to 8 and is held
    /// to 1..=30.
    #[test]
    fn search_limit_defaults_to_8_and_is_clamped_to_1_through_30() {
        assert_eq!(search_limit(None), 8);
        assert_eq!(search_limit(Some(&json!(2))), 2);
        assert_eq!(search_limit(Some(&json!("5"))), 5);
        assert_eq!(search_limit(Some(&json!(0))), 1);
        assert_eq!(search_limit(Some(&json!(-4))), 1);
        assert_eq!(search_limit(Some(&json!(31))), 30);
        assert_eq!(search_limit(Some(&json!(9999))), 30);
        assert_eq!(search_limit(Some(&json!("lots"))), 8);
        assert_eq!(search_limit(Some(&json!(null))), 8);
    }

    #[test]
    fn search_returns_at_most_limit_compact_results() {
        let r = search("send email", 2);
        let rs = r["results"].as_array().unwrap();
        assert_eq!(rs.len(), 2, "{r}");
        assert!(r["matched"].as_u64().unwrap() >= 2);
        for x in rs {
            assert!(x["matching_routes"].as_array().unwrap().len() <= 3, "{x}");
            assert!(x["matching_lines"].as_array().unwrap().len() <= 2, "{x}");
            assert!(x["detail"].as_str().unwrap().starts_with("/api/discover/"));
        }
        let wide = search("send email", search_limit(None));
        assert!(wide["results"].as_array().unwrap().len() <= 8);
        assert!(wide.to_string().len() < 9000, "default search is compact: {} bytes", wide.to_string().len());
    }

    #[test]
    fn discover_with_no_family_is_compact_and_says_how_to_read_more() {
        let c = index_compact();
        let full = index();
        assert!(c.get("guide").is_none(), "no guide text");
        assert_eq!(c["families"].as_array().unwrap().len(), full["families"].as_array().unwrap().len(), "every family is still listed");
        let crm = c["families"].as_array().unwrap().iter().filter_map(Value::as_str).find(|f| f.starts_with("crm (")).expect("crm is listed");
        let n = full["families"].as_array().unwrap().iter().find(|f| f["family"] == "crm").unwrap()["routes"].as_u64().unwrap();
        assert!(crm.starts_with(&format!("crm ({n}): ")), "name, route count, summary: {crm}");
        for f in c["families"].as_array().unwrap() {
            let f = f.as_str().expect("one line per family");
            assert!(f.chars().count() <= 72 + 48, "{f}");
        }
        assert!(c["guide_headings"].as_array().unwrap().iter().any(|h| h == "Troubleshoot"), "{}", c["guide_headings"]);
        assert!(c["more"]["guide"].as_str().unwrap().contains("full=true"));
        let (cb, fb) = (c.to_string().len(), full.to_string().len());
        assert!(cb * 3 < fb, "compact {cb} bytes vs full {fb}");
    }

    #[test]
    fn a_tool_result_carries_its_value_once() {
        let big = json!({ "results": (0..50).map(|i| json!({"family": format!("f{i}"), "summary": "x".repeat(100)})).collect::<Vec<_>>() });
        let r = text_result(&big, false);
        let text = r["content"][0]["text"].as_str().unwrap();
        assert_eq!(r["content"].as_array().unwrap().len(), 1);
        assert_eq!(r["content"][0]["type"], "text");
        assert!(text.len() < 600, "{text}");
        assert!(text.contains("structuredContent") && text.starts_with("50 result(s)"), "{text}");
        assert_eq!(r["structuredContent"], big, "the full value is in structuredContent");
        let small = json!({"error": "nope", "code": "x"});
        let r = text_result(&small, true);
        let text = r["content"][0]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), small, "a small value is its minified JSON");
        assert!(!text.contains('\n'));
        let v = json!({"verdict": "wait", "reason": "wait: busy", "pad": "y".repeat(3000)});
        assert!(result_text(&v).starts_with("wait: busy ("), "{}", result_text(&v));
    }

    fn ok_sources() -> [(u16, Value); 5] {
        [
            (200, json!({"status": "ok", "store": "ok", "admission": "allow", "confidence": "healthy", "commit": "abc", "mem": {"pressure_level": 1, "swap_used_mb": 100.0, "swap_total_mb": 1000.0}})),
            (200, json!({"state": "current", "behind": 0, "summary": "Up to date"})),
            (200, json!({"confidence": "healthy", "checks": {"fail": 0, "pass": 10, "unknown": 0, "total": 10}, "failures": []})),
            (200, json!({"total_errors": 3, "groups_total": 1, "groups": [{"family": "/api/x", "method": "GET", "count": 3, "sample": {"status": 503, "path": "/api/x/1"}}]})),
            (200, json!({"pressure": {"level": "ok", "reasons": []}, "host": {"load_avg": [1.0, 2.0, 3.0], "cpu_count": 4}})),
        ]
    }

    fn verdict_of(s: &[(u16, Value); 5]) -> Value {
        troubleshoot_view(&Sources { health: &s[0], pull: &s[1], invariants: &s[2], logs: &s[3], resources: &s[4] })
    }

    /// AF-1733: one verdict from fixed inputs, worst first.
    #[test]
    fn troubleshoot_maps_its_sources_to_ok_wait_or_degraded() {
        let base = ok_sources();
        let v = verdict_of(&base);
        assert_eq!(v["verdict"], "ok", "{v}");
        assert_eq!((v["measured"].as_bool(), v["n_considered"].as_u64()), (Some(true), Some(5)));
        assert_eq!(v["log_errors"]["errors_5xx"], 3, "log errors are counted and do not decide the verdict");
        assert_eq!(v["pressure"]["load_per_core_5m"], 0.5);

        let mut s = ok_sources();
        s[4].1["pressure"] = json!({"level": "critical", "reasons": ["load 3.4/core over 5 min"]});
        s[0].1["mem"]["swap_used_mb"] = json!(960.0);
        let v = verdict_of(&s);
        assert_eq!(v["verdict"], "wait", "{v}");
        let reason = v["reason"].as_str().unwrap();
        assert!(reason.starts_with("wait: load 3.4/core over 5 min and swap 96%; heavy work is refused"), "{reason}");

        let mut s = ok_sources();
        s[0].1["admission"] = json!("deny");
        assert_eq!(verdict_of(&s)["verdict"], "wait", "admission deny refuses heavy work");

        let mut s = ok_sources();
        s[0].1["status"] = json!("degraded-slow");
        assert_eq!(verdict_of(&s)["verdict"], "wait", "a slow store is busy, not broken");

        let mut s = ok_sources();
        s[1].1["state"] = json!("deploying");
        assert_eq!(verdict_of(&s)["verdict"], "wait", "a deploy in progress");

        let mut s = ok_sources();
        s[2].1 = json!({"confidence": "unhealthy", "checks": {"fail": 23, "pass": 1, "unknown": 0, "total": 24}, "failures": [{"invariant_id": "a.b"}, {"invariant_id": "a.b"}]});
        let v = verdict_of(&s);
        assert_eq!(v["verdict"], "degraded", "{v}");
        assert!(v["reason"].as_str().unwrap().contains("23 invariant(s) failing"), "{v}");
        assert_eq!(v["invariants"]["failing"]["a.b"], 2);

        // Busy beats a soft fault, which is still named.
        s[4].1["pressure"] = json!({"level": "critical", "reasons": ["swap growing"]});
        let v = verdict_of(&s);
        assert_eq!(v["verdict"], "wait", "{v}");
        assert!(v["also"].as_array().unwrap().iter().any(|a| a.as_str().unwrap().contains("invariant")), "{v}");

        // A broken server beats busy.
        s[0].1["status"] = json!("degraded");
        assert_eq!(verdict_of(&s)["verdict"], "degraded");

        let mut s = ok_sources();
        s[0] = (0, json!({"error": "unreachable"}));
        let v = verdict_of(&s);
        assert_eq!((v["verdict"].as_str(), v["measured"].as_bool(), v["n_considered"].as_u64()), (Some("degraded"), Some(false), Some(4)), "{v}");
        assert!(v["reason"].as_str().unwrap().contains("not read: /health"), "{v}");

        // Strained is admitted: named, not a wait.
        let mut s = ok_sources();
        s[4].1["pressure"] = json!({"level": "strained", "reasons": ["load 2.2/core"]});
        let v = verdict_of(&s);
        assert_eq!(v["verdict"], "ok", "{v}");
        assert!(v["also"][0].as_str().unwrap().contains("strained"), "{v}");
    }

    /// AF-1731: one worker's state from its session row, needsyou cards and Messages.
    #[test]
    fn the_session_summary_says_working_or_needs_owner() {
        let sess = json!({"name": "w", "status": "active", "status_authority": "reported", "self_report": {"source": "claude-hook"},
            "task_board_id": "AF-1", "task_name": "do x", "goal": {"condition": "ship x", "active": true, "met": false, "state": "pursuing"},
            "last_progress_at": 1000.0, "steering_queue": [{"id": "steer-1"}, {"id": "steer-2"}], "background_jobs_total": 4, "background_jobs_running": 1,
            "waiting_since": 0});
        let hist = (200, json!([{"ts": 2_000_000.0}]));
        let v = session_summary("w", &sess, &(200, json!([])), &hist);
        assert_eq!(v["state"], "working", "{v}");
        assert_eq!(v["needs_owner"], false);
        assert_eq!(v["status_authority"], "reported");
        assert_eq!(v["status_reported_by"], "claude-hook");
        assert_eq!(v["task"], json!({"card": "AF-1", "title": "do x"}));
        assert_eq!(v["goal"], json!({"text": "ship x", "active": true, "met": false, "state": "pursuing"}));
        assert_eq!(v["last_progress_at"], 2000.0, "the newer of the report and the newest Messages row");
        assert_eq!(v["queue_depth"], 2);
        assert_eq!(v["background_jobs_total"], 4);
        assert_eq!((v["measured"].as_bool(), v["n_considered"].as_u64()), (Some(true), Some(3)));

        let cards = (200, json!([{"id": "AF-9", "title": "approve the send", "status": "needsyou"}, {"id": "AF-8", "title": "old", "archived": true}]));
        let v = session_summary("w", &sess, &cards, &(500, json!({"error": "x"})));
        assert_eq!(v["state"], "needs_owner");
        assert_eq!(v["blocked_on"]["needsyou_cards"], json!([{"id": "AF-9", "title": "approve the send"}]), "archived cards are not live asks");
        assert_eq!(v["last_progress_at"], 1000.0);
        assert_eq!(v["n_considered"], 2);
        assert!(v["why_unmeasured"].as_str().unwrap().contains("Messages"));

        let mut idle = sess.clone();
        idle["status"] = json!("idle");
        idle["pending_question"] = json!({"question": "Push?", "options": [{"index": 1, "label": "Yes"}]});
        let v = session_summary("w", &idle, &(200, json!([])), &hist);
        assert_eq!(v["state"], "needs_owner", "a menu at the terminal waits on the owner");
        assert_eq!(v["blocked_on"]["pending_question"]["question"], "Push?");
        idle.as_object_mut().unwrap().remove("pending_question");
        assert_eq!(session_summary("w", &idle, &(200, json!([])), &hist)["state"], "idle");
    }

    /// AF-1730: what an MCP client pays per call. The wire size is the whole
    /// tool result (text item plus structuredContent).
    #[test]
    fn mcp_results_stay_small_on_the_wire() {
        let wire = |v: &Value| text_result(v, false).to_string().len();
        let search_b = wire(&search("send email", search_limit(None)));
        let search2_b = wire(&search("send email", search_limit(Some(&json!(2)))));
        let discover_b = wire(&index_compact());
        let full_b = wire(&index());
        // A busy day's sources: 500 failing invariants, 300 error groups.
        let mut s = ok_sources();
        s[2].1 = json!({"confidence": "unhealthy", "checks": {"fail": 500, "pass": 1, "unknown": 0, "total": 501},
            "failures": (0..500).map(|i| json!({"invariant_id": format!("inv.{}", i % 25), "evidence": {"rows": "x".repeat(400)}})).collect::<Vec<_>>()});
        s[3].1 = json!({"total_errors": 9000, "groups_total": 300, "groups": (0..300).map(|i| json!({"family": format!("/api/f{i}"), "method": "GET", "count": i,
            "sample": {"status": 503, "path": format!("/api/f{i}/x"), "error_body": "y".repeat(2000)}})).collect::<Vec<_>>()});
        let trouble_b = wire(&verdict_of(&s));
        eprintln!("wire bytes: search(default)={search_b} search(limit 2)={search2_b} discover(compact)={discover_b} discover(full)={full_b} troubleshoot(busy)={trouble_b}");
        assert!(search_b < 10_000, "{search_b}");
        assert!(search2_b < 3_500, "{search2_b}");
        assert!(discover_b < 20_000, "{discover_b}");
        assert!(trouble_b < 6_000, "{trouble_b}");
    }
}
