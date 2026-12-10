//! Which MCP client drove a request (owner, 2026-12-09: "make sure these
//! services have lineage so that they appear correctly in messages and we can
//! attribute it correctly, rather than assuming they're all human").
//!
//! A remote MCP client such as Muse calls `POST /api/mcp-server` with the
//! owner's bearer and no worker header. The `call` tool replays that identity
//! on a loopback hop, so before this module every send it made was recorded as
//! the owner typing: type `user`, origin blank, kind Human.
//!
//! Three pieces, all attribution and none of them authority:
//!
//! 1. `initialize` reads `params.clientInfo` and mints an `Mcp-Session-Id`
//!    (MCP Streamable HTTP), remembered in memory for [`TTL`]. A later call
//!    resolves its client by that id, else by its User-Agent, else
//!    [`UNKNOWN`] (`mcp_client_unnamed` says which fallback ran).
//! 2. The loopback hop carries `x-amux-client: amux-mcp-server; client=<name>`
//!    and `x-amux-via: mcp:<name>`, plus [`PROOF_HEADER`], a per-process random
//!    value only this server knows. [`layer`] accepts the via only with that
//!    proof and strips both headers from every authenticated request, so an
//!    outside caller cannot forge one. It runs inside `auth::require_bearer`
//!    (mod.rs) rather than in auth.rs, which is owner-tier.
//! 3. The via rides the request's `instruction_provenance::Source`, which the
//!    send path already carries into its detached task, and every recorder that
//!    reads it ([`history_stamp`]) writes type `mcp`, origin `mcp:<name>`.
//!
//! A client-supplied name never grants anything: the request still runs as
//! the proven caller, with every gate that applies to them.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use serde_json::Value;

pub const VIA_HEADER: &str = "x-amux-via";
pub const PROOF_HEADER: &str = "x-amux-via-proof";
pub const SESSION_HEADER: &str = "mcp-session-id";
/// The client name when neither `clientInfo` nor a User-Agent named one.
pub const UNKNOWN: &str = "unknown-mcp-client";
/// The stored message type of a send an MCP client made (history.rs kind `mcp`).
pub const MSG_TYPE: &str = "mcp";
const TTL: Duration = Duration::from_secs(24 * 3600);
const CAP: usize = 4096;
const NAME_CHARS: usize = 40;

struct Client {
    name: String,
    seen: Instant,
}

fn sessions() -> &'static Mutex<HashMap<String, Client>> {
    static S: OnceLock<Mutex<HashMap<String, Client>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    if getrandom::fill(&mut b).is_err() {
        // No OS randomness: still unique per call, never a shared constant.
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        return format!("{t:x}{:x}", std::process::id());
    }
    hex::encode(b)
}

/// This process's proof that a via header came from its own MCP hop.
fn proof() -> &'static str {
    static P: OnceLock<String> = OnceLock::new();
    P.get_or_init(|| random_hex(24))
}

/// A client name as it can travel in a header and read in a list: printable
/// ASCII, no separators the `x-amux-client` value uses, at most 40 chars.
pub fn clean(raw: &str) -> String {
    let s: String = raw
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .filter(|c| !matches!(c, ';' | ',' | '"' | '\\'))
        .collect::<String>()
        .trim()
        .chars()
        .take(NAME_CHARS)
        .collect();
    s.trim().to_string()
}

fn hdr<'a>(headers: &'a HeaderMap, k: &str) -> &'a str {
    headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").trim()
}

/// The User-Agent's product token (`Muse/1.4 (darwin)` -> `Muse/1.4`).
fn ua_name(headers: &HeaderMap) -> String {
    clean(hdr(headers, "user-agent").split_whitespace().next().unwrap_or(""))
}

/// Remember an `initialize`: returns the minted `Mcp-Session-Id`.
pub fn register(params: &Value, headers: &HeaderMap) -> String {
    let info = params.get("clientInfo");
    let s = |k: &str| info.and_then(|i| i.get(k)).and_then(Value::as_str).map(clean).unwrap_or_default();
    let (mut name, version) = (s("name"), s("version"));
    if name.is_empty() {
        name = ua_name(headers);
    }
    if name.is_empty() {
        name = UNKNOWN.to_string();
    }
    let id = random_hex(16);
    if let Ok(mut m) = sessions().lock() {
        let now = Instant::now();
        m.retain(|_, c| now.duration_since(c.seen) < TTL);
        if m.len() >= CAP {
            if let Some(oldest) = m.iter().min_by_key(|(_, c)| c.seen).map(|(k, _)| k.clone()) {
                m.remove(&oldest);
            }
        }
        m.insert(id.clone(), Client { name: name.clone(), seen: now });
    }
    tracing::info!(target: "amux::mcp_lineage", client = %name, version = %version, measured = true, n_considered = 1,
        verdict = "mcp_client_initialized", "an MCP client initialized; its calls are attributed to it");
    id
}

/// The client behind this MCP request: its session, else its User-Agent, else
/// [`UNKNOWN`]. Says at INFO when it had to fall back.
pub fn client_of(headers: &HeaderMap) -> String {
    let sid = hdr(headers, SESSION_HEADER);
    if !sid.is_empty() {
        if let Ok(mut m) = sessions().lock() {
            if let Some(c) = m.get_mut(sid).filter(|c| c.seen.elapsed() < TTL) {
                c.seen = Instant::now();
                return c.name.clone();
            }
        }
    }
    let ua = ua_name(headers);
    let (name, fallback) = if ua.is_empty() { (UNKNOWN.to_string(), "none") } else { (ua, "user_agent") };
    tracing::info!(target: "amux::mcp_lineage", client = %name, fallback, session_id_sent = !sid.is_empty(), measured = true,
        n_considered = 1, verdict = "mcp_client_unnamed",
        "an MCP call had no live Mcp-Session-Id naming its client; attributed by fallback");
    name
}

/// The headers the MCP server's loopback hop adds, so the call it makes is
/// recorded as this client's rather than the owner's.
pub fn hop_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let name = client_of(headers);
    vec![
        ("x-amux-client".into(), format!("amux-mcp-server; client={name}")),
        (VIA_HEADER.into(), format!("mcp:{name}")),
        (PROOF_HEADER.into(), proof().to_string()),
    ]
}

/// The via a Converse tool call carries (converse.rs): `converse:<worker>`.
/// The owner, speaking to that worker's voice agent, drove the call; the
/// worker's identity (or the owner's, for the two owner-relay tools) is what
/// the request runs as. Attribution only, like every via.
pub const CONVERSE_PREFIX: &str = "converse:";

/// The hop headers for a Converse tool call on behalf of the owner via `worker`.
pub fn converse_hop_headers(worker: &str) -> Vec<(String, String)> {
    let w = clean_lane(worker);
    vec![
        ("x-amux-client".into(), format!("amux-converse; worker={w}")),
        (VIA_HEADER.into(), format!("{CONVERSE_PREFIX}{w}")),
        (PROOF_HEADER.into(), proof().to_string()),
    ]
}

/// A worker name as it rides a via: the name's own characters, nothing else.
fn clean_lane(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@')).take(128).collect()
}

/// The stored origin for a via: `converse:<worker>` as it is, else `mcp:<client>`.
pub fn origin_of(via: &str) -> String {
    if via.starts_with(CONVERSE_PREFIX) {
        via.to_string()
    } else {
        format!("mcp:{via}")
    }
}

/// The MCP client this request is attributed to, if any.
pub fn current() -> Option<String> {
    super::instruction_provenance::current().via
}

/// Run `fut` as a call an MCP client made through this server.
pub async fn scoped<F: std::future::Future>(client: String, fut: F) -> F::Output {
    let mut s = super::instruction_provenance::current();
    s.via = Some(client);
    super::instruction_provenance::SOURCE.scope(s, fut).await
}

/// Accept a via only with this process's proof; strip both from every request.
pub fn verified(headers: &mut HeaderMap) -> Option<String> {
    let via = hdr(headers, VIA_HEADER).to_string();
    let ok = !via.is_empty() && hdr(headers, PROOF_HEADER) == proof();
    headers.remove(VIA_HEADER);
    headers.remove(PROOF_HEADER);
    if via.is_empty() {
        return None;
    }
    if !ok {
        tracing::warn!(target: "amux::mcp_lineage", via = %via, measured = true, n_considered = 1,
            verdict = "mcp_via_forged_ignored", "a request carried x-amux-via without this server's proof; ignored and stripped");
        return None;
    }
    // A Converse via names a worker, which may be longer than a client name.
    if let Some(w) = via.strip_prefix(CONVERSE_PREFIX).map(clean_lane).filter(|w| !w.is_empty()) {
        return Some(format!("{CONVERSE_PREFIX}{w}"));
    }
    let name = clean(via.strip_prefix("mcp:").unwrap_or(&via));
    Some(if name.is_empty() { UNKNOWN.to_string() } else { name })
}

/// Layer just inside `auth::require_bearer` (mod.rs).
pub async fn layer(mut req: Request, next: Next) -> Response {
    let Some(client) = verified(req.headers_mut()) else {
        return next.run(req).await;
    };
    tracing::info!(target: "amux::mcp_lineage", client = %client, method = %req.method(), route = %req.uri().path(),
        measured = true, n_considered = 1, verdict = "mcp_call_attributed", "an MCP client's call is attributed to it");
    scoped(client, next.run(req)).await
}

/// The `(type, origin)` a message recorder stores. A send that would read as
/// the owner's own words (a human type) is the MCP client's when one drove it.
pub fn history_stamp(ctype: &str, origin: String) -> (String, String) {
    match current() {
        Some(c) if super::history::HUMAN_TYPES.contains(&ctype.trim().to_lowercase().as_str()) => {
            (MSG_TYPE.to_string(), origin_of(&c))
        }
        _ => (ctype.to_string(), origin),
    }
}

/// A Messages post's author name when an MCP client wrote it.
pub fn post_author_name(name: String) -> String {
    match current() {
        Some(c) => match c.strip_prefix(CONVERSE_PREFIX) {
            Some(w) => converse_author(w),
            None => format!("{c} via MCP"),
        },
        None => name,
    }
}

/// How a Converse-driven message names its author: the owner, by voice,
/// through that worker's Converse tab.
pub fn converse_author(worker: &str) -> String {
    format!("owner via Converse ({worker})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::json;

    fn h(pairs: &[(String, String)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.insert(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        m
    }

    #[test]
    fn a_session_names_its_client_and_the_fallbacks_say_so() {
        let id = register(&json!({"clientInfo": {"name": "Muse; x", "version": "1.2"}}), &HeaderMap::new());
        let named = h(&[(SESSION_HEADER.into(), id)]);
        assert_eq!(client_of(&named), "Muse x");
        let ua = h(&[("user-agent".into(), "Cursor/0.9 (darwin)".into())]);
        assert_eq!(client_of(&ua), "Cursor/0.9");
        assert_eq!(client_of(&HeaderMap::new()), UNKNOWN);
        let stale = h(&[(SESSION_HEADER.into(), "nope".into())]);
        assert_eq!(client_of(&stale), UNKNOWN);
    }

    #[test]
    fn only_this_servers_hop_can_set_a_via() {
        let id = register(&json!({"clientInfo": {"name": "lineage-test"}}), &HeaderMap::new());
        let mut hop = h(&hop_headers(&h(&[(SESSION_HEADER.into(), id)])));
        assert!(hdr(&hop, "x-amux-client").ends_with("client=lineage-test"));
        assert_eq!(verified(&mut hop).as_deref(), Some("lineage-test"));
        assert!(hop.get(VIA_HEADER).is_none() && hop.get(PROOF_HEADER).is_none(), "stripped after reading");
        let mut forged = h(&[(VIA_HEADER.into(), "mcp:Muse".into())]);
        assert_eq!(verified(&mut forged), None);
        assert!(forged.get(VIA_HEADER).is_none(), "a forged via never reaches a handler");
        let mut wrong = h(&[(VIA_HEADER.into(), "mcp:Muse".into()), (PROOF_HEADER.into(), "guess".into())]);
        assert_eq!(verified(&mut wrong), None);
    }

    #[tokio::test]
    async fn initialize_returns_a_session_id_that_names_the_client() {
        let app = super::super::discover::routes().with_state(crate::api::standing_approvals::tests::test_state());
        let body = json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"lineage-test","version":"0.1"}}});
        let req = axum::http::Request::post("/api/mcp-server").header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string())).unwrap();
        let res = tower::ServiceExt::oneshot(app.clone(), req).await.unwrap();
        let sid = res.headers().get("Mcp-Session-Id").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        assert!(!sid.is_empty(), "initialize returns Mcp-Session-Id");
        assert_eq!(client_of(&h(&[(SESSION_HEADER.into(), sid)])), "lineage-test");
        let req = axum::http::Request::post("/api/mcp-server").header("content-type", "application/json")
            .body(axum::body::Body::from(json!({"jsonrpc":"2.0","id":2,"method":"ping"}).to_string())).unwrap();
        let res = tower::ServiceExt::oneshot(app, req).await.unwrap();
        assert!(res.headers().get(SESSION_HEADER).is_none(), "only initialize mints one");
    }

    #[tokio::test]
    async fn a_human_type_becomes_the_clients_and_others_keep_their_stamp() {
        assert_eq!(history_stamp("user", String::new()), ("user".into(), String::new()));
        let (t, o) = scoped("Muse".into(), async { history_stamp("user", String::new()) }).await;
        assert_eq!((t.as_str(), o.as_str()), ("mcp", "mcp:Muse"));
        let (t, o) = scoped("Muse".into(), async { history_stamp("session", "amux".into()) }).await;
        assert_eq!((t.as_str(), o.as_str()), ("session", "amux"), "a worker's own send stays the worker's");
        assert_eq!(scoped("Muse".into(), async { post_author_name("Ethan".into()) }).await, "Muse via MCP");
    }
}
