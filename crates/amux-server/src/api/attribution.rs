//! Who did it, from where: one answer for every surface (owner, 2026-12-23:
//! "Make sure outbound logs who clicked approve, which user etc. we need full
//! attribution across every action").
//!
//! The ledger already proved the actor of every command (`ledger::principal`).
//! What was missing, measured on the owner's Mac that day:
//!
//! - the person behind a click was `owner-token` or the literal `owner`, with
//!   no device, and the Outbound tab showed neither;
//! - a command from a local process that named nobody was `anonymous` with
//!   nothing to go on (41,000 a week);
//! - 44% of journaled record changes had no actor: background jobs and work
//!   handed to a spawned task.
//!
//! So a request now runs inside a [`Who`]: the proven principal and the
//! [`Client`] it came from. The ledger row stores both, the state journal
//! stores the actor (`db::interactions::ACTOR`, which jobs set to
//! `system:<job>`), and every approval writes a `decision` row naming the item
//! it decided, which [`history_in`] reads back.
//!
//! WHAT IS PROOF AND WHAT IS NOT. The actor stays what the server proved. The
//! device, address and sending process are observations beside it, and an
//! inferred worker is `claimed` with authority `inferred:process`: evidence,
//! never permission.

use super::ledger::Principal;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;

/// Where a request came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Client {
    /// `Chrome on Mac`, `Safari on iPhone`, `curl`.
    pub device: String,
    /// The browser's stable id from `X-Amux-Client`: tells two phones apart.
    pub id: String,
    pub ip: String,
    /// The local process that sent a request naming nobody: `curl<bash<codex`,
    /// or why it could not be found.
    pub process: String,
}

impl Client {
    pub fn to_text(&self) -> String {
        let mut m = Map::new();
        for (k, v) in [("device", &self.device), ("id", &self.id), ("ip", &self.ip), ("process", &self.process)] {
            if !v.is_empty() {
                m.insert(k.into(), json!(v));
            }
        }
        Value::Object(m).to_string()
    }
}

/// The proven principal of a request and the client it came from.
#[derive(Debug, Clone)]
pub struct Who {
    pub principal: Principal,
    pub client: Option<Client>,
}

tokio::task_local! {
    static CURRENT: Who;
}

/// Who is behind the request being served, if one is.
pub fn current() -> Option<Who> {
    CURRENT.try_with(Clone::clone).ok()
}

/// Run a request's handler as `who`, and its journaled writes under that name.
pub async fn scope<F: Future>(who: Who, fut: F) -> F::Output {
    let actor = journal_actor(&who.principal);
    let fut = CURRENT.scope(who, fut);
    match actor {
        Some(a) => crate::db::interactions::ACTOR.scope(a, fut).await,
        None => fut.await,
    }
}

/// What was observed of a caller that proved nothing, for a message's source.
pub fn seen_in_scope() -> Option<String> {
    let w = current().filter(|w| w.principal.actor == "anonymous")?;
    match (w.principal.claimed, w.client) {
        (Some(c), _) => Some(format!("sent from {c}")),
        (None, Some(c)) if !c.process.is_empty() => Some(format!("sent by {}", c.process)),
        (None, Some(c)) if !c.device.is_empty() => Some(format!("sent by {}", c.device)),
        _ => None,
    }
}

/// Record where a message came from on a row written outside the send path.
/// Never `owner`: that kind is authority (owner_direction.rs), and only the
/// send path proves it. A database without the columns keeps the row as it is.
pub fn message_source(conn: &Connection, row: i64, kind: &str, reference: &str) -> bool {
    match conn.execute(
        "UPDATE cmd_history SET source_kind=?2, source_ref=?3 WHERE id=?1",
        rusqlite::params![row, kind, reference],
    ) {
        Ok(n) => n == 1,
        Err(e) => {
            tracing::debug!(row, kind, error = %e, verdict = "message_source_unrecorded", "a message row kept no source");
            false
        }
    }
}

/// The name the state journal keeps, in the spelling it already uses: a worker
/// by its bare name, a person as `owner` or `member:<email>`. A request that
/// carries a worker's name beside the owner credential is that worker's tool,
/// not the owner clicking. None when nothing at all is known.
pub fn journal_actor(p: &Principal) -> Option<String> {
    let bare = |s: &str| s.strip_prefix("worker:").unwrap_or(s).to_string();
    match (p.actor.as_str(), &p.claimed) {
        ("owner" | "anonymous", Some(c)) => Some(bare(c)),
        ("anonymous", None) => None,
        (a, _) => Some(bare(a)),
    }
}

/// A user agent in words. Only what the string says; an unknown one is shown
/// as its first product token.
pub fn device(ua: &str) -> String {
    let ua = ua.trim();
    if ua.is_empty() {
        return String::new();
    }
    if !ua.starts_with("Mozilla/") {
        let token = ua.split(['/', ' ']).next().unwrap_or("");
        return match token {
            "AmuxApp" | "AmuxShare" | "Amux" => "amux app".into(),
            "Python-urllib" | "python-requests" => "python script".into(),
            t => t.chars().take(40).collect(),
        };
    }
    let on = if ua.contains("iPhone") {
        "iPhone"
    } else if ua.contains("iPad") {
        "iPad"
    } else if ua.contains("Android") {
        "Android"
    } else if ua.contains("Macintosh") {
        "Mac"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    let app = if ua.contains("Electron/") {
        "amux desktop app"
    } else if ua.contains("Edg/") {
        "Edge"
    } else if ua.contains("Firefox/") || ua.contains("FxiOS/") {
        "Firefox"
    } else if ua.contains("Chrome/") || ua.contains("CriOS/") {
        "Chrome"
    } else if ua.contains("Safari/") {
        "Safari"
    } else if ua.contains("AppleWebKit/") {
        // A WebKit view with no Safari token: an installed web app or a native shell.
        "amux app"
    } else {
        "a browser"
    };
    if on.is_empty() { app.into() } else { format!("{app} on {on}") }
}

fn header<'a>(h: &'a HeaderMap, k: &str) -> &'a str {
    h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").trim()
}

fn client_from(h: &HeaderMap, peer: Option<SocketAddr>) -> Client {
    let id = header(h, "x-amux-client")
        .split(';')
        .find_map(|p| p.trim().strip_prefix("id="))
        .unwrap_or("")
        .chars()
        .take(64)
        .collect();
    // Behind the local sign-in door the peer is the door. The address it
    // relays is the useful one; from anywhere else that header is a claim.
    let relayed = header(h, "x-forwarded-for").split(',').next().unwrap_or("").trim().to_string();
    let ip = match peer {
        Some(p) if p.ip().is_loopback() && relayed.parse::<std::net::IpAddr>().is_ok() => relayed,
        Some(p) => p.ip().to_string(),
        None => String::new(),
    };
    Client { device: device(header(h, "user-agent")), id, ip, process: String::new() }
}

/// Longest a command naming nobody waits while its sending process is found.
const INFER_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// The client of a request. A local command that names nobody has its sending
/// process looked up while the socket is open, and `p` then claims the worker
/// that process runs under. Takes the headers and the peer, not the request: a
/// request body cannot be shared across the wait below.
pub async fn observe(headers: &HeaderMap, peer: Option<SocketAddr>, p: &mut Principal) -> Option<Client> {
    let mut c = client_from(headers, peer);
    let nameless = p.actor == "anonymous" && p.claimed.is_none() && c.id.is_empty();
    if let Some(peer) = peer.filter(|a| nameless && a.ip().is_loopback() && !relayed(headers)) {
        let found = super::request_log::infer_within(peer.port(), INFER_WAIT).await;
        c.process = found.lineage.clone().unwrap_or_else(|| format!("unknown ({})", found.verdict));
        if let Some(w) = found.worker {
            p.claimed = Some(format!("worker:{w}"));
            p.authority = "inferred:process".into();
        }
    }
    (c != Client::default()).then_some(c)
}

fn relayed(h: &HeaderMap) -> bool {
    ["forwarded", "x-forwarded-for", "x-real-ip", "cf-connecting-ip"].iter().any(|k| h.contains_key(*k))
}

/// The name a decision is recorded under in a domain table: `owner`,
/// `member:<email>` or `policy:<name>`. `owner (unproven)` where the server
/// has no credential to check, never a plain `owner`.
pub fn decider(headers: &HeaderMap) -> String {
    use super::human_proof::Proven;
    match super::human_proof::proven(headers) {
        Some(Proven::Owner) => "owner".into(),
        Some(Proven::Member(m)) | Some(Proven::Policy(m)) => m,
        None => "owner (unproven)".into(),
    }
}

// ── Decisions ───────────────────────────────────────────────────────────────

/// The ledger resource of one item that waits for, or went through, a person.
pub fn resource(kind: &str, id: &str) -> String {
    format!("item:{kind}:{id}")
}

/// Write one step of an item's life (`approved`, `rejected`, `scheduled`,
/// `edited`, `cancelled`, ...) to the ledger. The actor is the request's proven
/// one; outside a request it is `by`, with authority `recorded`.
#[allow(clippy::too_many_arguments)]
pub fn note_in(conn: &Connection, who: Option<&Who>, trace: Option<&super::trace::TraceCtx>, kind: &str, id: &str, step: &str, by: &str, note: Option<&str>) {
    let p = who.map(|w| w.principal.clone()).filter(|p| p.actor != "anonymous" || p.claimed.is_some()).unwrap_or_else(|| Principal {
        actor: if by.is_empty() { "anonymous".into() } else { by.to_string() },
        claimed: None,
        on_behalf_of: None,
        authority: "recorded".into(),
    });
    let ev = super::ledger::Event {
        event_id: format!("dec:{}", ulid::Ulid::new()),
        ts_ms: chrono::Utc::now().timestamp_millis(),
        kind: "decision".into(),
        action: Some(format!("{kind}.{step}")),
        resource: Some(resource(kind, id)),
        decision: Some(step.into()),
        outcome: note.map(|n| n.chars().take(300).collect()),
        trace_id: trace.map(|t| t.trace_id.clone()),
        parent_span_id: trace.map(|t| t.span_id.clone()),
        trace_source: trace.map(|_| "inherited".to_string()),
        client: who.and_then(|w| w.client.as_ref()).map(Client::to_text),
        ..Default::default()
    }
    .with_principal(&p);
    super::ledger::append(conn, &ev);
}

/// [`note_in`] through the writer. A failed write is logged, never returned:
/// the decision itself already stands (A11).
pub async fn note(store: &crate::db::SharedStore, kind: &str, id: &str, step: &str, by: &str, reason: Option<String>) {
    write_note(store, current(), kind, id, step, by, reason).await
}

/// [`note`] for a step a rule took, whoever's request it ran in.
pub async fn note_as(store: &crate::db::SharedStore, kind: &str, id: &str, step: &str, by: &str, reason: Option<String>) {
    write_note(store, None, kind, id, step, by, reason).await
}

async fn write_note(store: &crate::db::SharedStore, who: Option<Who>, kind: &str, id: &str, step: &str, by: &str, reason: Option<String>) {
    let trace = super::trace::current();
    let (k, i, s, b) = (kind.to_string(), id.to_string(), step.to_string(), by.to_string());
    let res = store
        .write_async(move |conn| {
            note_in(conn, who.as_ref(), trace.as_ref(), &k, &i, &s, &b, reason.as_deref());
            Ok(crate::db::WriteOutcome { applied: false, events: vec![] })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(kind, item = %id, step, error = %e, measured = true, n_considered = 1,
            verdict = "decision_unrecorded", "a decision stands but its ledger row was not written");
    }
}

// ── Reading it back ─────────────────────────────────────────────────────────

/// Turns recorded actors into names a person reads.
pub struct Names {
    owner: String,
    members: HashMap<String, String>,
}

impl Names {
    pub fn load(conn: &Connection) -> Self {
        let mut members = HashMap::new();
        let mut owner = ["AMUX_OWNER_NAME", "AMUX_OWNER_EMAIL"]
            .iter()
            .filter_map(|k| std::env::var(k).ok())
            .map(|v| v.trim().to_string())
            .find(|v| !v.is_empty());
        if let Ok(mut st) = conn.prepare("SELECT email, COALESCE(name,''), role FROM org_members") {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))) {
                for (email, name, role) in rows.flatten() {
                    let shown = if name.trim().is_empty() { email.clone() } else { format!("{} ({email})", name.trim()) };
                    if role == "owner" && owner.is_none() {
                        owner = Some(shown.clone());
                    }
                    members.insert(email.to_lowercase(), shown);
                }
            }
        }
        Names { owner: owner.unwrap_or_default(), members }
    }

    /// (name to show, kind of actor). Kinds: `person`, `worker`, `app`,
    /// `policy`, `system`, `unknown`.
    pub fn of(&self, conn: &Connection, actor: &str) -> (String, &'static str) {
        let a = actor.trim();
        if let Some(rest) = a.strip_prefix("sequence:") {
            // The owner approved the sequence, not this touch: name both.
            let seq = rest.split('@').next().unwrap_or(rest);
            let by: Option<String> = conn
                .query_row("SELECT approved_by FROM crm_sequences WHERE id=?1", [seq], |r| r.get(0))
                .optional()
                .ok()
                .flatten();
            let who = by.filter(|b| !b.is_empty() && !b.starts_with("sequence:")).map(|b| self.person(&b));
            return match who {
                Some((n, k)) => (format!("{n}, by approving {seq}"), k),
                None => (format!("the approval of {seq}"), "policy"),
            };
        }
        self.person(a)
    }

    /// [`Names::of`] for an actor that needs no lookup.
    pub fn person(&self, actor: &str) -> (String, &'static str) {
        let a = actor.trim();
        if let Some(e) = a.strip_prefix("member:") {
            return (self.members.get(&e.to_lowercase()).cloned().unwrap_or_else(|| e.to_string()), "person");
        }
        if let Some(p) = a.strip_prefix("policy:") {
            return (format!("amux policy {p}"), "policy");
        }
        if let Some(j) = a.strip_prefix("system:") {
            return (format!("amux ({j})"), "system");
        }
        if let Some(w) = a.strip_prefix("worker:") {
            return (w.to_string(), "worker");
        }
        if a.starts_with("app:") {
            return (a.to_string(), "app");
        }
        match a {
            "" | "anonymous" | "unidentified" | "unproven" | "api-anonymous" => ("not recorded".into(), "unknown"),
            // `dashboard` is what the approve button sent before the server
            // proved the owner itself.
            "owner" | "owner-token" | "dashboard" if self.owner.is_empty() => ("Owner".into(), "person"),
            "owner" | "owner-token" | "dashboard" => (format!("{} (owner)", self.owner), "person"),
            "owner (unproven)" => ("Owner (not verified)".into(), "person"),
            "policy" => ("an amux policy".into(), "policy"),
            w => (w.to_string(), "worker"),
        }
    }
}

// ── Who made a worker, a chat or a Work terminal ────────────────────────────

/// Who is creating something now (owner, 2026-12-23: "Workers have attribution
/// for the users that created stuff (the human user, that is), as well as home
/// chat/work"). `by` is who acted; `human` is the person it was for: themselves,
/// or, when a worker creates a worker, the person that worker was created by.
/// `human` is null where nobody was recorded, never a guess.
pub fn origin() -> Value {
    origin_of(current().as_ref(), &recorded_human)
}

/// The person a worker was created by. None for a worker made before creators
/// were recorded: indexing its meta panicked and dropped the whole request.
pub(super) fn recorded_human(worker: &str) -> Option<String> {
    crate::api::session_verbs::load_meta(worker).get("created_by")?["human"].as_str().map(str::to_string)
}

fn origin_of(who: Option<&Who>, human_of: &dyn Fn(&str) -> Option<String>) -> Value {
    let (by, verified) = match who.map(|w| (&w.principal.actor, &w.principal.claimed)) {
        // The owner's credential sent with a worker's name is that worker's tool.
        Some((a, Some(c))) if a == "owner" => (c.clone(), true),
        Some((a, Some(c))) if a == "anonymous" => (c.clone(), false),
        Some((a, _)) => (a.clone(), a != "anonymous"),
        None => (crate::db::interactions::current_actor().unwrap_or_else(|| "anonymous".into()), false),
    };
    let human = if by == "owner" || by.starts_with("member:") {
        Some(by.clone())
    } else {
        by.strip_prefix("worker:").and_then(|w| human_of(super::chat_worker::lane_owner(w)))
    };
    let mut v = json!({ "by": by, "human": human, "verified": verified, "at": crate::config::now_f64() });
    if let Some(d) = who.and_then(|w| w.client.as_ref()).map(|c| c.device.as_str()).filter(|d| !d.is_empty()) {
        v["device"] = json!(d);
    }
    v
}

/// The names, read at most once a minute: the workers list asks per row.
fn names() -> std::sync::Arc<Names> {
    type Held = Option<(std::time::Instant, std::sync::Arc<Names>)>;
    static HELD: std::sync::Mutex<Held> = std::sync::Mutex::new(None);
    if let Some((at, n)) = HELD.lock().ok().and_then(|h| h.clone()) {
        if at.elapsed().as_secs() < 60 {
            return n;
        }
    }
    let conn = super::crm_email::store().and_then(|s| s.read().ok().map(|c| Names::load(&c)));
    let n = std::sync::Arc::new(conn.unwrap_or_else(|| Names { owner: String::new(), members: HashMap::new() }));
    if let Ok(mut h) = HELD.lock() {
        *h = Some((std::time::Instant::now(), n.clone()));
    }
    n
}

/// The name to show for one recorded actor.
pub fn label(actor: &str) -> String {
    names().person(actor).0
}

/// An [`origin`] in the words a page shows. `recorded` is false for something
/// made before this existed; a member's name was kept even then (`legacy`, the
/// verified `CC_CREATOR`), and so was the worker that spawned a worker.
pub fn made_by(origin: &Value, legacy: &str, spawned_by: &str) -> Value {
    describe(&names(), origin, legacy, spawned_by)
}

fn describe(names: &Names, origin: &Value, legacy: &str, spawned_by: &str) -> Value {
    let by = match origin["by"].as_str() {
        Some(b) => b.to_string(),
        None if legacy.starts_with("member:") => legacy.to_string(),
        None if !spawned_by.is_empty() => format!("worker:{spawned_by}"),
        None => String::new(),
    };
    let (name, kind) = names.person(&by);
    let human = origin["human"].as_str().or_else(|| by.starts_with("member:").then_some(by.as_str()));
    let human_name = human.map(|h| names.person(h).0);
    let text = match (kind, &human_name) {
        ("unknown", _) => String::new(),
        ("person", _) => name.clone(),
        (_, Some(h)) => format!("{name}, for {h}"),
        _ => name.clone(),
    };
    json!({
        "text": text, "by": by, "by_kind": kind, "human": human, "human_name": human_name,
        "device": origin["device"], "at": origin["at"], "verified": origin["verified"] == true,
        "recorded": origin["by"].is_string(),
    })
}

/// Carry the request's `Who` into a spawned task (spawned tasks do not inherit it).
pub fn carry<F>(fut: F) -> impl Future<Output = F::Output> + Send + 'static
where
    F: Future + Send + 'static,
    F::Output: Send,
{
    let w = current();
    async move {
        match w {
            Some(w) => CURRENT.scope(w, fut).await,
            None => fut.await,
        }
    }
}

/// The signed-in teammate behind this request, by email; None for the owner.
pub fn member_in_scope() -> Option<String> {
    current()?.principal.actor.strip_prefix("member:").map(str::to_ascii_lowercase)
}

/// One step as the Outbound tab shows it. The address and browser id stay in
/// the ledger: workers and members read this feed.
#[allow(clippy::too_many_arguments)]
fn step(conn: &Connection, names: &Names, what: &str, actor: &str, claimed: Option<&str>, verified: bool, at: f64, client: Option<&Value>, note: Option<&str>) -> Value {
    let (name, kind) = names.of(conn, actor);
    let mut v = json!({ "step": what, "by": actor, "name": name, "by_kind": kind, "verified": verified, "at": at });
    // The owner's credential in a worker's hands is said, not hidden.
    if let Some(c) = claimed.filter(|c| *c != actor) {
        v["through"] = json!(c.strip_prefix("worker:").unwrap_or(c));
    }
    if let Some(d) = client.and_then(|c| c["device"].as_str()).filter(|d| !d.is_empty()) {
        v["device"] = json!(d);
    }
    if let Some(n) = note.filter(|n| !n.trim().is_empty()) {
        v["note"] = json!(n);
    }
    v
}

fn ledger_steps(conn: &Connection, names: &Names, refs: &[String]) -> Vec<Value> {
    let mut out = Vec::new();
    let Ok(mut st) = conn.prepare_cached(
        "SELECT ts, decision, actor, claimed, authority, client, outcome FROM _amux_ledger
          WHERE resource = ?1 AND kind = 'decision' ORDER BY ts",
    ) else {
        return out;
    };
    for r in refs {
        let rows = st.query_map([r], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, Option<String>>(6)?))
        });
        let Ok(rows) = rows else { continue };
        for (ts, what, actor, claimed, authority, client, note) in rows.flatten() {
            let authority = authority.unwrap_or_default();
            // Unproven, but it named a worker: show the name, marked unverified.
            let shown = if actor == "anonymous" { claimed.clone().unwrap_or(actor) } else { actor };
            let verified = matches!(authority.as_str(), "owner_credential" | "member_session" | "owner_policy" | "worker_token" | "app_token");
            let client = client.and_then(|c| serde_json::from_str::<Value>(&c).ok());
            out.push(step(conn, names, what.as_deref().unwrap_or("decided"), &shown, claimed.as_deref(), verified, ts as f64 / 1000.0, client.as_ref(), note.as_deref()));
        }
    }
    out
}

type EmailRows = HashMap<String, Vec<Value>>;

/// The send-audit log by approval id. Parsed again only when the file grew.
fn email_rows(home: &Path) -> std::sync::Arc<EmailRows> {
    type Key = (std::path::PathBuf, u64);
    static CACHE: std::sync::Mutex<Option<(Key, std::sync::Arc<EmailRows>)>> = std::sync::Mutex::new(None);
    let path = crate::integrations::email::email_log_path(home);
    let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let key = (path.clone(), len);
    if let Some((k, v)) = CACHE.lock().ok().and_then(|c| c.clone()) {
        if k == key {
            return v;
        }
    }
    let mut out = EmailRows::new();
    for l in std::fs::read_to_string(&path).unwrap_or_default().lines().filter(|l| l.contains("\"approval_id\"")) {
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        if let Some(id) = v["approval_id"].as_str().map(str::to_string) {
            out.entry(id).or_default().push(v);
        }
    }
    let out = std::sync::Arc::new(out);
    if let Ok(mut c) = CACHE.lock() {
        *c = Some((key, out.clone()));
    }
    out
}

/// An email's steps from the send-audit log, which has carried who decided
/// since long before the ledger did.
fn email_steps(conn: &Connection, names: &Names, rows: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for r in rows {
        let at = r["ts"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp_millis() as f64 / 1000.0).unwrap_or(0.0);
        let s = |k: &str| r[k].as_str().unwrap_or("");
        let c = Some(&r["client"]).filter(|c| c.is_object());
        let through = r["decided_through"].as_str();
        let proven = r["approver_verified"].as_bool() == Some(true);
        if s("blocked") == "approval_required" {
            out.push(step(conn, names, "requested", s("session"), None, r["by_verified"].as_bool() == Some(true), at, c, None));
        } else if !s("blocked").is_empty() {
            continue; // a refused attempt changed nothing; the log keeps it
        } else if s("endpoint") == "edit" {
            out.push(step(conn, names, "edited", s("edited_by"), None, r["by_verified"].as_bool() == Some(true), at, c, None));
        } else if r["withdrawn"] == true || !s("withdrawn_by").is_empty() {
            out.push(step(conn, names, "withdrawn", s("withdrawn_by"), None, r["by_verified"].as_bool() == Some(true), at, c, None));
        } else if r["rejected"] == true {
            out.push(step(conn, names, "rejected", s("rejected_by"), through, proven, at, c, r["reason"].as_str()));
        } else if r["scheduled"] == true {
            if r["approver_edited"] == true {
                out.push(step(conn, names, "edited", s("approved_by"), through, proven, at, c, None));
            }
            out.push(step(conn, names, "scheduled", s("approved_by"), through, proven, at, c, None));
        } else if r["approved"] == true {
            // A scheduled release was approved when it was scheduled.
            if !out.iter().any(|x| x["step"] == "scheduled") {
                if r["approver_edited"] == true {
                    out.push(step(conn, names, "edited", s("approved_by"), through, proven, at, c, None));
                }
                out.push(step(conn, names, "approved", s("approved_by"), through, proven, at, c, None));
            }
            out.push(step(conn, names, "sent", "system:gmail", None, true, at, None, None));
        }
    }
    out
}

/// Put `history` (every step with who, when and from which device) and
/// `decided_by` on each Outbound item.
pub fn annotate(conn: &Connection, home: &Path, items: &mut [Value]) {
    let names = Names::load(conn);
    let emails = email_rows(home);
    for it in items.iter_mut() {
        let s = |k: &str| it[k].as_str().unwrap_or("").to_string();
        let (kind, id, worker, state) = (s("kind"), s("id"), s("worker"), s("state"));
        let (recorded, withdrawn_by) = (s("recorded_by"), s("withdrawn_by"));
        let mut steps = match kind.as_str() {
            "email" => emails.get(&id).map(|r| email_steps(conn, &names, r)).unwrap_or_default(),
            _ => {
                let mut refs = vec![resource(&kind, &id)];
                if it["is_sequence"] == true {
                    refs.push(resource("crm_sequence", &id));
                }
                ledger_steps(conn, &names, &refs)
            }
        };
        // A touch whose email went through its own approval was decided there.
        if let Some(r) = it["email_approval"].as_str().and_then(|a| emails.get(a)) {
            steps.extend(email_steps(conn, &names, r));
        }
        // Edited by the approver before the edit was kept on the record: the
        // text shown is the worker's draft, and the view must say so.
        if kind == "email" && it["draft_text"].is_null() && emails.get(&id).is_some_and(|r| r.iter().any(|x| x["approver_edited"] == true)) {
            it["text_is_draft"] = json!(true);
        }
        let has = |steps: &[Value], w: &[&str]| steps.iter().any(|x| w.iter().any(|k| x["step"] == *k));
        if !has(&steps, &["requested"]) {
            let at = it["created"].as_f64().unwrap_or(0.0);
            steps.push(step(conn, &names, "requested", &worker, None, false, at, None, None));
        }
        // Decided before decisions were written to the ledger: the item's own
        // record says who, with no device.
        const DECIDED: &[&str] = &["approved", "scheduled", "rejected", "withdrawn", "cancelled", "expired"];
        if !has(&steps, DECIDED) && matches!(state.as_str(), "sent" | "declined" | "approved" | "scheduled" | "failed") {
            let withdrawn = it["withdrawn"] == true;
            let what = if withdrawn { "withdrawn" } else if state == "declined" { "rejected" } else { "approved" };
            let by = if withdrawn { withdrawn_by } else { recorded };
            let at = it["decided_at"].as_f64().unwrap_or(0.0);
            steps.push(step(conn, &names, what, &by, None, false, at, None, None));
        }
        if state == "sent" && !has(&steps, &["sent"]) {
            if let Some(at) = it["sent_at"].as_f64() {
                let by = if it["via"] == "browser" { worker.clone() } else { "system:sender".into() };
                steps.push(step(conn, &names, "sent", &by, None, true, at, None, None));
            }
        }
        // Stable: steps at one instant keep the order they were written in; a
        // step with no recorded time sits after the request.
        let first = steps.iter().find(|x| x["step"] == "requested").and_then(|x| x["at"].as_f64()).unwrap_or(0.0);
        steps.sort_by(|a, b| {
            let k = |x: &Value| x["at"].as_f64().filter(|t| *t > 0.0).unwrap_or(first);
            k(a).total_cmp(&k(b))
        });
        let decided = steps.iter().rev().find(|x| DECIDED.iter().any(|k| x["step"] == *k)).cloned();
        it["decided_by"] = decided.unwrap_or(Value::Null);
        it["history"] = json!(steps);
        if let Some(m) = it.as_object_mut() {
            m.remove("recorded_by");
        }
    }
}

// ── How much is attributed ──────────────────────────────────────────────────

#[derive(serde::Deserialize, Default)]
pub struct CoverageQuery {
    pub since_h: Option<f64>,
}

/// `GET /api/audit/coverage?since_h=24`: of what amux recorded, how much names
/// who did it, and what the rest was. The number to watch is `unattributed`;
/// `top_unattributed` says which caller to fix.
pub fn coverage(conn: &Connection, since_h: f64) -> rusqlite::Result<Value> {
    let since = chrono::Utc::now().timestamp_millis() - (since_h * 3_600_000.0) as i64;
    let since_rfc = chrono::DateTime::from_timestamp_millis(since).map(|t| t.to_rfc3339()).unwrap_or_default();
    let count = |sql: &str, p: &dyn rusqlite::ToSql| -> rusqlite::Result<(i64, i64)> {
        conn.query_row(sql, [p], |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))))
    };
    // Commands: proven, named but not proven, found by process, or nobody.
    let mut by = Map::new();
    let (mut n, mut nobody) = (0i64, 0i64);
    let mut st = conn.prepare(
        "SELECT CASE WHEN actor <> 'anonymous' THEN 'proven'
                     WHEN authority = 'inferred:process' THEN 'inferred'
                     WHEN claimed IS NOT NULL THEN 'named_unproven' ELSE 'unattributed' END, COUNT(*)
           FROM _amux_ledger WHERE ts >= ?1 AND kind IN ('interaction','decision') GROUP BY 1")?;
    for row in st.query_map([since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (k, c) = row?;
        n += c;
        if k == "unattributed" {
            nobody = c;
        }
        by.insert(k, json!(c));
    }
    let mut st = conn.prepare(
        "SELECT action, COALESCE(json_extract(client,'$.device'),''), COALESCE(json_extract(client,'$.process'),''), COUNT(*) c
           FROM _amux_ledger WHERE ts >= ?1 AND kind = 'interaction' AND actor = 'anonymous' AND claimed IS NULL
          GROUP BY 1,2,3 ORDER BY c DESC LIMIT 20")?;
    let top: Vec<Value> = st
        .query_map([since], |r| Ok(json!({"action": r.get::<_, Option<String>>(0)?, "device": r.get::<_, String>(1)?,
            "process": r.get::<_, String>(2)?, "count": r.get::<_, i64>(3)?})))?
        .collect::<rusqlite::Result<_>>()?;
    let mut st = conn.prepare(
        "SELECT claimed, authority, COUNT(*) c FROM _amux_ledger
          WHERE ts >= ?1 AND kind = 'interaction' AND actor = 'anonymous' AND claimed IS NOT NULL
          GROUP BY 1,2 ORDER BY c DESC LIMIT 20")?;
    let unproven: Vec<Value> = st
        .query_map([since], |r| Ok(json!({"claimed": r.get::<_, String>(0)?, "why": r.get::<_, Option<String>>(1)?, "count": r.get::<_, i64>(2)?})))?
        .collect::<rusqlite::Result<_>>()?;
    let (changes, changes_nobody) = count(
        "SELECT COUNT(*), SUM(COALESCE(actor,'') = '') FROM _amux_state_events WHERE at >= ?1", &since_rfc)?;
    let has_messages: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('cmd_history') WHERE name='source_kind'", [], |r| r.get::<_, i64>(0))? > 0;
    let (msgs, msgs_nobody) = if has_messages {
        count("SELECT COUNT(*), SUM(COALESCE(source_kind,'') IN ('','unknown')) FROM cmd_history WHERE ts >= ?1", &since)?
    } else {
        (0, 0)
    };
    let total = n + changes + msgs;
    Ok(json!({
        "since_h": since_h,
        "commands": {"total": n, "unattributed": nobody, "by": by, "top_unattributed": top, "named_unproven": unproven},
        "record_changes": {"total": changes, "unattributed": changes_nobody},
        "messages": {"total": msgs, "unattributed": msgs_nobody},
        "unattributed": nobody + changes_nobody + msgs_nobody,
        "attributed_pct": if total > 0 { json!(((total - nobody - changes_nobody - msgs_nobody) as f64 * 1000.0 / total as f64).round() / 10.0) } else { Value::Null },
        "measured": true,
        "n_considered": total,
    }))
}

pub async fn coverage_route(State(state): State<super::AppState>, Query(q): Query<CoverageQuery>) -> Response {
    let since_h = q.since_h.filter(|h| h.is_finite() && *h > 0.0).unwrap_or(24.0).min(24.0 * 31.0);
    match state.store.read_async(move |c| Ok(coverage(c, since_h)?)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (axum::http::StatusCode::SERVICE_UNAVAILABLE, Json(json!({"measured": false, "n_considered": 0,
            "why_unmeasured": e.to_string()}))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHROME: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

    fn owner_on(device: &str) -> Who {
        Who {
            principal: Principal { actor: "owner".into(), claimed: None, on_behalf_of: None, authority: "owner_credential".into() },
            client: Some(Client { device: device.into(), id: "b1".into(), ip: "100.64.0.3".into(), process: String::new() }),
        }
    }

    #[test]
    fn a_user_agent_reads_as_a_device() {
        assert_eq!(device(CHROME), "Chrome on Mac");
        assert_eq!(device("Mozilla/5.0 (iPhone; CPU iPhone OS 18_7 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1"), "Safari on iPhone");
        assert_eq!(device("Mozilla/5.0 (iPhone; CPU iPhone OS 18_7 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148"), "amux app on iPhone");
        assert_eq!(device("curl/8.7.1"), "curl");
        assert_eq!(device("Python-urllib/3.11"), "python script");
        assert_eq!(device(""), "");
    }

    #[test]
    fn the_journal_names_a_worker_bare_and_never_guesses() {
        let p = |a: &str, c: Option<&str>| Principal { actor: a.into(), claimed: c.map(str::to_string), on_behalf_of: None, authority: String::new() };
        assert_eq!(journal_actor(&p("worker:gtm", None)).as_deref(), Some("gtm"));
        assert_eq!(journal_actor(&p("owner", None)).as_deref(), Some("owner"));
        assert_eq!(journal_actor(&p("owner", Some("worker:gtm"))).as_deref(), Some("gtm"), "a worker's tool holding the owner token is that worker");
        assert_eq!(journal_actor(&p("member:a@x.io", None)).as_deref(), Some("member:a@x.io"));
        assert_eq!(journal_actor(&p("anonymous", None)), None);
    }

    #[test]
    fn what_a_person_makes_names_them_and_what_a_worker_makes_names_its_person_too() {
        let names = Names { owner: "Ada Owner".into(), members: HashMap::from([("bo@x.io".into(), "Bo (bo@x.io)".into())]) };
        let who = |a: &str, c: Option<&str>| Who { principal: Principal { actor: a.into(), claimed: c.map(str::to_string), on_behalf_of: None, authority: String::new() },
            client: Some(Client { device: "Chrome on Mac".into(), ..Default::default() }) };
        let made = |w: &str| (w == "lead").then(|| "member:bo@x.io".to_string());
        let show = |o: &Value| describe(&names, o, "", "")["text"].as_str().unwrap().to_string();

        let o = origin_of(Some(&who("owner", None)), &made);
        assert_eq!((o["human"].as_str(), o["device"].as_str()), (Some("owner"), Some("Chrome on Mac")));
        assert_eq!(show(&o), "Ada Owner (owner)");
        assert_eq!(show(&origin_of(Some(&who("member:bo@x.io", None)), &made)), "Bo (bo@x.io)");
        assert_eq!(show(&origin_of(Some(&who("worker:lead", None)), &made)), "lead, for Bo (bo@x.io)");
        let tool = origin_of(Some(&who("owner", Some("worker:lead"))), &made);
        assert_eq!(show(&tool), "lead, for Bo (bo@x.io)", "a worker holding the owner token is not the owner clicking");
        let orphan = origin_of(Some(&who("worker:old", None)), &made);
        assert_eq!((orphan["human"].is_null(), show(&orphan).as_str()), (true, "old"), "nobody recorded is not guessed");
        assert_eq!(show(&origin_of(None, &made)), "");
        // The shipped lookup, on a worker with no record: every worker made before 2026-12-23.
        assert_eq!(recorded_human("zz-made-before-creators-were-recorded"), None);
    }

    #[test]
    fn a_worker_made_before_this_shows_only_what_was_kept() {
        let names = Names { owner: "Ada Owner".into(), members: HashMap::new() };
        let d = |legacy: &str, spawned: &str| describe(&names, &Value::Null, legacy, spawned);
        assert_eq!((d("Mac", "")["text"].as_str(), d("Mac", "")["recorded"].as_bool()), (Some(""), Some(false)), "a device name is not a person");
        assert_eq!(d("member:bo@x.io", "")["human"], "member:bo@x.io");
        assert_eq!(d("Mac", "lead")["text"], "lead");
    }

    #[test]
    fn a_decision_reads_back_with_who_when_and_the_device_but_not_the_address() {
        let c = crate::db::migrate::test_memdb();
        note_in(&c, Some(&owner_on("Chrome on Mac")), None, "outbound", "OUT-7", "approved", "owner-token", Some("fine"));
        let dir = tempfile::tempdir().unwrap();
        let mut items = vec![json!({"kind": "outbound", "id": "OUT-7", "worker": "gtm", "state": "sent", "created": 10.0, "sent_at": 9e12, "via": "browser", "recorded_by": "owner-token"})];
        annotate(&c, dir.path(), &mut items);
        let h = items[0]["history"].as_array().unwrap();
        let steps: Vec<&str> = h.iter().map(|s| s["step"].as_str().unwrap()).collect();
        assert_eq!(steps, ["requested", "approved", "sent"], "{h:?}");
        assert_eq!((h[1]["by"].as_str(), h[1]["by_kind"].as_str(), h[1]["device"].as_str(), h[1]["verified"].as_bool()),
            (Some("owner"), Some("person"), Some("Chrome on Mac"), Some(true)));
        assert_eq!(h[2]["by"], "gtm", "the worker posted it");
        assert_eq!(items[0]["decided_by"]["step"], "approved");
        assert!(items[0].get("recorded_by").is_none());
        assert!(!items[0].to_string().contains("100.64.0.3"), "workers read this feed");
        let kept: String = c.query_row("SELECT client FROM _amux_ledger WHERE kind='decision'", [], |r| r.get(0)).unwrap();
        assert!(kept.contains("100.64.0.3"), "the ledger keeps the address: {kept}");
        assert_eq!(super::super::ledger::verify(&c)["chain_ok"], true);
    }

    #[test]
    fn an_item_decided_before_this_existed_names_its_recorded_decider_or_says_so() {
        let c = crate::db::migrate::test_memdb();
        let dir = tempfile::tempdir().unwrap();
        let mut items = vec![
            json!({"kind": "outbound", "id": "OUT-1", "worker": "gtm", "state": "declined", "created": 10.0, "decided_at": 20.0, "recorded_by": "member:ann@x.io"}),
            json!({"kind": "social", "id": "4", "worker": "smm", "state": "sent", "created": 10.0}),
        ];
        annotate(&c, dir.path(), &mut items);
        assert_eq!((items[0]["decided_by"]["step"].as_str(), items[0]["decided_by"]["name"].as_str(), items[0]["decided_by"]["verified"].as_bool()),
            (Some("rejected"), Some("ann@x.io"), Some(false)));
        assert_eq!(items[1]["decided_by"]["by_kind"], "unknown", "never guessed");
    }

    #[test]
    fn an_emails_steps_come_from_the_send_log_edits_included() {
        let c = crate::db::migrate::test_memdb();
        let dir = tempfile::tempdir().unwrap();
        let p = crate::integrations::email::email_log_path(dir.path());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let rows = [
            json!({"ts": "2026-12-23T10:00:00Z", "endpoint": "send", "blocked": "approval_required", "approval_id": "apr_1", "session": "gtm"}),
            json!({"ts": "2026-12-23T10:01:00Z", "endpoint": "edit", "approval_id": "apr_1", "session": "gtm", "edited_by": "gtm"}),
            json!({"ts": "2026-12-23T10:02:00Z", "endpoint": "approve", "blocked": "draft_edited_since_viewed", "approval_id": "apr_1"}),
            json!({"ts": "2026-12-23T10:03:00Z", "endpoint": "send", "via": "gmail", "approved": true, "approval_id": "apr_1", "approved_by": "owner-token",
                "approver_verified": true, "approver_edited": true, "client": {"device": "Safari on iPhone"}, "session": "gtm"}),
        ];
        std::fs::write(&p, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        let mut items = vec![json!({"kind": "email", "id": "apr_1", "worker": "gtm", "state": "sent", "created": 1.0})];
        annotate(&c, dir.path(), &mut items);
        let h: Vec<(String, String)> = items[0]["history"].as_array().unwrap().iter()
            .map(|s| (s["step"].as_str().unwrap().into(), s["device"].as_str().unwrap_or("").into())).collect();
        let want = [("requested", ""), ("edited", ""), ("edited", "Safari on iPhone"), ("approved", "Safari on iPhone"), ("sent", "")];
        assert_eq!(h, want.map(|(a, b)| (a.to_string(), b.to_string())));
        assert_eq!(items[0]["text_is_draft"], true, "the edited words were not kept then, and the view says so");
    }

    #[test]
    fn a_policy_inside_a_workers_request_is_not_that_worker_approving_itself() {
        let c = crate::db::migrate::test_memdb();
        note_in(&c, None, None, "email", "apr_2", "approved", "policy:standing-approval-3", None);
        let (actor, auth): (String, String) = c.query_row("SELECT actor, authority FROM _amux_ledger WHERE kind='decision'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((actor.as_str(), auth.as_str()), ("policy:standing-approval-3", "recorded"));
    }

    #[test]
    fn coverage_counts_what_names_nobody_and_who_sent_it() {
        let c = crate::db::migrate::test_memdb();
        let now = chrono::Utc::now().timestamp_millis();
        let ev = |id: &str, p: Principal, client: Option<&str>| super::super::ledger::append(&c, &super::super::ledger::Event {
            event_id: id.into(), ts_ms: now, kind: "interaction".into(), action: Some("POST /api/x".into()), client: client.map(str::to_string), ..Default::default() }.with_principal(&p));
        ev("a", owner_on("x").principal, None);
        ev("b", Principal::anonymous(Some("worker:w".into())), None);
        ev("c", Principal::anonymous(None), Some(r#"{"device":"curl","process":"curl<cron"}"#));
        let v = coverage(&c, 1.0).unwrap();
        assert_eq!((v["commands"]["total"].as_i64(), v["commands"]["unattributed"].as_i64()), (Some(3), Some(1)), "{v}");
        assert_eq!(v["commands"]["top_unattributed"][0]["process"], "curl<cron");
        assert_eq!(v["measured"], true);
    }

    #[test]
    fn a_device_is_cleared_only_by_an_erasure() {
        let c = crate::db::migrate::test_memdb();
        note_in(&c, Some(&owner_on("Chrome on Mac")), None, "outbound", "OUT-9", "approved", "", None);
        assert!(c.execute("UPDATE _amux_ledger SET client='{}'", []).is_err());
        assert!(c.execute("UPDATE _amux_ledger SET client=NULL", []).is_err());
    }
}
