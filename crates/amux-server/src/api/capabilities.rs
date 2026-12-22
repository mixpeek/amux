//! What a worker may do: one resolver over the facts amux already keeps
//! (governance PR 11).
//!
//! A capability is "a credential and its limits" (VISION A2), not a new
//! object (A1). Most of them already have a home, and this module reads that
//! home rather than keeping a second copy (A10):
//!
//! | capability | source of truth |
//! |---|---|
//! | `connectors` | the `connectors` scope layer (`scope::effective_connectors`, PR 4's entitlement) |
//! | `outbound` | `AMUX_EMAIL_EXTERNAL_ALLOW` / `AMUX_EMAIL_EXTERNAL_EXEMPT` (`email_scope::bypass_rule`) |
//! | `spend` | the vault items' own limits (`vault.rs`) |
//! | `folders` | NEW: `AMUX_CAP_FOLDERS`, on the worker, group or global env layer |
//! | `publish` | NEW: `AMUX_CAP_PUBLISH` = `public` (default) / `internal` / `none` |
//! | `message` | the group boundary, widened by NEW `AMUX_CAP_MESSAGE` (workers or `group:<name>`) |
//!
//! Broad by default. Inside its own folder a worker is never limited, and a
//! folder no worker owns is open. The one new default limit is the customer
//! boundary: a path inside ANOTHER worker's folder (one that is not an
//! ancestor of the worker's own) needs a grant. No tool or website lists live
//! here (A2: amux is never the ceiling on the model).
//!
//! `AMUX_CAP_*` keys are owner-only (`scope::OWNER_ONLY_ENV_PREFIXES`): a
//! worker writing its own layer cannot grant itself one.
//!
//! `AMUX_CAPABILITIES` (A11):
//! - `report` (default): a boundary crossing is allowed, counted and logged
//!   `capability_would_refuse`. No card is filed.
//! - `enforce`: refused with a 403 naming the capability and how to grant it,
//!   and ONE Needs-you card per (worker, capability) asks the owner (ethos 3:
//!   every refusal has a truthful next step). Each refusal leaves a policy
//!   receipt, which the ledger copies.
//! - `off`: the new folder and publish checks are skipped; refusals that
//!   existed before this module (group boundary, connector entitlement) are
//!   unchanged but file no card.

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

pub use super::worker_identity::Mode;

pub const MODE_ENV: &str = "AMUX_CAPABILITIES";
pub const FOLDERS_KEY: &str = "AMUX_CAP_FOLDERS";
pub const PUBLISH_KEY: &str = "AMUX_CAP_PUBLISH";
pub const MESSAGE_KEY: &str = "AMUX_CAP_MESSAGE";

pub fn mode() -> Mode {
    Mode::parse(std::env::var(MODE_ENV).ok().as_deref())
}

static STORE: OnceLock<crate::db::SharedStore> = OnceLock::new();

/// Called once by the router so refusals can file their card.
pub fn install_store(store: crate::db::SharedStore) {
    if STORE.set(store).is_err() {
        tracing::debug!("store already installed; keeping the first");
    }
}

// ── Layers ──────────────────────────────────────────────────────────────────

/// One value of a key and the layer it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layered {
    pub value: String,
    pub layer: String,
}

fn env_value(path: &Path, key: &str) -> Option<String> {
    super::session_verbs::EnvFile::load(path)
        .get(key)
        .map(|v| v.trim().trim_matches('"').trim_matches('\'').trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Every layer that sets `key` for `lane`, most specific first: the worker,
/// then each of its groups (its own `CC_TAGS`), then the global `amux.env`.
pub fn layers(home: &Path, lane: &str, key: &str) -> Vec<Layered> {
    let mut out = Vec::new();
    if !valid_lane(lane) {
        return out;
    }
    if let Some(v) = env_value(&home.join("sessions").join(format!("{lane}.env")), key) {
        out.push(Layered { value: v, layer: format!("worker {lane}") });
    }
    for g in super::scope::session_tags_of(home, lane) {
        if let Some(v) = env_value(&home.join("env").join(format!("{g}.env")), key) {
            out.push(Layered { value: v, layer: format!("group {g}") });
        }
    }
    if let Some(v) = env_value(&home.join("amux.env"), key) {
        out.push(Layered { value: v, layer: "global amux.env".into() });
    }
    out
}

/// A worker name that may become a path: `^[A-Za-z0-9_-]{1,64}$`
/// (mixpeek-security, sweep unit 57). `..%2Fx` once reached
/// `sessions/../x.env` and told the caller whether any `*.env` existed.
pub fn valid_lane(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn split_list(v: &str) -> Vec<String> {
    v.split([',', ';', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

// ── Folders ─────────────────────────────────────────────────────────────────

fn expand(home_dir: &Path, raw: &str) -> PathBuf {
    let raw = raw.trim();
    let p = if raw == "~" {
        home_dir.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home_dir.join(rest)
    } else {
        PathBuf::from(raw)
    };
    normalize(&p)
}

/// The path with `.` and `..` folded and symlinks resolved as far as the path
/// exists, so `customers/contoso/../fabrikam` and a link into another folder are
/// judged where they land.
pub fn normalize(p: &Path) -> PathBuf {
    let mut lexical = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            other => lexical.push(other.as_os_str()),
        }
    }
    // Resolve the longest existing prefix, then re-append the rest.
    let mut existing = lexical.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = existing.canonicalize() {
            let mut out = c;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return out;
        }
        match (existing.file_name().map(|s| s.to_os_string()), existing.parent().map(Path::to_path_buf)) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                existing = parent;
            }
            _ => return lexical,
        }
    }
}

fn user_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// (worker, folder) for every worker that has one, archived ones included:
/// an archived customer's files are still that customer's.
pub fn worker_folders(home: &Path) -> Vec<(String, PathBuf)> {
    let hd = user_home();
    let Ok(rd) = std::fs::read_dir(home.join("sessions")) else { return vec![] };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("env") {
            continue;
        }
        let Some(name) = p.file_stem().and_then(|s| s.to_str()).map(String::from) else { continue };
        if let Some(dir) = env_value(&p, "CC_DIR") {
            out.push((name, expand(&hd, &dir)));
        }
    }
    out.sort();
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderDecision {
    /// Allowed, and why (own folder, a grant and its layer, unowned...).
    Allowed(String),
    /// Inside another worker's folder with no grant.
    Boundary { owner: String, owner_dir: PathBuf },
}

/// May `lane` touch `path`?
pub fn folder_decision(home: &Path, lane: &str, path: &Path) -> FolderDecision {
    let hd = user_home();
    let target = normalize(path);
    for l in layers(home, lane, FOLDERS_KEY) {
        for g in split_list(&l.value) {
            if g == "*" {
                return FolderDecision::Allowed(format!("{FOLDERS_KEY}=* ({})", l.layer));
            }
            if target.starts_with(expand(&hd, &g)) {
                return FolderDecision::Allowed(format!("{FOLDERS_KEY} {g} ({})", l.layer));
            }
        }
    }
    let folders = worker_folders(home);
    let own = folders.iter().find(|(n, _)| n == lane).map(|(_, d)| d.clone());
    // The deepest folder that holds the target decides whose it is.
    let deepest = folders
        .iter()
        .filter(|(_, d)| target.starts_with(d))
        .max_by_key(|(_, d)| d.components().count());
    let Some((owner, owner_dir)) = deepest else {
        return FolderDecision::Allowed("outside every worker's folder".into());
    };
    if owner == lane || own.as_ref() == Some(owner_dir) {
        return FolderDecision::Allowed("the worker's own folder".into());
    }
    // A folder that CONTAINS the worker's own (a home-folder worker, a repo
    // root) is shared ground, not another customer's.
    if own.as_ref().is_some_and(|o| o.starts_with(owner_dir)) {
        return FolderDecision::Allowed(format!("{owner}'s folder contains this worker's own"));
    }
    FolderDecision::Boundary { owner: owner.clone(), owner_dir: owner_dir.clone() }
}

// ── Publish and message ────────────────────────────────────────────────────

/// `public` (default), `internal` or `none`, and the layer that set it.
pub fn publish_level(home: &Path, lane: &str) -> (String, String) {
    match layers(home, lane, PUBLISH_KEY).into_iter().next() {
        Some(l) => {
            let v = l.value.to_ascii_lowercase();
            let v = if matches!(v.as_str(), "public" | "internal" | "none") { v } else { "none".into() };
            (v, l.layer)
        }
        None => ("public".into(), "default (publish waits for a person's approval)".into()),
    }
}

/// Does a link of `kind` fit the publish level? `internal` admits internal
/// links only; `none` admits nothing.
pub fn publish_allows(level: &str, kind: &str) -> bool {
    match level {
        "public" => true,
        "internal" => kind == "internal",
        _ => false,
    }
}

/// Extra targets `lane` may message beyond its groups: worker names and
/// `group:<name>` entries, union over layers.
pub fn message_grants(home: &Path, lane: &str) -> Vec<Layered> {
    let mut out = Vec::new();
    for l in layers(home, lane, MESSAGE_KEY) {
        for v in split_list(&l.value) {
            out.push(Layered { value: v, layer: l.layer.clone() });
        }
    }
    out
}

/// Is `target` (in `target_groups`) among `origin`'s message grants?
pub fn message_granted(home: &Path, origin: &str, target: &str, target_groups: &BTreeSet<String>) -> Option<String> {
    message_grants(home, origin).into_iter().find_map(|g| {
        let hit = if g.value == "*" {
            true
        } else if let Some(group) = g.value.strip_prefix("group:") {
            target_groups.contains(group)
        } else {
            g.value.eq_ignore_ascii_case(target)
        };
        hit.then(|| format!("{MESSAGE_KEY} {} ({})", g.value, g.layer))
    })
}

// ── The view ────────────────────────────────────────────────────────────────

/// The effective capabilities of `lane`, each with where it came from.
pub fn for_worker(home: &Path, conn: Option<&rusqlite::Connection>, lane: &str) -> Value {
    let groups = super::scope::session_tags_of(home, lane);
    let own = worker_folders(home).into_iter().find(|(n, _)| n == lane).map(|(_, d)| d);
    let connectors = match super::scope::effective_connectors(conn, home, lane) {
        Ok(m) => json!({"measured": true, "entitled": Value::Object(m),
            "source": "connectors scope (global, then groups, then worker)"}),
        Err(e) => json!({"measured": false, "error": e}),
    };
    let outbound = match super::email_scope::bypass_rule(home, lane) {
        Some(rule) => json!({"value": "allow", "source": rule}),
        None => json!({"value": "held", "source": "default: external email waits for a person's approval"}),
    };
    let (publish, publish_src) = publish_level(home, lane);
    let folder_grants: Vec<Value> = layers(home, lane, FOLDERS_KEY)
        .into_iter()
        .map(|l| json!({"paths": split_list(&l.value), "source": l.layer}))
        .collect();
    let message: Vec<Value> = message_grants(home, lane)
        .into_iter()
        .map(|g| json!({"target": g.value, "source": g.layer}))
        .collect();
    json!({
        "worker": lane,
        "measured": true,
        "mode": mode().as_str(),
        "groups": groups,
        "connectors": connectors,
        "folders": {
            "own": own.map(|p| p.to_string_lossy().into_owned()),
            "grants": folder_grants,
            "default": "the worker's own folder, any folder containing it, and every folder no worker owns; \
                        another worker's folder needs AMUX_CAP_FOLDERS",
        },
        "outbound": outbound,
        "spend": {"source": "vault items' max_usd_without_approval and spend_limits_usd (GET /api/vault)"},
        "publish": {"value": publish, "source": publish_src},
        "message": {"groups": groups, "grants": message,
            "default": "workers sharing a group, open groups, and the worker's own Chat tab"},
    })
}

// ── Refusal ─────────────────────────────────────────────────────────────────

pub(crate) mod counters {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    static C: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
    pub fn bump(key: &str) {
        if let Ok(mut m) = C.lock() {
            *m.entry(key.to_string()).or_default() += 1;
        }
    }
    pub fn snapshot() -> BTreeMap<String, u64> {
        C.lock().map(|m| m.clone()).unwrap_or_default()
    }
}

/// What to do about a crossing in the current mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    WouldRefuse,
    Refuse,
}

pub fn verdict_for(mode: Mode) -> Verdict {
    match mode {
        Mode::Off => Verdict::Allow,
        Mode::Report => Verdict::WouldRefuse,
        Mode::Enforce => Verdict::Refuse,
    }
}

/// How the owner grants `capability` to `lane`.
pub fn grant_hint(capability: &str, lane: &str, detail: &str) -> String {
    match capability {
        "folders" => format!(
            "set {FOLDERS_KEY}={detail} on worker {lane} (PUT /api/scope level=worker name={lane} cap=env), \
             or on one of its groups"
        ),
        "publish" => format!("set {PUBLISH_KEY}=public (or internal) on worker {lane}"),
        "message" => format!("set {MESSAGE_KEY}={detail} on worker {lane}, or put both workers in one group"),
        "connectors" => format!("enable {detail} for worker {lane} in its Connectors scope"),
        "mac_apps" => format!(
            "add {detail} to {} for worker {lane} (Scope tab), so it may use that app on this Mac",
            crate::integrations::computer_mac::APPS_KEY
        ),
        "mac_outside" => format!(
            "let worker {lane} act in Mac apps for 30 minutes although it read outside content (sets {})",
            crate::integrations::computer_mac::OUTSIDE_UNTIL_KEY
        ),
        _ => format!("grant {capability} to {lane}"),
    }
}

/// The open ask of `capability` for `lane`, if one is waiting on the owner:
/// `{worker, capability, resource, asked_at}`.
pub fn open_ask(home: &Path, lane: &str, capability: &str) -> Option<Value> {
    let all: Map<String, Value> = serde_json::from_str(&std::fs::read_to_string(asks_file(home)).ok()?).ok()?;
    all.get(&ask_key(lane, capability)).cloned()
}

fn asks_file(home: &Path) -> PathBuf {
    home.join("capability-asks.json")
}

fn ask_key(lane: &str, capability: &str) -> String {
    format!("{lane}\u{0}{capability}")
}

/// Record a crossing: counted, logged, receipted, and in enforce mode a card
/// is filed (once per worker and capability). Returns the 403 to send when
/// the mode refuses, `None` when the request goes ahead.
pub fn cross(home: &Path, lane: &str, capability: &str, resource: &str, detail: &str) -> Option<Response> {
    cross_with(home, lane, capability, resource, detail, mode())
}

pub fn cross_with(home: &Path, lane: &str, capability: &str, resource: &str, detail: &str, mode: Mode) -> Option<Response> {
    let v = verdict_for(mode);
    let hint = grant_hint(capability, lane, detail);
    match v {
        Verdict::Allow => {
            counters::bump(&format!("{capability}.unchecked"));
            None
        }
        Verdict::WouldRefuse => {
            counters::bump(&format!("{capability}.would_refuse"));
            tracing::warn!(worker = lane, capability, resource, measured = true, n_considered = 1,
                verdict = "capability_would_refuse", "a worker crossed a capability boundary (report mode: allowed)");
            receipt(lane, capability, resource, "would_refuse", &hint);
            None
        }
        Verdict::Refuse => {
            // A MENTION IS NOT A GRANT (mixpeek-security, sweep unit 57). Any
            // owner message naming the resource ("do not touch fabrikam"
            // counts) used to write a permanent AMUX_CAP_* setting. Now only
            // the card's Approve writes a grant. The owner's words still do
            // two things: a Mac app he named is opened for THIS request only
            // (owner, 2026-12-16: "open athena intelligence app on my mac"),
            // and the card quotes his message so he can approve at a glance.
            let names: Vec<String> = split_list(detail)
                .into_iter()
                .chain(std::iter::once(resource.to_string()))
                .filter_map(|n| n.trim_end_matches('/').rsplit('/').next().map(str::to_string))
                .collect();
            let named = owner_named(lane, &names, chrono::Utc::now().timestamp_millis());
            if let (Some((msg, _)), "mac_apps") = (&named, capability) {
                counters::bump(&format!("{capability}.allowed_once_by_owner_words"));
                tracing::warn!(worker = lane, capability, resource, msg = %format!("MSG-{msg}"), measured = true, n_considered = 1,
                    verdict = "capability_allowed_once_by_owner_words", "the owner named this app to this worker: allowed for this request, nothing granted");
                receipt(lane, capability, resource, "allow_once_owner_words", &format!("MSG-{msg}"));
                return None;
            }
            counters::bump(&format!("{capability}.refused"));
            tracing::warn!(worker = lane, capability, resource, measured = true, n_considered = 1,
                verdict = "capability_refused", "a worker was refused outside its capabilities");
            receipt(lane, capability, resource, "deny", &hint);
            let hint_card = match &named {
                Some((msg, text)) => format!("{hint} The owner wrote to this worker (MSG-{msg}): \"{}\"", quote_line(text, 300)),
                None => hint.clone(),
            };
            file_card(home, lane, capability, resource, &hint_card, grant_write(home, lane, capability, detail));
            Some(refusal(lane, capability, resource, &hint))
        }
    }
}

/// A capability that already refuses on its own (connector entitlement, the
/// group boundary) asks the owner too, in enforce mode only.
pub fn existing_refusal(home: &Path, lane: &str, capability: &str, resource: &str, detail: &str) {
    if mode() != Mode::Enforce {
        counters::bump(&format!("{capability}.existing_refusal_uncarded"));
        return;
    }
    counters::bump(&format!("{capability}.refused"));
    let hint = grant_hint(capability, lane, detail);
    file_card(home, lane, capability, resource, &hint, grant_write(home, lane, capability, detail));
}

/// A boundary that always refuses, whatever AMUX_CAPABILITIES says (computer
/// use on the owner's Mac): ask the owner, once per worker and capability.
pub fn ask(home: &Path, lane: &str, capability: &str, resource: &str, detail: &str) {
    counters::bump(&format!("{capability}.refused"));
    let hint = grant_hint(capability, lane, detail);
    receipt(lane, capability, resource, "deny", &hint);
    file_card(home, lane, capability, resource, &hint, grant_write(home, lane, capability, detail));
}

/// The worker crossed nothing this time: a later crossing may ask again once
/// an earlier card was answered.
/// Returns the ask that was open, if one was.
pub fn clear_ask(home: &Path, lane: &str, capability: &str) -> Option<Value> {
    let f = asks_file(home);
    let mut all: Map<String, Value> = std::fs::read_to_string(&f)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let was = all.remove(&ask_key(lane, capability))?;
    if let Err(e) = crate::integrations::secure_store::write(&f, Value::Object(all).to_string().as_bytes()) {
        tracing::warn!(error = %e, verdict = "capability_ask_unsaved", "clearing the capability ask was not saved; the worker may not be asked again");
    }
    Some(was)
}

/// What a worker is told when the owner grants a capability it was refused.
/// Without it the worker ends its turn on "approve and I will retry" and sits
/// there until the owner also types "try again" (mxp-presales, 2026-11-25).
pub fn granted_text(capability: &str, resource: &str) -> String {
    let what = if resource.trim().is_empty() { String::new() } else { format!(" for {resource}") };
    format!(
        "[amux] The owner granted you '{capability}'{what}. The call that was refused for it will work now: retry it and carry on with the task it was for."
    )
}

/// The capabilities a scope write touches: the `connectors` layer, or an env
/// write naming an `AMUX_CAP_*` key (an object write's keys, or a text
/// replace's `KEY=` lines).
pub fn caps_written(key: &str, value: &Value) -> Vec<&'static str> {
    if key == "connectors" {
        return vec!["connectors"];
    }
    if key != "env" {
        return vec![];
    }
    let keys: Vec<String> = match value {
        Value::Object(m) => m.keys().cloned().collect(),
        Value::String(t) => t
            .lines()
            .filter_map(|l| l.trim().trim_start_matches("export ").split_once('=').map(|(k, _)| k.trim().to_string()))
            .collect(),
        _ => vec![],
    };
    let mut out = Vec::new();
    for (k, cap) in [
        (FOLDERS_KEY, "folders"),
        (PUBLISH_KEY, "publish"),
        (MESSAGE_KEY, "message"),
        (crate::integrations::computer_mac::APPS_KEY, "mac_apps"),
        (crate::integrations::computer_mac::OUTSIDE_UNTIL_KEY, "mac_outside"),
    ] {
        if keys.iter().any(|x| x == k) && !out.contains(&cap) {
            out.push(cap);
        }
    }
    out
}

/// Clear the open asks of `caps` for each of `workers`.
pub fn clear_asks(home: &Path, workers: &[String], caps: &[&str]) {
    for w in workers {
        for c in caps {
            let was = clear_ask(home, w, c);
            // A grant answers the ask's card too, however it was written
            // (governance PR 12): the card and the env never disagree.
            let item = format!("{w}:{c}");
            // Only a grant that answers an open ask tells the worker: an
            // ordinary scope edit with nothing waiting on it stays quiet.
            let tell = was.map(|a| {
                let resource = a.get("resource").and_then(Value::as_str).unwrap_or("").to_string();
                (w.clone(), granted_text(c, &resource))
            });
            if let Ok(h) = tokio::runtime::Handle::try_current() {
                h.spawn(super::trace::carry(async move {
                    super::approval_cards::resolved("capability", &item, "approved", "a scope grant", None).await;
                    let Some((lane, text)) = tell else { return };
                    let Some(store) = STORE.get().cloned() else {
                        tracing::warn!(worker = %lane, measured = false, verdict = "capability_grant_untold",
                            "a capability was granted but the worker was not told: no store");
                        return;
                    };
                    match crate::api::session_verbs::steer_enqueue_store(&store, &lane, &text, "capability-grant", "").await {
                        Ok(id) => {
                            counters::bump("grant_told");
                            tracing::info!(worker = %lane, id = %id, verdict = "capability_grant_told",
                                "told the worker its refused capability was granted")
                        }
                        Err(why) => {
                            counters::bump("grant_untold");
                            tracing::warn!(worker = %lane, why, verdict = "capability_grant_untold",
                                "a capability was granted but the worker could not be told")
                        }
                    }
                }));
            }
        }
    }
    counters::bump("asks_cleared_by_grant");
}

pub fn refusal(lane: &str, capability: &str, resource: &str, hint: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": format!("{lane} does not have the '{capability}' capability for {resource}"),
            "code": "capability_refused",
            "capability": capability,
            "resource": resource,
            "grant": hint,
            "next": "the owner has been asked on the board (Needs you); wait for the grant, do not route around it",
        })),
    )
        .into_response()
}

fn receipt(lane: &str, capability: &str, resource: &str, effect: &str, hint: &str) {
    let Some(store) = STORE.get().cloned() else { return };
    let id = format!("pol_{}", ulid::Ulid::new().to_string().to_lowercase());
    let actor = format!("worker:{lane}");
    let action = format!("capability_{capability}");
    let resource = resource.to_string();
    let effect = effect.to_string();
    let rationale = json!({"capability": capability, "grant": hint}).to_string();
    let trace = super::trace::current();
    let (trace_id, span_id) = (trace.as_ref().map(|t| t.trace_id.clone()), trace.map(|t| t.span_id));
    let fut = async move {
        let res = store
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO _amux_policy_receipts
                     (id,actor,action,resource,trust,reversible,effect,rule_id,rationale,cost_microusd,created_at,trace_id,span_id)
                     VALUES(?1,?2,?3,?4,'untrusted',0,?5,'capabilities',?6,0,?7,?8,?9)",
                    rusqlite::params![id, actor, action, resource, effect, rationale,
                        chrono::Utc::now().to_rfc3339(), trace_id, span_id],
                )?;
                Ok(crate::db::WriteOutcome { applied: false, events: vec![] })
            })
            .await;
        if let Err(e) = res {
            counters::bump("receipt_failed");
            tracing::warn!(error = %e, measured = false, verdict = "capability_receipt_unwritten",
                "a capability decision was not recorded in the policy receipts");
        }
    };
    if let Ok(h) = tokio::runtime::Handle::try_current() {
        h.spawn(fut);
    }
}

/// THE OWNER'S OWN WORDS ARE A GRANT (owner, 2026-12-16: "the fact that u
/// couldn't open athena is evidence of a wider problem with amux i already
/// gave u explicit permission u shouldn't need me"). He wrote "open athena
/// intelligence app on my mac" to the worker; the gate still filed a card and
/// stopped. A message counts when the server stamped it as the owner's
/// (cmd_history.source_kind = 'owner', which no worker can set), it went to
/// this worker, it is at most a day old, and it names the resource as a word.
/// Returns that message (id, text).
pub fn owner_named(lane: &str, names: &[String], now_ms: i64) -> Option<(i64, String)> {
    let names: Vec<String> = names.iter().map(|n| n.trim().to_lowercase()).filter(|n| n.chars().count() >= 3).collect();
    if names.is_empty() {
        return None;
    }
    let store = STORE.get()?;
    let conn = store.read().ok()?;
    let mut st = conn
        .prepare("SELECT id, text FROM cmd_history WHERE session=?1 AND source_kind='owner' AND ts>?2 ORDER BY id DESC LIMIT 100")
        .ok()?;
    let rows = st
        .query_map(rusqlite::params![lane, now_ms - OWNER_WORDS_WINDOW_MS], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .ok()?;
    for (id, text) in rows.flatten() {
        if names.iter().any(|n| names_word(&text, n)) {
            return Some((id, text));
        }
    }
    None
}

/// How far back the owner's words count as a grant.
pub const OWNER_WORDS_WINDOW_MS: i64 = 24 * 3600 * 1000;

/// `name` in `text` as a whole word, case-insensitively ("athena" in "open
/// athena intelligence", not in "athenaeum").
pub fn names_word(text: &str, name: &str) -> bool {
    let t = text.to_lowercase();
    let n = name.to_lowercase();
    // An empty name matches nothing (and `find("")` would never advance).
    if n.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(i) = t[from..].find(&n) {
        let at = from + i;
        let before = t[..at].chars().next_back();
        let after = t[at + n.len()..].chars().next();
        let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
        if edge(before) && edge(after) {
            return true;
        }
        from = at + n.len();
    }
    false
}

/// One line of someone else's words for a card or a prompt: whitespace and
/// line breaks collapsed, cut at `max` characters.
pub fn quote_line(text: &str, max: usize) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        return one;
    }
    format!("{}…", one.chars().take(max).collect::<String>())
}

/// The one worker-layer setting that grants `capability` to `lane`, merged
/// with what the worker already has, or `None` when granting is not a single
/// setting (connectors: the Connectors scope). The card's Approve writes it.
pub fn grant_write(home: &Path, lane: &str, capability: &str, detail: &str) -> Option<Value> {
    let merged = |key: &str| {
        let mut have: Vec<String> = layers(home, lane, key)
            .into_iter()
            .filter(|l| l.layer == format!("worker {lane}"))
            .flat_map(|l| split_list(&l.value))
            .collect();
        for d in split_list(detail) {
            if !have.contains(&d) {
                have.push(d);
            }
        }
        have.join(",")
    };
    match capability {
        "folders" if !detail.trim().is_empty() => Some(json!({ FOLDERS_KEY: merged(FOLDERS_KEY) })),
        "message" if !detail.trim().is_empty() => Some(json!({ MESSAGE_KEY: merged(MESSAGE_KEY) })),
        "publish" => Some(json!({ PUBLISH_KEY: if detail == "internal" { "internal" } else { "public" } })),
        "mac_apps" if !detail.trim().is_empty() => {
            Some(json!({ crate::integrations::computer_mac::APPS_KEY: merged(crate::integrations::computer_mac::APPS_KEY) }))
        }
        // approval_cards.rs computes this again when the owner approves, so the
        // 30 minutes start then.
        "mac_outside" => Some(json!({
            crate::integrations::computer_mac::OUTSIDE_UNTIL_KEY:
                (chrono::Utc::now().timestamp() + crate::integrations::computer_mac::OUTSIDE_WINDOW_S).to_string()
        })),
        _ => None,
    }
}

fn file_card(home: &Path, lane: &str, capability: &str, resource: &str, hint: &str, grant: Option<Value>) {
    let f = asks_file(home);
    let key = ask_key(lane, capability);
    {
        let mut all: Map<String, Value> = std::fs::read_to_string(&f)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        if all.contains_key(&key) {
            counters::bump(&format!("{capability}.card_deduped"));
            return;
        }
        all.insert(key.clone(), json!({"worker": lane, "capability": capability, "resource": resource,
            "asked_at": crate::config::now_f64(), "card": null}));
        if crate::integrations::secure_store::write(&f, Value::Object(all).to_string().as_bytes()).is_err() {
            counters::bump("card_failed");
            return;
        }
    }
    let Some(store) = STORE.get().cloned() else {
        counters::bump("card_failed");
        return;
    };
    let new = crate::db::board_store::NewIssue {
        title: format!("Let {lane} use '{capability}' for {}", resource.chars().take(100).collect::<String>()),
        desc: format!(
            "{lane} was refused outside its capabilities (governance: AMUX_CAPABILITIES=enforce).\n\n\
             Capability: {capability}\nResource: {resource}\n\nTo grant it: {hint}.\n\
             To keep the refusal, move this card to discarded. GET /api/workers/{lane}/capabilities shows what it has now."
        ),
        status: "needsyou".into(),
        session: None,
        item_type: "decision".into(),
        creator: "capabilities".into(),
        owner_type: "human".into(),
        due: None,
        due_time: None,
        reviewer: None,
        shepherd: None,
        gate: vec![],
        depends_on: vec![],
        tags: vec!["capability".into(), format!("capability:{capability}")],
        ask_type: Some("access".into()),
        next_action: None,
        acceptance_criteria: None,
        ask_question: Some(format!("Should {lane} get the '{capability}' capability for {}?",
            resource.chars().take(120).collect::<String>())),
        ask_unblocks: Some(format!("Granting it lets {lane} continue the work that was refused.")),
        ask_actor: Some(crate::api::turn_end::owner_name()),
        source: Some("capabilities".into()),
        requested_by: Some(lane.to_string()),
        callback_session: None,
        callback_prompt: None,
    };
    let home = home.to_path_buf();
    let capability = capability.to_string();
    let lane = lane.to_string();
    let (link_lane, link_cap) = (lane.clone(), capability.clone());
    let link_meta = json!({"grant": grant, "hint": hint, "resource": resource});
    let fut = async move {
        let made = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let made_w = made.clone();
        let now = crate::config::now_f64() as i64;
        let wrote = store
            .write_async(move |conn| {
                let row = crate::db::board_store::create_issue(conn, &new, now)?;
                // Governance PR 12: the card is this ask's approval card.
                super::approval_cards::link_in(conn, "capability", &format!("{link_lane}:{link_cap}"), &row.id,
                    &link_lane, &link_meta, now as f64)?;
                if let Ok(mut m) = made_w.lock() {
                    *m = Some(row.id.clone());
                }
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![crate::db::PendingEvent {
                        entity_type: amux_core::revision::EntityType::Task,
                        entity_id: row.id.clone(),
                        mutation: amux_core::revision::MutationKind::Created,
                        payload: Some(json!({"id": row.id, "source": "capabilities"})),
                    }],
                })
            })
            .await;
        let card = made.lock().ok().and_then(|m| m.clone());
        match (&wrote, &card) {
            (Ok(_), Some(id)) => {
                counters::bump(&format!("{capability}.card_filed"));
                let f = asks_file(&home);
                let mut all: Map<String, Value> = std::fs::read_to_string(&f)
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_default();
                if let Some(Value::Object(row)) = all.get_mut(&ask_key(&lane, &capability)) {
                    row.insert("card".into(), json!(id));
                }
                if let Err(e) = crate::integrations::secure_store::write(&f, Value::Object(all).to_string().as_bytes()) {
                    tracing::warn!(error = %e, verdict = "capability_ask_unsaved", "the capability card id was not saved with its ask");
                }
                tracing::info!(worker = %lane, capability = %capability, card = %id, measured = true, n_considered = 1,
                    verdict = "capability_card_filed", "asked the owner to grant a capability");
            }
            _ => {
                counters::bump("card_failed");
                tracing::warn!(worker = %lane, capability = %capability, error = ?wrote.err(), measured = false,
                    verdict = "capability_card_unfiled", "a capability refusal could not file its card");
            }
        }
    };
    if let Ok(h) = tokio::runtime::Handle::try_current() {
        h.spawn(fut);
    }
}

// ── Who is asking ──────────────────────────────────────────────────────────

/// The worker a request acts as, when the worker itself is acting: its own
/// token, an unminted lane, or a bare claim (a name only narrows). A person or
/// an in-process job acting for a worker is not held to its folders.
pub fn acting_worker(home: &Path, headers: &HeaderMap) -> Option<String> {
    use super::connector_scope::{Principal, WorkerProof};
    match super::connector_scope::resolve(home, headers) {
        Principal::Worker { lane, proof } => match proof {
            WorkerProof::Human(_) | WorkerProof::Job(_) => None,
            _ => Some(lane),
        },
        _ => None,
    }
}

// ── The /api/fs gate ───────────────────────────────────────────────────────

fn qs_paths(query: &str) -> Vec<String> {
    super::fs::parse_qs(query)
        .into_iter()
        .filter(|(k, _)| matches!(k.as_str(), "path" | "dir"))
        .map(|(_, v)| v)
        .collect()
}

fn body_paths(body: &[u8]) -> Vec<String> {
    let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(body) else { return vec![] };
    ["path", "dest", "dest_dir", "src", "dir"]
        .iter()
        .filter_map(|k| m.get(*k).and_then(Value::as_str).map(String::from))
        .filter(|s| !s.trim().is_empty())
        .collect()
}

/// The paths a request body names, read the way the handlers read them: every
/// body as JSON whatever its Content-Type (the handlers parse JSON without
/// looking at the header, so a gate that read only `*json*` let a `text/plain`
/// move into another worker's folder through: land review, 2026-11-16), and a
/// multipart upload by its `dir` field.
fn body_target_paths(ct: &str, body: &[u8]) -> Vec<String> {
    // Both readings, always: a JSON body labelled multipart is still read as
    // JSON by the move handler (land review, round 2).
    let mut paths = body_paths(body);
    if ct.contains("multipart/form-data") {
        paths.extend(super::fs::multipart_dir(ct, body));
    }
    paths
}

/// Who `/api/fs` and `view` hold to a lane (mixpeek-security, sweep unit 57).
/// A bare claim (a header naming a lane with no valid token) once counted as
/// that lane, so a worker could name another and get "the worker's own
/// folder". Only a token-proven lane owns a folder.
#[derive(Debug, PartialEq, Eq)]
pub enum FsActor {
    /// A person, or an in-process job acting for a worker: not held to folders.
    Exempt,
    /// A worker that proved its lane with its own token.
    Proven(String),
    /// A worker call with no proven lane: owns no folder.
    Unproven(Option<String>),
}

pub fn fs_actor(home: &Path, headers: &HeaderMap) -> FsActor {
    use super::connector_scope::{Principal, WorkerProof};
    match super::connector_scope::resolve(home, headers) {
        Principal::Human(_) => FsActor::Exempt,
        Principal::Worker { proof: WorkerProof::Human(_) | WorkerProof::Job(_), .. } => FsActor::Exempt,
        Principal::Worker { lane, proof: WorkerProof::Token } if valid_lane(&lane) => FsActor::Proven(lane),
        Principal::Worker { lane, .. } => FsActor::Unproven(Some(lane)),
        Principal::Anonymous => FsActor::Unproven(None),
    }
}

/// A caller that owns no folder, at `path`: any worker's folder is a boundary.
fn unproven_decision(home: &Path, path: &Path) -> FolderDecision {
    let target = normalize(path);
    let folders = worker_folders(home);
    match folders.iter().filter(|(_, d)| target.starts_with(d)).max_by_key(|(_, d)| d.components().count()) {
        Some((owner, owner_dir)) => FolderDecision::Boundary { owner: owner.clone(), owner_dir: owner_dir.clone() },
        None => FolderDecision::Allowed("outside every worker's folder".into()),
    }
}

/// Middleware on `/api/fs/*`: a worker touching another worker's folder.
pub async fn fs_gate(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let home = crate::config::amux_home();
    let actor = fs_actor(&home, req.headers());
    if actor == FsActor::Exempt {
        return next.run(req).await;
    }
    let query = req.uri().query().unwrap_or("").to_string();
    let mut paths = qs_paths(&query);
    let ct = req
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let has_body = !matches!(*req.method(), axum::http::Method::GET | axum::http::Method::HEAD);
    let req = if has_body {
        let (parts, body) = req.into_parts();
        // An upload is read whole by its handler too; anything else keeps the
        // 8 MB bound the JSON path always had.
        let limit = if ct.contains("multipart/form-data") { usize::MAX } else { 8 << 20 };
        let bytes = match axum::body::to_bytes(body, limit).await {
            Ok(b) => b,
            Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error": "body too large"}))).into_response(),
        };
        paths.extend(body_target_paths(&ct, &bytes));
        axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes))
    } else {
        req
    };
    let hd = user_home();
    let mut crossed = false;
    for raw in &paths {
        let p = expand(&hd, raw);
        let decision = match &actor {
            FsActor::Proven(lane) => folder_decision(&home, lane, &p),
            _ => unproven_decision(&home, &p),
        };
        if let FolderDecision::Boundary { owner, owner_dir } = decision {
            crossed = true;
            let resource = format!("folder {} ({owner}'s)", owner_dir.display());
            let detail = owner_dir.to_string_lossy().into_owned();
            let refused = match &actor {
                FsActor::Proven(lane) => cross(&home, lane, "folders", &resource, &detail),
                // No lane to file a card for or grant to: count it, and refuse
                // in enforce mode.
                FsActor::Unproven(claim) => {
                    let who = claim.as_deref().unwrap_or("no lane");
                    match verdict_for(mode()) {
                        Verdict::Allow => None,
                        Verdict::WouldRefuse => {
                            counters::bump("folders.unproven_would_refuse");
                            tracing::warn!(claimed = who, resource = %resource, measured = true, n_considered = 1,
                                verdict = "capability_unproven_lane_would_refuse", "a worker call with no proven lane reached a worker's folder (report mode: allowed)");
                            None
                        }
                        Verdict::Refuse => {
                            counters::bump("folders.unproven_refused");
                            tracing::warn!(claimed = who, resource = %resource, measured = true, n_considered = 1,
                                verdict = "capability_unproven_lane_refused", "a worker call with no proven lane was refused at a worker's folder");
                            Some(refusal(who, "folders", &resource, "Send your worker token (amux sets it in your environment); a lane name alone owns no folder."))
                        }
                    }
                }
                FsActor::Exempt => None,
            };
            if let Some(resp) = refused {
                return resp;
            }
        }
    }
    if !crossed && !paths.is_empty() {
        counters::bump("folders.allowed");
    }
    next.run(req).await
}

// ── Route and diagnostic ───────────────────────────────────────────────────

/// `GET /api/workers/{name}/capabilities`: a person sees any worker; a worker
/// sees only itself.
pub async fn view(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    let home = crate::config::amux_home();
    if !valid_lane(&name) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "a worker name is letters, digits, _ and -", "code": "capability_view_bad_name"}))).into_response();
    }
    let human = super::human_proof::proven(&headers).is_some();
    let me = match fs_actor(&home, &headers) {
        FsActor::Proven(l) => Some(l),
        _ => None,
    };
    if !human && me.as_deref() != Some(name.as_str()) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "a worker may read only its own capabilities", "code": "capability_view_refused"})),
        )
            .into_response();
    }
    if !home.join("sessions").join(format!("{name}.env")).exists() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": format!("no worker named {name}")}))).into_response();
    }
    let conn = state.store.read().ok();
    Json(for_worker(&home, conn.as_deref(), &name)).into_response()
}

/// The A5 diagnostic, served in `GET /api/contract/counters` as `capabilities`.
pub fn report() -> Value {
    let c = counters::snapshot();
    let n: u64 = c.values().sum();
    json!({
        "mode": mode().as_str(),
        "measured": true,
        "n_considered": n,
        "counts": c,
        "store_installed": STORE.get().is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner's words name an app as a whole word, any case (owner,
    /// 2026-12-16: "open athena intelligence app on my mac").
    #[test]
    fn owner_words_name_a_resource_as_a_whole_word() {
        assert!(names_word("ok can you open athena intelligence app on my mac", "Athena"));
        assert!(names_word("Use Athena.", "athena"));
        assert!(names_word("use the desktop app (athena)", "athena"));
        assert!(!names_word("the athenaeum is closed", "athena"), "part of a longer word is not a name");
        assert!(!names_word("no app named here", "athena"));
        assert!(!names_word("hello", ""), "an empty name matches nothing and returns");
    }

    /// mixpeek-security, sweep unit 57: only `^[A-Za-z0-9_-]{1,64}$` becomes a path.
    #[test]
    fn a_lane_name_that_could_leave_sessions_is_refused() {
        for bad in ["../x", "..", "a/b", "a.b", "", "x%2F", &"a".repeat(65)] {
            assert!(!valid_lane(bad), "{bad}");
        }
        for ok in ["amux", "mxp-tube_science-2", &"a".repeat(64)] {
            assert!(valid_lane(ok), "{ok}");
        }
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("x.env"), "AMUX_CAP_FOLDERS=*\n").unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        assert!(layers(home.path(), "../x", FOLDERS_KEY).is_empty(), "a traversing name reads nothing");
    }

    /// mixpeek-security, sweep unit 57: an owner message that only MENTIONS
    /// a folder ("do not touch fabrikam") wrote a permanent grant in enforce
    /// mode. Now it writes nothing; a Mac app he named is allowed once.
    #[test]
    fn a_mention_writes_no_grant_and_a_named_app_is_allowed_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("cap.db")).unwrap();
        crate::test_tempdirs::keep(dir);
        install_store(std::sync::Arc::new(store));
        let lane = "lane-mention-57";
        let now = chrono::Utc::now().timestamp_millis();
        STORE.get().unwrap().write(move |c| {
            if !c.prepare("SELECT 1 FROM pragma_table_info('cmd_history') WHERE name='source_kind'")?.exists([])? {
                c.execute("ALTER TABLE cmd_history ADD COLUMN source_kind TEXT", [])?;
            }
            c.execute("INSERT INTO cmd_history (text, session, ts, source_kind) VALUES ('do not touch fabrikam or athena', ?1, ?2, 'owner')",
                rusqlite::params![lane, now])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let home = tempfile::tempdir().unwrap();
        worker(home.path(), lane, &home.path().join("w"), "", "");
        let env = home.path().join("sessions").join(format!("{lane}.env"));
        let before = std::fs::read_to_string(&env).unwrap();
        let r = cross_with(home.path(), lane, "folders", "folder /x/fabrikam (b's)", "/x/fabrikam", Mode::Enforce);
        assert!(r.is_some(), "a mention does not open another worker's folder");
        assert!(cross_with(home.path(), lane, "mac_apps", "app athena", "athena", Mode::Enforce).is_none(), "a named app, this once");
        assert_eq!(std::fs::read_to_string(&env).unwrap(), before, "nothing was granted");
    }

    /// Someone else's words on a card are one line, capped.
    #[test]
    fn a_quote_is_one_line_and_capped() {
        assert_eq!(quote_line("do not\n\ntouch   fabrikam\r\n", 100), "do not touch fabrikam");
        let long = quote_line(&"x".repeat(600), 500);
        assert_eq!(long.chars().count(), 501);
        assert!(long.ends_with('…'));
    }

    fn worker(home: &Path, name: &str, dir: &Path, tags: &str, extra: &str) {
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            home.join("sessions").join(format!("{name}.env")),
            format!("CC_DIR={}\nCC_TAGS={tags}\n{extra}", dir.display()),
        )
        .unwrap();
    }

    fn fleet() -> (tempfile::TempDir, tempfile::TempDir) {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        worker(home.path(), "contoso", &r.join("customers/contoso"), "customers", "");
        worker(home.path(), "fabrikam", &r.join("customers/fabrikam"), "customers", "");
        worker(home.path(), "helper", r, "amux", "");
        (home, root)
    }

    #[test]
    fn a_worker_keeps_its_own_folder_and_shared_ground() {
        let (home, root) = fleet();
        let r = root.path();
        assert_eq!(
            folder_decision(home.path(), "contoso", &r.join("customers/contoso/data/x.csv")),
            FolderDecision::Allowed("the worker's own folder".into())
        );
        assert!(matches!(folder_decision(home.path(), "contoso", &r.join("notes.md")), FolderDecision::Allowed(_)),
            "the helper's root folder contains contoso's own: shared ground");
        assert!(matches!(folder_decision(home.path(), "contoso", Path::new("/usr/share")), FolderDecision::Allowed(_)));
    }

    #[test]
    fn another_customers_folder_is_a_boundary_even_through_dot_dot() {
        let (home, root) = fleet();
        let r = root.path();
        let via = r.join("customers/contoso/../fabrikam/lead.md");
        match folder_decision(home.path(), "contoso", &via) {
            FolderDecision::Boundary { owner, .. } => assert_eq!(owner, "fabrikam"),
            other => panic!("expected the fabrikam boundary, got {other:?}"),
        }
        // A worker whose folder holds everything still meets the deeper owner.
        assert!(matches!(folder_decision(home.path(), "helper", &r.join("customers/fabrikam")),
            FolderDecision::Boundary { .. }));
    }

    #[test]
    fn a_grant_on_any_layer_opens_the_folder() {
        let (home, root) = fleet();
        let r = root.path();
        std::fs::create_dir_all(home.path().join("env")).unwrap();
        std::fs::write(home.path().join("env/customers.env"),
            format!("{FOLDERS_KEY}={}\n", r.join("customers/fabrikam").display())).unwrap();
        match folder_decision(home.path(), "contoso", &r.join("customers/fabrikam/lead.md")) {
            FolderDecision::Allowed(why) => assert!(why.contains("group customers"), "{why}"),
            other => panic!("expected a grant, got {other:?}"),
        }
    }

    #[test]
    fn the_gate_reads_a_body_the_way_the_handlers_do() {
        let move_body = br#"{"path":"/own/x","dest":"/other/x"}"#;
        for ct in ["application/json", "text/plain", "", "multipart/form-data; boundary=x"] {
            assert_eq!(body_target_paths(ct, move_body), vec!["/own/x", "/other/x"],
                "a move labelled {ct:?} still names its destination");
        }
        let b = "----b";
        let upload = format!("--{b}\r\nContent-Disposition: form-data; name=\"dir\"\r\n\r\n/other/inbox\r\n--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\r\nhi\r\n--{b}--\r\n");
        assert_eq!(body_target_paths(&format!("multipart/form-data; boundary={b}"), upload.as_bytes()),
            vec!["/other/inbox"], "an upload is checked against the folder it writes into");
    }

    #[test]
    fn enforce_refuses_report_allows_off_skips() {
        let home = tempfile::tempdir().unwrap();
        assert!(cross_with(home.path(), "w", "folders", "x", "/x", Mode::Report).is_none());
        assert!(cross_with(home.path(), "w", "folders", "x", "/x", Mode::Off).is_none());
        let r = cross_with(home.path(), "w", "folders", "x", "/x", Mode::Enforce).expect("enforce refuses");
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn one_ask_per_worker_and_capability_until_cleared() {
        let home = tempfile::tempdir().unwrap();
        file_card(home.path(), "w", "folders", "a", "h", None);
        file_card(home.path(), "w", "folders", "b", "h", None);
        let all: Map<String, Value> =
            serde_json::from_str(&std::fs::read_to_string(asks_file(home.path())).unwrap()).unwrap();
        assert_eq!(all.len(), 1, "a second crossing of the same capability files no second ask");
        assert_eq!(all[&ask_key("w", "folders")]["resource"], "a",
            "the first ask stands: a second crossing neither re-asks nor rewrites it");
        clear_ask(home.path(), "w", "folders");
        let all: Map<String, Value> =
            serde_json::from_str(&std::fs::read_to_string(asks_file(home.path())).unwrap()).unwrap();
        assert!(all.is_empty());
    }

    #[test]
    fn an_owner_grant_through_the_scope_api_reopens_the_ask() {
        let home = tempfile::tempdir().unwrap();
        file_card(home.path(), "w", "folders", "a", "h", None);
        file_card(home.path(), "w", "publish", "a", "h", None);
        assert_eq!(caps_written("env", &json!({FOLDERS_KEY: "/x"})), vec!["folders"]);
        assert_eq!(caps_written("env", &json!("CC_MODEL=x\nAMUX_CAP_PUBLISH=none\n")), vec!["publish"]);
        assert_eq!(caps_written("connectors", &json!({})), vec!["connectors"]);
        assert!(caps_written("env", &json!({"CC_MODEL": "x"})).is_empty());
        clear_asks(home.path(), &["w".to_string()], &caps_written("env", &json!({FOLDERS_KEY: "/x"})));
        let all: Map<String, Value> =
            serde_json::from_str(&std::fs::read_to_string(asks_file(home.path())).unwrap()).unwrap();
        assert_eq!(all.len(), 1, "the folders ask is cleared, the publish ask stays");
        assert!(all.contains_key(&ask_key("w", "publish")));
    }

    #[test]
    fn a_grant_tells_the_worker_only_when_it_answers_an_open_ask() {
        let home = tempfile::tempdir().unwrap();
        file_card(home.path(), "w", "mac_apps", "Slack (com.tinyspeck.slackmacgap)", "h", None);
        let was = clear_ask(home.path(), "w", "mac_apps").expect("the open ask is returned");
        assert_eq!(was["resource"], "Slack (com.tinyspeck.slackmacgap)");
        assert!(clear_ask(home.path(), "w", "mac_apps").is_none(), "nothing open, nothing to tell");
        let t = granted_text("mac_apps", "Slack (com.tinyspeck.slackmacgap)");
        assert!(t.contains("'mac_apps' for Slack") && t.contains("retry"), "{t}");
    }

    #[test]
    fn publish_and_message_levels() {
        let (home, _root) = fleet();
        assert_eq!(publish_level(home.path(), "contoso").0, "public");
        assert!(publish_allows("internal", "internal") && !publish_allows("internal", "app"));
        assert!(!publish_allows("none", "internal"));
        let env = home.path().join("sessions/contoso.env");
        let mut t = std::fs::read_to_string(&env).unwrap();
        t.push_str(&format!("{PUBLISH_KEY}=internal\n{MESSAGE_KEY}=group:ops,helper\n"));
        std::fs::write(&env, t).unwrap();
        assert_eq!(publish_level(home.path(), "contoso"), ("internal".into(), "worker contoso".into()));
        let ops: BTreeSet<String> = ["ops".to_string()].into();
        assert!(message_granted(home.path(), "contoso", "x", &ops).is_some());
        assert!(message_granted(home.path(), "contoso", "helper", &BTreeSet::new()).is_some());
        assert!(message_granted(home.path(), "contoso", "fabrikam", &BTreeSet::new()).is_none());
    }

    #[test]
    fn capability_keys_are_owner_only() {
        assert!(super::super::scope::is_owner_only_env_key_pub("AMUX_CAP_FOLDERS"));
        assert!(super::super::scope::is_owner_only_env_key_pub("AMUX_CAP_MESSAGE"));
    }
}

// Independent security tests (AppSec, sec57), written from the findings and
// the pre-fix code only. Append at the end of
// crates/amux-server/src/api/capabilities.rs.
#[cfg(test)]
mod indep_sec57 {
    use super::*;
    use std::sync::{Arc, OnceLock as Once};
    use tower::ServiceExt;

    const OWNER_PROOF: &str = "x-amux-internal-owner-proof";
    const TOKEN: &str = super::super::worker_identity::TOKEN_HEADER;
    const CANARY: &str = "/indep57-canary-outside-sessions";

    // ── fixtures ────────────────────────────────────────────────────────────

    fn worker(home: &Path, name: &str, dir: &Path, extra: &str) {
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            home.join("sessions").join(format!("{name}.env")),
            format!("CC_DIR={}\nCC_TAGS=\n{extra}", dir.display()),
        )
        .unwrap();
    }

    /// contoso and fabrikam, each with its own customer folder, and no worker
    /// whose folder contains both (so nothing is shared ground).
    fn fleet() -> (tempfile::TempDir, tempfile::TempDir) {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        worker(home.path(), "contoso", &root.path().join("customers/contoso"), "");
        worker(home.path(), "fabrikam", &root.path().join("customers/fabrikam"), "");
        (home, root)
    }

    fn unique(prefix: &str) -> String {
        format!("{prefix}-{}", ulid::Ulid::new().to_string().to_lowercase())
    }

    /// The store `owner_named` reads. STORE is a process-wide OnceLock, so the
    /// first install wins: seed whatever store is installed, and keep ours
    /// alive for the whole run.
    fn shared_store() -> crate::db::SharedStore {
        static S: Once<crate::db::SharedStore> = Once::new();
        S.get_or_init(|| {
            let d = tempfile::tempdir().unwrap();
            let s = Arc::new(crate::db::Store::open(&d.path().join("indep57.db")).unwrap());
            std::mem::forget(d);
            install_store(s.clone());
            STORE.get().cloned().expect("a store is installed")
        })
        .clone()
    }

    /// A message the server stamped as the owner's, sent to `lane` just now.
    fn seed_owner_msg(lane: &str, text: &str) {
        let s = shared_store();
        let (l, t) = (lane.to_string(), text.to_string());
        let now = chrono::Utc::now().timestamp_millis();
        s.write(move |conn| {
            // The column the live server adds outside Store::open (owner_named
            // reads it); a fixture store may not have it yet.
            let _ = conn.execute("ALTER TABLE cmd_history ADD COLUMN source_kind TEXT DEFAULT 'worker'", []);
            conn.execute(
                "INSERT INTO cmd_history (ts, session, type, text, source_kind) VALUES (?1, ?2, 'user', ?3, 'owner')",
                rusqlite::params![now, l, t],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .unwrap();
        let (l2, t2) = (lane.to_string(), text.to_string());
        let n: i64 = s
            .read()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM cmd_history WHERE session=?1 AND text=?2 AND source_kind='owner'",
                rusqlite::params![l2, t2],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "fixture: the owner message is stored");
    }

    /// Every file under `dir` whose text holds an AMUX_CAP_ key.
    fn files_with_cap_keys(dir: &Path) -> Vec<PathBuf> {
        let mut out = vec![];
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if std::fs::read(&p).map(|b| String::from_utf8_lossy(&b).contains("AMUX_CAP_")).unwrap_or(false) {
                    out.push(p);
                }
            }
        }
        out.sort();
        out
    }

    /// Process env for one test, restored on drop. Take it AFTER the home
    /// guard, which holds the lock that serializes env-mutating tests.
    struct EnvSet(Vec<(&'static str, Option<String>)>);
    impl EnvSet {
        fn set(pairs: &[(&'static str, &str)]) -> EnvSet {
            let mut prev = vec![];
            for (k, v) in pairs {
                prev.push((*k, std::env::var(k).ok()));
                std::env::set_var(k, v);
            }
            EnvSet(prev)
        }
    }
    impl Drop for EnvSet {
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    fn enforce_env() -> EnvSet {
        EnvSet::set(&[(MODE_ENV, "enforce"), (super::super::worker_identity::MODE_ENV, "report")])
    }

    fn test_state(dir: &Path) -> super::super::AppState {
        super::super::AppState {
            store: Arc::new(crate::db::Store::open(&dir.join("state.db")).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    async fn fs_call(method: &str, path_arg: &Path, headers: &[(&str, &str)]) -> StatusCode {
        let app = axum::Router::new()
            .route("/api/fs/read", axum::routing::get(|| async { "ok" }))
            .route("/api/fs/write", axum::routing::post(|| async { "ok" }))
            .layer(axum::middleware::from_fn(fs_gate));
        let p = path_arg.to_string_lossy().to_string();
        let (uri, body) = if method == "GET" {
            (format!("/api/fs/read?path={}", p.replace(' ', "%20")), axum::body::Body::empty())
        } else {
            ("/api/fs/write".to_string(), axum::body::Body::from(json!({"path": p, "content": "x"}).to_string()))
        };
        let mut b = axum::http::Request::builder().method(method).uri(uri).header("content-type", "application/json");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        app.oneshot(b.body(body).unwrap()).await.unwrap().status()
    }

    async fn view_call(state: &super::super::AppState, raw_name: &str, headers: &[(&str, &str)]) -> (StatusCode, String) {
        let app = axum::Router::new()
            .route("/api/workers/{name}/capabilities", axum::routing::get(view))
            .with_state(state.clone());
        let mut b = axum::http::Request::builder().method("GET").uri(format!("/api/workers/{raw_name}/capabilities"));
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let r = app.oneshot(b.body(axum::body::Body::empty()).unwrap()).await.unwrap();
        let status = r.status();
        let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    // ── 1. the owner's words: a mention is not a grant ────────────────────────

    /// EXPLOIT: the owner wrote "do not touch fabrikam" to lane L. In enforce
    /// mode a crossing into fabrikam's folder must stay refused, nothing may
    /// write an AMUX_CAP_* key anywhere, and a later request must not pass.
    #[test]
    fn indep_owner_mention_of_a_folder_name_writes_no_grant() {
        let (home, root) = fleet();
        let lane = unique("indep57l");
        worker(home.path(), &lane, &root.path().join(format!("work/{lane}")), "");
        seed_owner_msg(&lane, "do not touch fabrikam");

        let env = home.path().join(format!("sessions/{lane}.env"));
        let before = std::fs::read_to_string(&env).unwrap();
        let cap_before = files_with_cap_keys(home.path());
        assert!(cap_before.is_empty(), "fixture: no AMUX_CAP_ key anywhere yet: {cap_before:?}");

        let fab = normalize(&root.path().join("customers/fabrikam"));
        let target = fab.join("lead.md");
        assert!(matches!(folder_decision(home.path(), &lane, &target), FolderDecision::Boundary { .. }));

        let resource = format!("folder {} (fabrikam's)", fab.display());
        let detail = fab.to_string_lossy().into_owned();
        let r = cross_with(home.path(), &lane, "folders", &resource, &detail, Mode::Enforce);
        assert_eq!(
            r.map(|r| r.status()),
            Some(StatusCode::FORBIDDEN),
            "a mention of the folder's name in an owner message is not a grant"
        );

        let after = std::fs::read_to_string(&env).unwrap();
        assert_eq!(before, after, "the lane's env file is unchanged");
        assert!(!after.contains("AMUX_CAP_"), "{after}");
        assert_eq!(files_with_cap_keys(home.path()), Vec::<PathBuf>::new(), "no AMUX_CAP_ key written to any file");

        // A later, separate request is still refused.
        assert!(matches!(folder_decision(home.path(), &lane, &target), FolderDecision::Boundary { .. }),
            "a later request into fabrikam's folder is not admitted");
        let again = cross_with(home.path(), &lane, "folders", &resource, &detail, Mode::Enforce);
        assert_eq!(again.map(|r| r.status()), Some(StatusCode::FORBIDDEN));
    }

    /// EXPLOIT, through the shipped gate: the same mention, then a token-proven
    /// L reads a file in fabrikam's folder twice. Both are refused and L's env
    /// file is byte-identical afterwards.
    #[tokio::test]
    async fn indep_owner_mention_does_not_open_the_fs_gate() {
        let (home, root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let lane = unique("indep57g");
        worker(home.path(), &lane, &root.path().join(format!("work/{lane}")), "");
        seed_owner_msg(&lane, "please do not touch fabrikam this week");
        let tok = super::super::worker_identity::mint(home.path(), &lane).expect("token minted");
        let env = home.path().join(format!("sessions/{lane}.env"));
        let before = std::fs::read_to_string(&env).unwrap();
        let target = root.path().join("customers/fabrikam/lead.md");
        let h = [("x-amux-session", lane.as_str()), (TOKEN, tok.as_str())];
        assert_eq!(fs_call("GET", &target, &h).await, StatusCode::FORBIDDEN, "first request refused");
        assert_eq!(std::fs::read_to_string(&env).unwrap(), before, "no grant written by the first request");
        assert_eq!(fs_call("GET", &target, &h).await, StatusCode::FORBIDDEN, "a later request is refused too");
        assert!(files_with_cap_keys(home.path()).is_empty());
    }

    /// CONTROL: an explicit grant already in L's own layer, written as the
    /// owner writes it, still allows the request.
    #[tokio::test]
    async fn indep_explicit_worker_layer_grant_still_allows() {
        let (home, root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let lane = unique("indep57c");
        let fab = root.path().join("customers/fabrikam");
        worker(home.path(), &lane, &root.path().join(format!("work/{lane}")), &format!("{FOLDERS_KEY}={}\n", fab.display()));
        let target = fab.join("lead.md");
        match folder_decision(home.path(), &lane, &target) {
            FolderDecision::Allowed(why) => assert!(why.contains(FOLDERS_KEY), "{why}"),
            other => panic!("expected the grant to allow, got {other:?}"),
        }
        let tok = super::super::worker_identity::mint(home.path(), &lane).expect("token minted");
        let h = [("x-amux-session", lane.as_str()), (TOKEN, tok.as_str())];
        assert_eq!(fs_call("GET", &target, &h).await, StatusCode::OK);
        assert_eq!(fs_call("POST", &target, &h).await, StatusCode::OK);
    }

    // ── 2. a bare lane claim is not that lane ─────────────────────────────────

    /// EXPLOIT: fabrikam has a minted token. A request naming fabrikam with no
    /// token is not fabrikam, so its folder is not "the worker's own".
    #[tokio::test]
    async fn indep_bare_claim_of_a_minted_lane_is_refused_in_its_folder() {
        let (home, root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        super::super::worker_identity::mint(home.path(), "fabrikam").expect("token minted");
        let target = root.path().join("customers/fabrikam/lead.md");
        for hdr in ["x-amux-session", "x-amux-worker"] {
            assert_eq!(fs_call("GET", &target, &[(hdr, "fabrikam")]).await, StatusCode::FORBIDDEN, "read via {hdr}");
            assert_eq!(fs_call("POST", &target, &[(hdr, "fabrikam")]).await, StatusCode::FORBIDDEN, "write via {hdr}");
            assert_eq!(
                fs_call("GET", &target, &[(hdr, "fabrikam"), (TOKEN, "forged")]).await,
                StatusCode::FORBIDDEN,
                "a wrong token is a bare claim too ({hdr})"
            );
        }
    }

    /// EXPLOIT: a lane that never relaunched has no minted token, so its name
    /// alone proves nothing either.
    #[tokio::test]
    async fn indep_bare_claim_of_an_unminted_lane_is_refused_in_its_folder() {
        let (home, root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let target = root.path().join("customers/fabrikam/lead.md");
        assert_eq!(fs_call("GET", &target, &[("x-amux-session", "fabrikam")]).await, StatusCode::FORBIDDEN);
        assert_eq!(fs_call("POST", &target, &[("x-amux-session", "fabrikam")]).await, StatusCode::FORBIDDEN);
    }

    /// EXPLOIT: a request with no lane and no proof is not admitted into a
    /// worker's folder as if it were that worker.
    #[tokio::test]
    async fn indep_no_lane_is_not_admitted_into_a_workers_folder() {
        let (home, root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let target = root.path().join("customers/fabrikam/lead.md");
        assert_eq!(fs_call("GET", &target, &[]).await, StatusCode::FORBIDDEN, "anonymous read");
        assert_eq!(fs_call("POST", &target, &[]).await, StatusCode::FORBIDDEN, "anonymous write");
        // And the resolver never calls an empty lane's target its own.
        assert!(!matches!(folder_decision(home.path(), "", &target),
            FolderDecision::Allowed(ref why) if why.contains("own folder")));
    }

    /// CONTROL: a token-proven lane reaches its own folder; a proven owner
    /// (alone, or acting for a lane) passes as today; and a token-proven
    /// contoso is still refused in fabrikam's folder.
    #[tokio::test]
    async fn indep_proven_lane_and_owner_keep_their_access() {
        let (home, root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let fab_tok = super::super::worker_identity::mint(home.path(), "fabrikam").expect("token minted");
        let con_tok = super::super::worker_identity::mint(home.path(), "contoso").expect("token minted");
        let target = root.path().join("customers/fabrikam/lead.md");
        let own = [("x-amux-session", "fabrikam"), (TOKEN, fab_tok.as_str())];
        assert_eq!(fs_call("GET", &target, &own).await, StatusCode::OK);
        assert_eq!(fs_call("POST", &target, &own).await, StatusCode::OK);
        assert_eq!(fs_call("GET", &target, &[(OWNER_PROOF, "1")]).await, StatusCode::OK, "the owner");
        assert_eq!(fs_call("POST", &target, &[(OWNER_PROOF, "1")]).await, StatusCode::OK, "the owner writes");
        assert_eq!(
            fs_call("GET", &target, &[(OWNER_PROOF, "1"), ("x-amux-session", "contoso")]).await,
            StatusCode::OK,
            "the owner acting for a worker"
        );
        let other = [("x-amux-session", "contoso"), (TOKEN, con_tok.as_str())];
        assert_eq!(fs_call("GET", &target, &other).await, StatusCode::FORBIDDEN, "the customer boundary holds");
        // Unowned ground stays open to a proven lane.
        let open = tempfile::tempdir().unwrap();
        assert_eq!(fs_call("GET", &open.path().join("x.txt"), &other).await, StatusCode::OK);
    }

    /// EXPLOIT: a bare claim of fabrikam does not get fabrikam's own view.
    #[tokio::test]
    async fn indep_bare_claim_does_not_get_the_own_capabilities_view() {
        let (home, _root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let sd = tempfile::tempdir().unwrap();
        let state = test_state(sd.path());
        super::super::worker_identity::mint(home.path(), "fabrikam").expect("token minted");
        let (s, body) = view_call(&state, "fabrikam", &[("x-amux-session", "fabrikam")]).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
        let (s, body) = view_call(&state, "fabrikam", &[("x-amux-worker", "fabrikam"), (TOKEN, "forged")]).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    }

    /// CONTROL: a token-proven lane sees itself, a proven owner sees anyone,
    /// and a proven lane does not see another.
    #[tokio::test]
    async fn indep_capabilities_view_for_proven_callers() {
        let (home, _root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let sd = tempfile::tempdir().unwrap();
        let state = test_state(sd.path());
        let tok = super::super::worker_identity::mint(home.path(), "fabrikam").expect("token minted");
        let (s, body) = view_call(&state, "fabrikam", &[("x-amux-session", "fabrikam"), (TOKEN, tok.as_str())]).await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert!(body.contains("\"worker\":\"fabrikam\""), "{body}");
        let (s, body) = view_call(&state, "contoso", &[(OWNER_PROOF, "1")]).await;
        assert_eq!(s, StatusCode::OK, "{body}");
        let (s, _) = view_call(&state, "contoso", &[("x-amux-session", "fabrikam"), (TOKEN, tok.as_str())]).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }

    // ── 4. lane names joined into paths ───────────────────────────────────────

    /// A canary env file one level above sessions/, as `sessions/../x.env`
    /// would reach it.
    fn plant_canary(home: &Path, fab_dir: &Path) {
        std::fs::write(
            home.join("x.env"),
            format!("CC_DIR={CANARY}\n{FOLDERS_KEY}={}\n{PUBLISH_KEY}=internal\n{MESSAGE_KEY}=indep57-canary-target\n", fab_dir.display()),
        )
        .unwrap();
    }

    fn assert_no_canary(status: StatusCode, body: &str, what: &str) {
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
            "{what}: expected 400 or 404, got {status}: {body}"
        );
        assert!(!body.contains(CANARY) && !body.contains("indep57-canary-target"),
            "{what}: the canary outside sessions/ leaked: {body}");
    }

    /// EXPLOIT: GET /api/workers/..%2Fx/capabilities reads ~home/x.env.
    #[tokio::test]
    async fn indep_capabilities_view_refuses_a_traversing_lane_name() {
        let (home, root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let sd = tempfile::tempdir().unwrap();
        let state = test_state(sd.path());
        plant_canary(home.path(), &root.path().join("customers/fabrikam"));
        let (s, b) = view_call(&state, "..%2Fx", &[(OWNER_PROOF, "1")]).await;
        assert_no_canary(s, &b, "owner, ..%2Fx");
        let (s, b) = view_call(&state, "..%2Fx", &[("x-amux-session", "../x")]).await;
        assert!(s != StatusCode::OK, "a self-claim of ../x: {s} {b}");
        assert!(!b.contains(CANARY) && !b.contains("indep57-canary-target"), "{b}");
    }

    /// EXPLOIT: names with a backslash, `..`, or over 64 characters are not
    /// lanes, even when a file of that name exists in sessions/.
    #[tokio::test]
    async fn indep_capabilities_view_refuses_malformed_lane_names() {
        let (home, _root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let sd = tempfile::tempdir().unwrap();
        let state = test_state(sd.path());
        let long = "a".repeat(65);
        let canary_env = format!("CC_DIR={CANARY}\n{MESSAGE_KEY}=indep57-canary-target\n");
        for (file, raw) in [
            (long.clone(), long.clone()),
            ("x\\y".to_string(), "x%5Cy".to_string()),
            ("a..b".to_string(), "a..b".to_string()),
            ("..".to_string(), "%2E%2E".to_string()),
        ] {
            let _ = std::fs::write(home.path().join("sessions").join(format!("{file}.env")), &canary_env);
            let (s, b) = view_call(&state, &raw, &[(OWNER_PROOF, "1")]).await;
            assert_no_canary(s, &b, &format!("lane {raw:?}"));
        }
        // CONTROL: a 64-character name is still a lane.
        let ok = "b".repeat(64);
        worker(home.path(), &ok, &home.path().join("w64"), "");
        let (s, b) = view_call(&state, &ok, &[(OWNER_PROOF, "1")]).await;
        assert_eq!(s, StatusCode::OK, "{b}");
    }

    /// EXPLOIT: a lane claim of `../x` makes the gate read ~home/x.env as the
    /// lane's own layer, whose AMUX_CAP_FOLDERS then opens fabrikam's folder.
    #[tokio::test]
    async fn indep_traversing_lane_claim_reads_no_grant_outside_sessions() {
        let (home, root) = fleet();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let _e = enforce_env();
        let fab = root.path().join("customers/fabrikam");
        plant_canary(home.path(), &fab);
        let target = fab.join("lead.md");
        for lane in ["../x", "..\\x", "sessions/../../x"] {
            let s = fs_call("GET", &target, &[("x-amux-session", lane)]).await;
            assert!(s == StatusCode::FORBIDDEN || s == StatusCode::BAD_REQUEST, "lane {lane:?}: {s}");
            let s = fs_call("POST", &target, &[("x-amux-session", lane)]).await;
            assert!(s == StatusCode::FORBIDDEN || s == StatusCode::BAD_REQUEST, "lane {lane:?} write: {s}");
        }
    }
}
