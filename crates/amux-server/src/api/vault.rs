//! Vault: payment cards and other secrets that workers USE but never READ,
//! each with its own spending rules (Ethan 2026-09-24: "we should have a CC
//! capability ... have each vault item have rules. the rule for this is no
//! purchase over $100 without explicit approval").
//!
//! # Where it fits
//!
//! This is the credential broker's next step (APM-1/APM-2), built the way
//! APM-1 recommended: an extension of connectors, not a ninth primitive.
//! Connectors already give workers secret-blind access to OAuth accounts
//! (`connector_entitlement_check`, 6cb57b75). A card is the same idea for
//! checkout forms: the worker names the item, the amount and the merchant;
//! amux applies the item's rules and, if they pass, types the card into the
//! worker's amux browser page itself. The number never enters a prompt, a
//! transcript, a log or an API response.
//!
//! # The rules
//!
//! `max_usd_without_approval`: a charge above it mints a GRANT (the existing
//! owner-approval path, grants.rs). Only a request with no worker origin, which
//! is the dashboard, can approve it. Approval writes a single-use allowance for
//! exactly (worker, item, amount, merchant); the worker's retry consumes it.
//! A charge at or under the limit fills straight away. Every decision is
//! appended to `~/.amux/logs/vault-audit.jsonl` without secret values.
//!
//! # What this is, honestly
//!
//! Same caveat grants.rs states: an accident guardrail against a worker spending
//! more than it was allowed, not a boundary against a hostile process on this
//! machine. The store is a 0600 file in `~/.amux/vault/`, the same trust level
//! as `server.env`, where credential values already live. The amount is what the
//! worker DECLARES; the audit line records it so a mismatch with the actual
//! charge is findable. A card field inside a cross-origin payment iframe
//! (Stripe Elements, Braintree hosted fields) is filled by attaching to that
//! frame over CDP (`fill_with_frames`), only for frames served by a payment
//! provider (`PAYMENT_FRAME_HOSTS`, extended by AMUX_VAULT_PAYMENT_FRAME_HOSTS).
//! A field still unreached is reported back as `not_found`, never guessed at.

use crate::config::{amux_home, now_f64};
use axum::extract::Path as AxPath;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Secret fields a card item may hold. Everything else on an item is metadata.
/// No PIN: an online checkout never asks for one, and a PIN only unlocks
/// in-person and ATM use, so holding it would widen the blast radius for no use.
const CARD_FIELDS: [&str; 11] = [
    "number", "exp_month", "exp_year", "cvc", "name", "address", "city", "state", "zip",
    "country", "email",
];

pub(crate) fn vault_dir(home: &Path) -> PathBuf {
    home.join("vault")
}

fn items_path(home: &Path) -> PathBuf {
    vault_dir(home).join("items.json")
}

fn audit_path(home: &Path) -> PathBuf {
    home.join("logs").join("vault-audit.jsonl")
}

pub(crate) fn load_items(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(items_path(home))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .unwrap_or_default()
}

/// Atomic, private write: temp file at 0600 in the same dir, then rename.
fn save_items(home: &Path, items: &[Value]) -> std::io::Result<()> {
    let dir = vault_dir(home);
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let tmp = dir.join(format!(".items.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(items).unwrap_or_default())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, items_path(home))
}

/// The one audit writer for every vault item kind (cards here, secrets in
/// vault_secrets.rs), so there is one file to read.
pub(crate) fn audit_line(home: &Path, entry: Value) {
    audit(home, entry)
}

fn audit(home: &Path, entry: Value) {
    use std::io::Write;
    let path = audit_path(home);
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}", entry);
    }
}

fn digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

pub(crate) fn card_brand(number: &str) -> &'static str {
    let d = digits(number);
    let p2: u32 = d.get(..2).and_then(|x| x.parse().ok()).unwrap_or(0);
    let p4: u32 = d.get(..4).and_then(|x| x.parse().ok()).unwrap_or(0);
    if d.starts_with('4') {
        "Visa"
    } else if (51..=55).contains(&p2) || (2221..=2720).contains(&p4) {
        "Mastercard"
    } else if p2 == 34 || p2 == 37 {
        "Amex"
    } else if d.starts_with("6011") || d.starts_with("65") {
        "Discover"
    } else {
        "Card"
    }
}

/// What anyone may see about an item: never a secret value.
pub(crate) fn public_view(item: &Value) -> Value {
    if item["kind"].as_str() == Some("login") {
        return login_public_view(item);
    }
    let f = &item["fields"];
    let number = f["number"].as_str().unwrap_or("");
    let d = digits(number);
    let last4 = if d.len() >= 4 { d[d.len() - 4..].to_string() } else { String::new() };
    json!({
        "id": item["id"],
        "name": item["name"],
        "kind": item["kind"],
        "brand": card_brand(number),
        "last4": last4,
        "exp": format!("{}/{}", f["exp_month"].as_str().unwrap_or("??"),
            f["exp_year"].as_str().unwrap_or("??").chars().rev().take(2).collect::<Vec<_>>().into_iter().rev().collect::<String>()),
        "fields_held": CARD_FIELDS.iter().filter(|k| f[**k].as_str().is_some_and(|v| !v.is_empty())).collect::<Vec<_>>(),
        "rules": item["rules"],
        "status": item["status"],
        "created": item["created"],
        "created_by": item["created_by"],
    })
}

/// Normalise an expiry like "09/28", "9/2028", "2028-09" or "0928" to
/// ("09", "2028").
pub(crate) fn parse_exp(s: &str) -> Option<(String, String)> {
    let parts: Vec<String> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    let (m, y) = match parts.as_slice() {
        [a, b] if a.len() == 4 => (b.clone(), a.clone()),
        [a, b] => (a.clone(), b.clone()),
        [one] if one.len() == 4 => (one[..2].to_string(), one[2..].to_string()),
        [one] if one.len() == 6 => (one[..2].to_string(), one[2..].to_string()),
        _ => return None,
    };
    let m: u32 = m.parse().ok()?;
    if !(1..=12).contains(&m) {
        return None;
    }
    let y = if y.len() == 2 { format!("20{y}") } else { y };
    Some((format!("{m:02}"), y))
}

/// The limit a charge is checked against. `None` means the item has no limit,
/// which this module never creates: a card without a rule gets one.
pub(crate) fn approval_limit_usd(item: &Value) -> Option<f64> {
    item["rules"]["max_usd_without_approval"].as_f64()
}

#[derive(Debug, PartialEq)]
pub(crate) enum SpendDecision {
    Allowed,
    NeedsApproval { limit: f64 },
    Refused(String),
}

pub(crate) fn decide(item: &Value, amount_usd: f64, currency: &str) -> SpendDecision {
    if item["status"].as_str() != Some("active") {
        return SpendDecision::Refused(
            "this vault item is not active yet: the owner activates it from the dashboard".into(),
        );
    }
    if !amount_usd.is_finite() || amount_usd <= 0.0 {
        return SpendDecision::Refused("amount_usd must be a positive number".into());
    }
    if !currency.eq_ignore_ascii_case("usd") {
        // A foreign-currency charge cannot be compared to a USD rule without a
        // rate this module does not have, so it always needs a human.
        return SpendDecision::NeedsApproval { limit: 0.0 };
    }
    match approval_limit_usd(item) {
        Some(limit) if amount_usd > limit => SpendDecision::NeedsApproval { limit },
        Some(_) => SpendDecision::Allowed,
        None => SpendDecision::NeedsApproval { limit: 0.0 },
    }
}

/// The allowance key an approval writes and a retry consumes: one worker, one
/// item, one amount (to the cent), one merchant.
pub(crate) fn spend_target(item_id: &str, amount_usd: f64, merchant: &str) -> String {
    let cents = (amount_usd * 100.0).round() as i64;
    let m: String = merchant
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(60)
        .collect();
    format!("vault_{item_id}_{cents}_{m}")
}

fn is_worker_origin(headers: &HeaderMap) -> bool {
    ["x-amux-session", "x-amux-worker"].iter().any(|h| {
        headers
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty())
    })
}

/// A worker that does not act for the owner. An admin-group worker acts with
/// the owner's reach (CLAUDE.md), so it adds items as active and may edit
/// them; every other worker is held to the pending/refused path below.
/// `admin_origin` logs each admin pass (`admin_group_owner_gate`).
fn non_owner_worker(headers: &HeaderMap, gate: &str) -> bool {
    is_worker_origin(headers) && super::session_verbs::admin_origin(headers, gate).is_none()
}

/// For a request with no worker origin: who the server verified, if anyone
/// (human_proof.rs). `Err` is the enforce-mode refusal; an unproven caller
/// allowed by report mode is recorded as unproven, never as "owner".
#[allow(clippy::result_large_err)]
fn owner_decider(headers: &HeaderMap, gate: &'static str) -> Result<String, Response> {
    match super::human_proof::check(headers, gate) {
        super::human_proof::Verdict::Refused => Err(super::human_proof::refusal(gate)),
        super::human_proof::Verdict::Proven(p) => Ok(p.actor()),
        super::human_proof::Verdict::Unproven => Ok("unproven (no worker header)".to_string()),
    }
}

/// `create`'s split: a non-owner worker, or an unproven caller that enforce
/// mode would refuse, adds the item as pending the owner's activation rather
/// than being refused outright, so the item is kept and a person decides.
fn creator(headers: &HeaderMap) -> (bool, String) {
    if is_worker_origin(headers) {
        // A worker: an admin-group worker acts with the owner's reach, any
        // other is held to pending. Decided by admin_origin, as before.
        return (non_owner_worker(headers, "vault_create"), origin_name(headers));
    }
    match owner_decider(headers, "vault_create") {
        Ok(by) => (false, by),
        Err(_) => (true, "unproven (no worker header)".to_string()),
    }
}

fn origin_name(headers: &HeaderMap) -> String {
    headers
        .get("x-amux-session")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("owner")
        .to_string()
}

fn err(code: StatusCode, v: Value) -> Response {
    (code, Json(v)).into_response()
}

fn new_id() -> String {
    let t = (now_f64() * 1e6) as u128;
    let pid = std::process::id() as u128;
    format!("vlt_{:x}", t ^ (pid << 40))
}

// ---------------------------------------------------------------------------
// Login items: a username and password amux types into a sign-in page itself
// ---------------------------------------------------------------------------
//
// Same shape as a card (AC-475, 2026-10-06). A worker on the Wexus host had
// the NetSuite password in a file, correctly refused to read it or type it
// into a form, and had no other way in. The vault fixes that the way it fixes
// checkout: the worker opens the sign-in page in its amux browser and names
// the item; amux types the values in. The password never reaches a prompt, a
// transcript, a log line or an API response.
//
// The rule that makes it safe to hand a worker this verb: an item carries the
// ORIGINS it may be typed into, and amux checks the page's own host before
// filling. A worker that navigates somewhere else and asks for a fill is
// refused, so the verb cannot be used to post the password to a page of the
// worker's choosing.

/// Host-suffix match: `netsuite.com` allows `system.netsuite.com` and
/// `1234567.app.netsuite.com`, never `netsuite.com.evil.example`.
pub(crate) fn host_allowed(host: &str, origins: &[String]) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    origins.iter().any(|o| {
        let o = o.trim().trim_start_matches("https://").trim_start_matches("http://")
            .trim_start_matches("*.").trim_end_matches('/').to_ascii_lowercase();
        !o.is_empty() && (host == o || host.ends_with(&format!(".{o}")))
    })
}

fn mask_username(u: &str) -> String {
    match u.split_once('@') {
        Some((local, domain)) => {
            let first: String = local.chars().take(1).collect();
            format!("{first}***@{domain}")
        }
        None => {
            let first: String = u.chars().take(1).collect();
            format!("{first}***")
        }
    }
}

fn login_public_view(item: &Value) -> Value {
    let f = &item["fields"];
    let held: Vec<&str> = ["username", "password"]
        .into_iter()
        .filter(|k| f[*k].as_str().is_some_and(|v| !v.is_empty()))
        .collect();
    json!({
        "id": item["id"],
        "name": item["name"],
        "kind": "login",
        "username_hint": mask_username(f["username"].as_str().unwrap_or("")),
        "origins": item["rules"]["origins"],
        "fields_held": held,
        "rules": item["rules"],
        "status": item["status"],
        "created": item["created"],
        "created_by": item["created_by"],
    })
}

fn create_login(home: &Path, headers: &HeaderMap, name: String, body: &Value) -> Response {
    let f = &body["fields"];
    let username = f["username"].as_str().unwrap_or("").trim().to_string();
    let password = f["password"].as_str().unwrap_or("").to_string();
    if username.is_empty() || password.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({"error": "fields.username and fields.password are required"}));
    }
    let origins: Vec<String> = body["rules"]["origins"].as_array().map(|a| {
        a.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    }).unwrap_or_default();
    if origins.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({
            "error": "rules.origins is required: the hosts this login may be typed into, e.g. [\"netsuite.com\"]",
            "why": "amux checks the page's host against it before every fill, so a worker cannot send the password to a page of its choosing"}));
    }
    let (from_worker, by) = creator(headers);
    let item = json!({
        "id": new_id(),
        "name": name,
        "kind": "login",
        "fields": {"username": username, "password": password},
        "rules": {"origins": origins},
        "status": if from_worker { "pending_owner_activation" } else { "active" },
        "created": now_f64(),
        "created_by": by,
    });
    let mut items = load_items(home);
    items.push(item.clone());
    if let Err(e) = save_items(home, &items) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": format!("could not save vault: {e}")}));
    }
    audit(home, json!({"ts": now_f64(), "event": "item_added", "item": item["id"], "kind": "login", "by": by,
        "status": item["status"], "rules": item["rules"]}));
    tracing::info!(item = %item["id"], by = %by, status = %item["status"], measured = true,
        n_considered = 1, verdict = "vault_login_added", "vault login added (values not logged)");
    (StatusCode::CREATED, Json(json!({"ok": true, "item": login_public_view(&item)}))).into_response()
}

pub(crate) fn login_fill_script(username: &str, password: &str, submit: bool) -> String {
    let u = serde_json::to_string(username).unwrap_or_else(|_| "\"\"".into());
    let p = serde_json::to_string(password).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
  const U = {u}, P = {p}, SUBMIT = {submit};
  const vis = el => el && !el.disabled && el.offsetParent !== null && el.type !== 'hidden';
  const pick = sels => {{ for (const s of sels) for (const el of document.querySelectorAll(s)) if (vis(el)) return el; return null; }};
  const set = (el, val) => {{
    const d = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
    el.focus(); d.set.call(el, val);
    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  }};
  const user = pick(['input[autocomplete="username"]', 'input[type="email"]', 'input[name*="email" i]', 'input[id*="email" i]',
                     'input[name*="user" i]', 'input[id*="user" i]', 'input[name*="login" i]']);
  const pass = pick(['input[autocomplete="current-password"]', 'input[type="password"]']);
  const filled = [], not_found = [];
  if (user && user !== pass) {{ set(user, U); filled.push('username'); }} else not_found.push('username');
  if (pass) {{ set(pass, P); filled.push('password'); }} else not_found.push('password');
  let submitted = false;
  if (SUBMIT && filled.length) {{
    // Pick by the .type PROPERTY, not a [type=submit] selector: a <button> with
    // no type attribute is a submit button by default and the selector misses
    // it (Oracle's sign-in, 2026-10-06). Visible only, the field's own form
    // first: pages carry hidden forms whose buttons do nothing useful.
    const field = pass || user;
    const isSubmit = el => el.tagName === 'BUTTON' ? el.type === 'submit' : (el.tagName === 'INPUT' && el.type === 'submit');
    const words = /^(next|continue|sign ?in|log ?in|submit|verify)$/i;
    const all = [...document.querySelectorAll('button, input[type="submit"]')].filter(vis);
    const own = field.form ? all.filter(b => b.form === field.form && isSubmit(b)) : [];
    const btn = own[0] || all.find(b => isSubmit(b) && words.test((b.innerText || b.value || '').trim()))
      || all.find(b => words.test((b.innerText || b.value || '').trim())) || all.find(isSubmit);
    if (btn) {{ btn.click(); submitted = true; }}
    else if (field.form && vis(field)) {{ field.form.requestSubmit ? field.form.requestSubmit() : field.form.submit(); submitted = true; }}
  }}
  return {{ filled, not_found, submitted, url: location.href }};
}})()"#
    )
}

async fn fill_login(home: &Path, id: &str, item: &Value, session: &str, body: &Value) -> Response {
    let submit = body["submit"].as_bool().unwrap_or(false);
    let origins: Vec<String> = item["rules"]["origins"].as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let mut a = json!({"ts": now_f64(), "event": "fill", "kind": "login", "item": id, "session": session, "submit": submit});
    if item["status"].as_str() != Some("active") {
        a["decision"] = json!("refused");
        a["why"] = json!("not active");
        audit(home, a);
        return err(StatusCode::FORBIDDEN, json!({"ok": false,
            "error": "this vault login is not active yet: the owner activates it from the dashboard"}));
    }
    let (_page, mut cdp) = match super::browser::connect_session(session, None).await {
        Ok(x) => x,
        Err(_) => {
            a["decision"] = json!("fill_failed");
            a["why"] = json!("no browser page");
            audit(home, a);
            return err(StatusCode::BAD_GATEWAY, json!({"ok": false,
                "error": format!("no amux browser page for session '{session}': open the sign-in page with /api/browser/start first")}));
        }
    };
    // Read the host from the page itself, not from anything the caller says.
    let host = match cdp.eval("location.hostname", 10).await {
        Ok(v) => v.as_str().unwrap_or("").to_string(),
        Err(e) => {
            a["decision"] = json!("fill_failed");
            a["why"] = json!(e.to_string());
            audit(home, a);
            return err(StatusCode::BAD_GATEWAY, json!({"ok": false, "error": format!("could not read the page's host: {e}")}));
        }
    };
    a["host"] = json!(host);
    if !host_allowed(&host, &origins) {
        a["decision"] = json!("refused_origin");
        audit(home, a);
        tracing::warn!(item = %id, session = %session, host = %host, measured = true, n_considered = 1,
            verdict = "vault_login_origin_refused", "vault login fill refused: page host is not one of the item's origins");
        return err(StatusCode::FORBIDDEN, json!({"ok": false,
            "error": format!("this login may only be typed into {origins:?}; the page is on {host}"),
            "next": "navigate the browser to the sign-in page for one of those hosts, then retry"}));
    }
    let f = &item["fields"];
    let script = login_fill_script(f["username"].as_str().unwrap_or(""), f["password"].as_str().unwrap_or(""), submit);
    match cdp.eval(&script, 15).await {
        Ok(r) => {
            let filled = r.get("filled").cloned().unwrap_or(json!([]));
            let not_found = r.get("not_found").cloned().unwrap_or(json!([]));
            a["decision"] = json!("filled");
            a["filled"] = filled.clone();
            a["not_found"] = not_found.clone();
            a["submitted"] = r.get("submitted").cloned().unwrap_or(json!(false));
            audit(home, a);
            tracing::info!(item = %id, session = %session, host = %host, measured = true, n_considered = 1,
                verdict = "vault_login_filled", "vault login filled into the worker's page (values not logged)");
            Json(json!({"ok": true, "host": host, "filled": filled, "not_found": not_found,
                "submitted": r.get("submitted"),
                "note": "values were typed into the page by amux and are not returned. A two-step sign-in (email, then password) needs a second fill on the second page."}))
                .into_response()
        }
        Err(e) => {
            a["decision"] = json!("fill_failed");
            a["why"] = json!(e.to_string());
            audit(home, a);
            err(StatusCode::BAD_GATEWAY, json!({"ok": false, "error": e.to_string()}))
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

async fn list() -> Response {
    let home = amux_home();
    let items = load_items(&home);
    Json(json!({
        "measured": true,
        "n_considered": items.len(),
        "items": items.iter().map(|i| {
            let mut v = public_view(i);
            if i["kind"].as_str() != Some("login") {
                // What each window has spent so far, beside the limits it is
                // checked against (vault_spend.rs), so the owner sees headroom.
                v["spent_usd"] = super::vault_spend::spent_summary(&home, i["id"].as_str().unwrap_or(""));
            }
            v
        }).collect::<Vec<_>>(),
    }))
    .into_response()
}

/// Add an item. From the dashboard or an admin-group worker it is active at
/// once. From any other worker (a request carrying X-Amux-Session) it is stored PENDING: nothing can use it
/// until the owner activates it, so a worker cannot mint itself a spendable
/// card.
async fn create(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let home = amux_home();
    let name = body["name"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({"error": "name is required"}));
    }
    if body["kind"].as_str() == Some("login") {
        return create_login(&home, &headers, name, &body);
    }
    let src = body["fields"].as_object().cloned().unwrap_or_default();
    let mut fields = Map::new();
    for k in CARD_FIELDS {
        if let Some(v) = src.get(k).and_then(Value::as_str) {
            fields.insert(k.to_string(), json!(v.trim()));
        }
    }
    if let Some(exp) = src.get("exp").and_then(Value::as_str) {
        match parse_exp(exp) {
            Some((m, y)) => {
                fields.insert("exp_month".into(), json!(m));
                fields.insert("exp_year".into(), json!(y));
            }
            None => return err(StatusCode::BAD_REQUEST, json!({"error": "exp is not a recognisable expiry"})),
        }
    }
    let number = digits(fields.get("number").and_then(Value::as_str).unwrap_or(""));
    if !(12..=19).contains(&number.len()) {
        return err(StatusCode::BAD_REQUEST, json!({"error": "fields.number must be a 12-19 digit card number"}));
    }
    fields.insert("number".into(), json!(number));
    // Every card gets a rule; the default is the owner's stated one.
    let limit = body["rules"]["max_usd_without_approval"].as_f64().unwrap_or(100.0);
    if !limit.is_finite() || limit < 0.0 {
        return err(StatusCode::BAD_REQUEST, json!({"error": "max_usd_without_approval must be >= 0"}));
    }
    let spend_limits = match body["rules"].get("spend_limits_usd") {
        None | Some(Value::Null) => json!({}),
        Some(p) => match super::vault_spend::merge_limits(&json!({}), p) {
            Ok(m) => m,
            Err(e) => return err(StatusCode::BAD_REQUEST, json!({"error": e, "field": "spend_limits_usd"})),
        },
    };
    let (from_worker, by) = creator(&headers);
    let item = json!({
        "id": new_id(),
        "name": name,
        "kind": "card",
        "fields": fields,
        "rules": {"max_usd_without_approval": limit, "spend_limits_usd": spend_limits},
        "status": if from_worker { "pending_owner_activation" } else { "active" },
        "created": now_f64(),
        "created_by": by,
    });
    let mut items = load_items(&home);
    items.push(item.clone());
    if let Err(e) = save_items(&home, &items) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": format!("could not save vault: {e}")}));
    }
    let view = public_view(&item);
    audit(&home, json!({"ts": now_f64(), "event": "item_added", "item": item["id"], "by": by,
        "status": item["status"], "rules": item["rules"]}));
    tracing::info!(item = %item["id"], by = %by, status = %item["status"], measured = true,
        n_considered = 1, verdict = "vault_item_added", "vault item added (values not logged)");
    (StatusCode::CREATED, Json(json!({"ok": true, "item": view}))).into_response()
}

/// Owner or an admin-group worker: activate a pending item, or change its rules.
async fn update(headers: HeaderMap, AxPath(id): AxPath<String>, Json(body): Json<Value>) -> Response {
    if non_owner_worker(&headers, "vault_update") {
        return err(StatusCode::FORBIDDEN, json!({"error": "a worker may not change a vault item or its rules",
            "why": "the rules exist to bound what workers can spend; only the owner (the dashboard) or an admin-group worker sets them"}));
    }
    let by = if is_worker_origin(&headers) {
        origin_name(&headers)
    } else {
        match owner_decider(&headers, "vault_update") {
            Ok(by) => by,
            Err(refused) => return refused,
        }
    };
    let home = amux_home();
    let mut items = load_items(&home);
    let Some(item) = items.iter_mut().find(|i| i["id"].as_str() == Some(id.as_str())) else {
        return err(StatusCode::NOT_FOUND, json!({"error": "no such vault item"}));
    };
    if body["activate"].as_bool() == Some(true) {
        item["status"] = json!("active");
    }
    if let Some(limit) = body["rules"]["max_usd_without_approval"].as_f64() {
        if !limit.is_finite() || limit < 0.0 {
            return err(StatusCode::BAD_REQUEST, json!({"error": "max_usd_without_approval must be >= 0"}));
        }
        item["rules"]["max_usd_without_approval"] = json!(limit);
    }
    if let Some(p) = body["rules"].get("spend_limits_usd") {
        match super::vault_spend::merge_limits(&item["rules"]["spend_limits_usd"], p) {
            Ok(m) => item["rules"]["spend_limits_usd"] = m,
            Err(e) => return err(StatusCode::BAD_REQUEST, json!({"error": e, "field": "spend_limits_usd"})),
        }
    }
    let view = public_view(item);
    if let Err(e) = save_items(&home, &items) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": format!("could not save vault: {e}")}));
    }
    audit(&home, json!({"ts": now_f64(), "event": "item_updated", "item": id, "by": by, "change": body}));
    Json(json!({"ok": true, "item": view})).into_response()
}

/// Owner or an admin-group worker: remove an item.
async fn remove(headers: HeaderMap, AxPath(id): AxPath<String>) -> Response {
    if non_owner_worker(&headers, "vault_delete") {
        return err(StatusCode::FORBIDDEN, json!({"error": "a worker may not delete a vault item",
            "why": "only the owner (the dashboard) or an admin-group worker removes vault items"}));
    }
    let by = if is_worker_origin(&headers) {
        origin_name(&headers)
    } else {
        match owner_decider(&headers, "vault_delete") {
            Ok(by) => by,
            Err(refused) => return refused,
        }
    };
    let home = amux_home();
    let mut items = load_items(&home);
    let before = items.len();
    items.retain(|i| i["id"].as_str() != Some(id.as_str()));
    if items.len() == before {
        return err(StatusCode::NOT_FOUND, json!({"error": "no such vault item"}));
    }
    if let Err(e) = save_items(&home, &items) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": format!("could not save vault: {e}")}));
    }
    audit(&home, json!({"ts": now_f64(), "event": "item_removed", "item": id, "by": by}));
    Json(json!({"ok": true})).into_response()
}

/// The page script that types a card into the current checkout. Values travel
/// only to Chrome; the script returns WHICH fields it filled, never values.
/// The script lives in `vault_fill.js` so a browser test runs these exact bytes.
pub(crate) const FILL_SCRIPT_JS: &str = include_str!("vault_fill.js");

pub(crate) fn fill_script(values: &Value) -> String {
    FILL_SCRIPT_JS.replacen("__AMUX_FILL_VALUES__", &values.to_string(), 1)
}

/// Hosts whose iframes may receive card fields: the payment providers'
/// hosted-field frames. A cross-origin frame from anyone else (an ad, a chat
/// widget, analytics) never does. AMUX_VAULT_PAYMENT_FRAME_HOSTS adds more,
/// comma-separated.
pub(crate) const PAYMENT_FRAME_HOSTS: [&str; 4] = ["stripe.com", "braintreegateway.com", "braintree-api.com", "adyen.com"];

pub(crate) fn payment_frame_hosts() -> Vec<String> {
    let mut v: Vec<String> = PAYMENT_FRAME_HOSTS.iter().map(|h| h.to_string()).collect();
    if let Ok(extra) = std::env::var("AMUX_VAULT_PAYMENT_FRAME_HOSTS") {
        v.extend(extra.split(',').map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()));
    }
    v
}

/// The host of `url` when it is one of `allowed` or under one.
pub(crate) fn payment_frame_host(url: &str, allowed: &[String]) -> Option<String> {
    let host = url.split("://").nth(1)?.split(['/', '?', '#']).next()?;
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = host.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(host, |(h, _)| h).to_ascii_lowercase();
    allowed.iter().any(|a| host == *a || host.ends_with(&format!(".{a}"))).then_some(host)
}

/// The card keys a payment frame may hold. Address and email stay on the page.
// The billing address goes into a payment frame too: Stripe's hosted checkout
// asks for it inside its card frame, and a click on Subscribe with it empty
// was refused by the form (flagship run 29, AF-1617).
const FRAME_KEYS: [&str; 11] = ["number", "exp", "exp_month", "exp_year", "cvc", "name", "zip", "address", "city", "state", "country"];

fn keys_of(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|k| k.as_str().map(str::to_string)).collect()
}

/// Merge the page's fill result with each payment frame's, into the shape
/// `fill_outcome` reads: a key filled anywhere is filled; a mismatch counts
/// only if no frame filled that key; not_found is what the page could not find
/// and no frame filled or mismatched.
pub(crate) fn merge_frame_fills(top: &Value, frames: &[(String, Value)], skipped: &[String]) -> Value {
    let mut filled = keys_of(&top["filled"]);
    for (_, r) in frames {
        for k in keys_of(&r["filled"]) {
            if !filled.contains(&k) {
                filled.push(k);
            }
        }
    }
    let mut mismatched: Vec<Value> = Vec::new();
    for m in top["mismatched"].as_array().into_iter().flatten()
        .chain(frames.iter().flat_map(|(_, r)| r["mismatched"].as_array().into_iter().flatten()))
    {
        let k = m["key"].as_str().unwrap_or("").to_string();
        if !filled.contains(&k) && !mismatched.iter().any(|x| x["key"] == m["key"]) {
            mismatched.push(m.clone());
        }
    }
    let not_found: Vec<String> = keys_of(&top["not_found"]).into_iter()
        .filter(|k| !filled.contains(k) && !mismatched.iter().any(|m| m["key"].as_str() == Some(k)))
        .collect();
    let mut out = top.clone();
    out["filled"] = json!(filled);
    out["mismatched"] = json!(mismatched);
    out["not_found"] = json!(not_found);
    out["frames"] = json!(frames.iter().map(|(h, r)| json!({"host": h, "filled": r["filled"], "revealed": r["revealed"]})).collect::<Vec<_>>());
    out["frames_skipped"] = json!(skipped);
    out
}

/// Fill the page, then any card field still empty inside the page's payment
/// iframes. Each frame runs the same script; a field that rejects a value set
/// by script is typed into by Chrome itself (Input.insertText), which is what
/// Stripe's and Braintree's hosted fields accept.
pub(crate) async fn fill_with_frames(
    cdp: &mut crate::integrations::browser::CdpClient,
    values: &Value,
    allowed: &[String],
) -> anyhow::Result<Value> {
    let top = cdp.eval(&fill_script(values), 15).await?;
    let done = keys_of(&top["filled"]);
    let mut want = serde_json::Map::new();
    for k in FRAME_KEYS {
        let v = &values[k];
        // The billing ZIP goes to a card frame even when the page took one:
        // a card frame asks for its own postal code (12-23, Eventbrite).
        if (k == "zip" || !done.iter().any(|d| d == k || (k.starts_with("exp") && d.starts_with("exp"))))
            && v.as_str().is_some_and(|s| !s.is_empty())
        {
            want.insert(k.to_string(), v.clone());
        }
    }
    if want.is_empty() {
        return Ok(merge_frame_fills(&top, &[], &[]));
    }
    let attached = cdp.attach_frames(std::time::Duration::from_millis(600)).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, verdict = "vault_frames_unmeasured", "could not attach to the page's iframes");
        Vec::new()
    });
    let want = Value::Object(want);
    let (mut frames, mut skipped) = (Vec::new(), Vec::new());
    for (sid, url) in &attached {
        let Some(host) = payment_frame_host(url, allowed) else {
            skipped.push(url.split('/').take(3).collect::<Vec<_>>().join("/"));
            continue;
        };
        let mut r = match cdp.eval_in(sid, &fill_script(&want), 15).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(host = %host, error = %e, verdict = "vault_frame_fill_failed", "payment frame did not run the fill");
                continue;
            }
        };
        // Real typing for what a script-set value did not stick in.
        let mut still = Vec::new();
        for m in r["mismatched"].as_array().cloned().unwrap_or_default() {
            let key = m["key"].as_str().unwrap_or("").to_string();
            let val = want[&key].as_str().unwrap_or("").to_string();
            let focused = cdp.eval_in(sid, &fill_script(&json!({"__focus": key})), 10).await
                .ok().and_then(|f| f["focused"].as_bool()).unwrap_or(false);
            if focused {
                let _ = cdp.call_in(Some(sid), "Input.insertText", json!({"text": val}),
                    std::time::Duration::from_secs(10), None).await;
            }
            let ok = focused && cdp.eval_in(sid, &fill_script(&json!({"__check": {"key": key, "val": val}})), 10).await
                .ok().and_then(|c| c["took"].as_bool()).unwrap_or(false);
            if ok {
                if let Some(f) = r["filled"].as_array_mut() {
                    f.push(json!(key));
                }
            } else {
                still.push(m);
            }
        }
        r["mismatched"] = json!(still);
        frames.push((host, r));
    }
    let merged = merge_frame_fills(&top, &frames, &skipped);
    // AF-1617: which frame had to choose its card payment method first.
    let revealed: Vec<String> = std::iter::once(("page".to_string(), &top))
        .chain(frames.iter().map(|(h, r)| (h.clone(), r)))
        .filter_map(|(h, r)| r["revealed"].as_str().map(|x| format!("{h}:{x}")))
        .collect();
    tracing::info!(attached = attached.len(), reached = frames.len(), skipped = ?skipped,
        filled = %merged["filled"], revealed = ?revealed, measured = true, n_considered = attached.len(),
        verdict = "vault_fill_frames", "filled card fields inside payment iframes (values not logged)");
    Ok(merged)
}

/// The submit button inside a payment provider's frame: a real submit button,
/// named by Stripe's test id or by a pay verb. "Pay with" (Link) is a plain
/// button and is never clicked.
///
/// `LIVE` is false here and only `live_script` makes it true, so a run that was
/// never told to buy stops before the click (GitHub #525, `--dry-run`).
pub(crate) const FRAME_SUBMIT_JS: &str = r#"(async () => {
  const LIVE = false;
  const btn = document.querySelector('button[type="submit"][data-testid="payment-form-submit-button"]')
    || [...document.querySelectorAll('button[type="submit"]')].find(
      b => !b.disabled && /^\s*(subscribe|pay\b|place order|complete|confirm|start trial|submit)/i.test(b.innerText || b.textContent || ''));
  if (!btn) return { submitted: false, reason: "no submit button found in the payment frame" };
  if (btn.disabled) return { submitted: false, reason: "the payment frame's submit button is disabled" };
  // The form's visible fields by name and label, with whether each is empty
  // or marked invalid. Never a value (AF-1831: which field is left unfilled).
  const fields = () => [...document.querySelectorAll('input, select, textarea')]
    .filter(e => e.type !== 'hidden' && e.offsetParent !== null)
    .map(e => ({ name: e.name || e.id || e.autocomplete || e.type,
      label: (e.getAttribute('aria-label') || e.placeholder || (e.labels && e.labels[0] ? (e.labels[0].innerText || '') : '')).trim().slice(0, 80),
      empty: e.type === 'checkbox' ? !e.checked : !e.value, invalid: e.getAttribute('aria-invalid') === 'true' }))
    .slice(0, 30);
  // Link's "save my information for faster checkout" opt-in asks for a phone
  // number once ticked, which no stored item carries (AF-1831, MF-5243: a
  // refusal on "Your phone number is incomplete" with no phone requested).
  // Untick it before submitting; a purchase never needs it.
  const link = [...document.querySelectorAll('input[type="checkbox"]')].find(c =>
    /faster checkout|save my info/i.test(((c.labels && c.labels[0]) || c.closest('label') || c.parentElement || {}).innerText || '')
    || /stripepass/i.test(c.id || c.name || ''));
  let link_unticked = false;
  if (link && link.checked) { link.click(); link_unticked = true; await new Promise(r => setTimeout(r, 400)); }
  // Which button it pressed, so an outcome nobody can explain names it (MF-5243).
  const button = (btn.innerText || btn.textContent || '').trim().slice(0, 40);
  const testid = btn.getAttribute('data-testid') || '';
  const seen = () => [...new Set([...document.querySelectorAll('[role="alert"], .p-FieldError, .p-Error, .Error')]
    .map(e => (e.innerText || e.textContent || '').trim()).filter(t => t))].slice(0, 6);
  if (!LIVE) return { submitted: false, located: true, button, testid, link_unticked, errors: seen(), fields: fields(),
    reason: "dry run: stopped before the click" };
  btn.click();
  // What the form says after the click: a refused field or a decline shows
  // as an alert or a field error inside this frame (AF-1617, run 29 read
  // "order submitted" while the session stayed open).
  let errors = [];
  for (let i = 0; i < 12; i++) { await new Promise(r => setTimeout(r, 500)); errors = seen(); if (errors.length) break; }
  return { submitted: true, errors, link_unticked, button, testid,
    fields: errors.length ? fields() : [] };
})()"#;

/// The submit button on the checkout page itself. `LIVE` as in FRAME_SUBMIT_JS.
pub(crate) const PAGE_SUBMIT_JS: &str = r#"(async () => {
  const LIVE = false;
  const sleep = ms => new Promise(r => setTimeout(r, ms));
  // The page and its own-site frames, two levels deep: Eventbrite's "Place
  // Order" sits in its widget-modal frame, beside the card frame (12-23).
  const docs = [document];
  for (let i = 0; i < docs.length && docs.length < 12; i++)
    for (const f of docs[i].querySelectorAll('iframe')) { try { if (f.contentDocument && f.contentDocument.body && !docs.includes(f.contentDocument)) docs.push(f.contentDocument); } catch (e) {} }
  const label = b => (b.innerText || b.textContent || b.value || '').trim();
  const shown = b => { const r = b.getBoundingClientRect(); return r.width > 0 && r.height > 0; };
  // Exact whole labels only for a button that is not a form submit.
  const EXACT = /^\s*(place (your )?order|pay now|complete (order|purchase|payment)|submit order|confirm (and|&) pay|buy now)\s*$/i;
  const inDoc = d => d.querySelector(
    '#place_order, button[name="woocommerce_checkout_place_order"], ' +
    'input[type="submit"][name="woocommerce_checkout_place_order"], ' +
    'button[type="submit"][class*="place-order"], ' +
    'button[type="submit"][class*="checkout"]'
  ) || [...d.querySelectorAll('button[type="submit"]')].find(
    b => /place order|complete|pay now|submit order|confirm/i.test(b.textContent)
  ) || [...d.querySelectorAll('button, [role="button"]')].find(b => shown(b) && !b.disabled && EXACT.test(label(b)));
  let btn = null, where = 'page';
  for (const d of docs) {
    btn = inDoc(d);
    if (btn) { if (d !== document) { try { where = 'frame:' + d.location.pathname.slice(0, 60); } catch (e) { where = 'frame'; } } break; }
  }
  if (!btn) return { submitted: false, reason: "no submit button found on the page or its own-site frames (" + docs.length + " documents)" };
  if (btn.disabled) return { submitted: false, reason: "the submit button is disabled", where };
  if (!LIVE) return { submitted: false, located: true, button: label(btn).slice(0, 40), where,
    errors: [...new Set(docs.flatMap(d => [...d.querySelectorAll('[role="alert"], .woocommerce-error, .Error')])
      .map(e => (e.innerText || e.textContent || '').trim()).filter(t => t && t.length < 300))].slice(0, 6),
    reason: "dry run: stopped before the click" };
  btn.click();
  await sleep(2000);
  return { submitted: true, url: location.href, button: label(btn).slice(0, 40), where };
})()"#;

/// A submit script that clicks. The scripts ship unable to click, so a missed
/// replacement submits nothing rather than charging a dry run.
fn live_script(js: &str, live: bool) -> String {
    if live { js.replacen("const LIVE = false;", "const LIVE = true;", 1) } else { js.to_string() }
}

/// After a dry run: take the filled card off the page. The page is in the
/// worker's own browser, so a form left filled could be submitted by hand
/// after its spend was given back. Leaves the page, drops the tab's history
/// (Back would restore the form), and reads the address to confirm. `Ok` only
/// when the page had not moved or confirmed an order first.
async fn wipe_dry_run(cdp: &mut crate::integrations::browser::CdpClient, filled_at: &str) -> Result<(), String> {
    let seen = cdp.eval(ORDER_OUTCOME_JS, 10).await;
    cdp.call("Page.navigate", json!({"url": "about:blank"}), std::time::Duration::from_secs(15)).await.map_err(|e| format!("could not leave the page: {e}"))?;
    let mut fresh = cdp.reopen().await.map_err(|e| format!("could not check the page was left: {e}"))?;
    let mut at = String::new();
    for _ in 0..10 {
        at = fresh.eval("location.href", 5).await.ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
        if at == "about:blank" { break; }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    if at != "about:blank" {
        return Err("the filled page is still open".into());
    }
    fresh.call("Page.resetNavigationHistory", json!({}), std::time::Duration::from_secs(10)).await.map_err(|e| format!("could not clear the tab's history: {e}"))?;
    let seen = seen.map_err(|e| format!("could not read the page before leaving it: {e}"))?;
    if dry_run_untouched(&seen, filled_at) { Ok(()) } else { Err("the page moved or showed a confirmation during the dry run".into()) }
}

/// Did the checkout stay where the fill left it, with no sign of an order?
fn dry_run_untouched(seen: &Value, filled_at: &str) -> bool {
    let now = seen["url"].as_str().unwrap_or("");
    !now.is_empty() && !filled_at.is_empty() && page_of(now) == page_of(filled_at) && seen["success"].as_bool() != Some(true)
}

/// What the page says after a submit (AF-1831): its address, any refusal shown
/// as an alert or field error, and whether a heading reads as a confirmation.
pub(crate) const ORDER_OUTCOME_JS: &str = r#"(() => {
  const txt = e => (e.innerText || e.textContent || '').trim();
  // The page and its own-site frames: a checkout in a modal frame shows
  // its errors and its confirmation there (12-23, Eventbrite).
  const docs = [document];
  for (const f of document.querySelectorAll('iframe')) { try { if (f.contentDocument && f.contentDocument.body) docs.push(f.contentDocument); } catch (e) {} }
  const errors = [...new Set(docs.flatMap(d => [...d.querySelectorAll('[role="alert"], .p-FieldError, .p-Error, .FieldError, .Error')])
    .map(txt).filter(t => t && t.length < 300))].slice(0, 6);
  const heading = docs.flatMap(d => [...d.querySelectorAll('h1, h2, [role="status"]')]).map(txt).filter(t => t).join(' | ').slice(0, 300);
  const success = /thank|success|confirmed|you('| a)re subscribed|payment (complete|received|successful)|order (received|complete)/i.test(heading);
  const failed = /declin|fail|unsuccessful|denied|cancel|could not|try again|went wrong|expired/i.test(heading);
  // The form's visible fields by name and label, with whether each is empty
  // or marked invalid. Never a value (AF-1831: which field is left unfilled).
  const fields = () => [...document.querySelectorAll('input, select, textarea')]
    .filter(e => e.type !== 'hidden' && e.offsetParent !== null)
    .map(e => ({ name: e.name || e.id || e.autocomplete || e.type,
      label: (e.getAttribute('aria-label') || e.placeholder || (e.labels && e.labels[0] ? (e.labels[0].innerText || '') : '')).trim().slice(0, 80),
      empty: e.type === 'checkbox' ? !e.checked : !e.value, invalid: e.getAttribute('aria-invalid') === 'true' }))
    .slice(0, 30);
  // What a checkout that neither confirmed nor refused is showing (MF-5243,
  // 12-13: 45 s on the same page with no error, and nothing to say whether a
  // challenge, a code prompt or a spinner held it). Names and states only.
  const shown = e => { const r = e.getBoundingClientRect(), s = getComputedStyle(e);
    return r.width > 40 && r.height > 40 && s.visibility !== 'hidden' && s.display !== 'none' && s.opacity !== '0'; };
  const challenges = [...document.querySelectorAll('iframe')]
    .filter(f => /captcha|challenge|3ds|three-ds|acs|authenticat|verif/i.test((f.src || '') + ' ' + (f.name || '')) && shown(f))
    .map(f => { try { const u = new URL(f.src); return (u.host + u.pathname).slice(0, 80); } catch (e) { return (f.name || 'iframe').slice(0, 80); } })
    .slice(0, 4);
  const submit_buttons = [...document.querySelectorAll('button[type="submit"]')].filter(b => b.offsetParent !== null)
    .map(b => ({ label: txt(b).slice(0, 40), disabled: b.disabled,
      busy: b.getAttribute('aria-busy') === 'true' || /processing|loading|spinner/i.test(b.className + ' ' + txt(b)) }))
    .slice(0, 3);
  const dialogs = [...document.querySelectorAll('[role="dialog"], [aria-modal="true"]')].filter(shown)
    .map(d => txt(d).split('\n')[0].slice(0, 160)).filter(t => t).slice(0, 2);
  return { url: location.href, errors, heading, success, failed, fields: fields(), challenges, submit_buttons, dialogs };
})()"#;

/// Words a checkout uses when it refuses a payment or a field: a decline, an
/// invalid or missing field, a failure. Text on an alert that carries none of
/// them is a notice, never a refusal.
///
/// 12-23: a Stripe Checkout with Link showed "Use Link to check out" and
/// "Sign in" in an alert region right after the click. The submit read that as
/// the form refusing the payment and printed order_submit_rejected, while the
/// charge went through and the page moved to the merchant's dashboard. A
/// worker told "rejected" retries, and a retry of a paid order is a second
/// charge.
static REFUSAL_WORDS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?i)declin|invalid|incorrect|incomplete|required|expired|insufficient|fail|",
        r"could ?n[o']?t|unable|try again|not supported|not accepted|denied|blocked|",
        r"problem|went wrong|error|missing|cannot|can't|too (short|long)|exceed|not enough|",
        r"unsuccessful|not valid|doesn't match|does not match"
    )).expect("refusal words")
});

/// Split what a checkout's alert regions said into refusals (text naming a
/// decline or a refused field) and notices (everything else, such as Link's
/// "Use Link to check out / Sign in"). Only a refusal may call a submit
/// rejected.
pub(crate) fn split_refusals<'a>(texts: impl IntoIterator<Item = &'a str>) -> (Vec<String>, Vec<String>) {
    let (mut refusals, mut notices) = (Vec::new(), Vec::new());
    for t in texts {
        let t = t.trim();
        if t.is_empty() { continue; }
        if REFUSAL_WORDS.is_match(t) { refusals.push(t.to_string()) } else { notices.push(t.to_string()) }
    }
    (refusals, notices)
}

fn strs(v: &Value) -> Vec<&str> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).collect()
}

/// The submit outcome from what one read of the page showed, in rank order
/// (land review F1, F2): a refusal, a success heading, a failure heading or
/// address, a new page. None means keep watching.
///
/// `uncertain` is every end that proves neither a payment nor a refusal: the
/// page moved on while still showing text that is neither, or nothing
/// decided within the wait. It is reported as "check the merchant before
/// retrying" and holds a retry at that merchant until the owner looks
/// (order holds below), since a click may have charged the card.
fn decide_order_outcome(refused: bool, success: bool, failed: bool, moved: bool, notices: bool, timed_out: bool) -> Option<&'static str> {
    if refused {
        Some("rejected")
    } else if success {
        Some("confirmed")
    } else if failed {
        Some("rejected")
    } else if moved && notices {
        Some("uncertain")
    } else if moved {
        Some("confirmed")
    } else if timed_out {
        Some("uncertain")
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Order holds: a submit whose outcome is uncertain blocks a retry at that
// merchant until the owner has looked.
// ---------------------------------------------------------------------------

fn order_holds_path(home: &Path) -> PathBuf {
    vault_dir(home).join("order_holds.json")
}

/// The merchant a hold covers, compared without case or spacing, so a retry
/// that spells it differently is still held. A hold covers every card and
/// every amount at that merchant: a second card charged for the same order is
/// the same double charge.
fn merchant_key(m: &str) -> String {
    m.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

pub(crate) fn load_order_holds(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(order_holds_path(home)).ok()
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .unwrap_or_default()
}

fn save_order_holds(home: &Path, holds: &[Value]) -> std::io::Result<()> {
    let dir = vault_dir(home);
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".order_holds.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(holds).unwrap_or_default())?;
    std::fs::rename(&tmp, order_holds_path(home))
}

/// Record that a submit at `merchant` may have charged the card. Returns the
/// hold's id. No card value is stored: the item id, the stated amount and
/// what the page showed (address and heading).
pub(crate) fn record_order_hold(home: &Path, item: &str, amount: f64, merchant: &str, session: &str, seen: &Value) -> String {
    let id = format!("hold_{:x}", (now_f64() * 1e6) as u128);
    let mut holds = load_order_holds(home);
    let hold = json!({"id": id, "merchant": merchant, "merchant_key": merchant_key(merchant), "item": item,
        "amount_usd": amount, "session": session, "at": now_f64(), "url_after": seen["url_after"],
        "heading": seen["heading"], "notices": seen["notices"], "captcha": captcha_showing(seen)});
    holds.push(hold.clone());
    match save_order_holds(home, &holds) {
        Ok(()) => super::approval_cards::file_spawn(order_hold_ask(&hold)),
        Err(e) => tracing::warn!(error = %e, merchant = %merchant, verdict = "order_hold_unwritable",
            "could not record an uncertain order's hold; a retry will not be refused"),
    }
    id
}

/// Was a CAPTCHA on the page after the submit? It usually means the order did
/// not go through, which helps the owner decide the hold.
fn captcha_showing(seen: &Value) -> bool {
    seen["pending"]["challenges"]
        .as_array()
        .is_some_and(|c| c.iter().any(|x| x.to_string().to_ascii_lowercase().contains("captcha")))
}

/// The Needs-you card for a hold (owner, 2026-12-25: "we should have had it go
/// through the approval flow (like outbound)"). Before it, only a hand-made
/// request carrying the owner's credential could clear one.
/// The page address is cut to its host: a checkout link is a live session.
fn order_hold_ask(h: &Value) -> super::approval_cards::Ask {
    let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
    let (merchant, worker, amount) = (s("merchant"), s("session"), h["amount_usd"].as_f64().unwrap_or(0.0));
    let after = s("url_after");
    let host = after.split("://").nth(1).and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or_default();
    let place = if host.is_empty() { String::new() } else { format!(" ({host})") };
    let captcha = if h["captcha"].as_bool() == Some(true) {
        "\n\nA CAPTCHA was showing after the click, so the order may not have gone through."
    } else {
        ""
    };
    super::approval_cards::Ask {
        kind: "order_hold",
        item_id: s("id"),
        requester: worker.clone(),
        title: format!("Let {worker} try its {merchant} order again"),
        question: format!("Check {merchant} for a ${amount:.2} charge. If there is none, let {worker} try the order again?"),
        unblocks: format!("Approve clears the hold and tells {worker} to try again. Reject keeps {merchant} on hold."),
        desc: format!(
            "{worker} pressed the pay button at {merchant} for ${amount:.2}, and the page{place} showed neither a \
             confirmation nor a refusal. The card may have been charged, so a second try is held until you have \
             looked.{captcha}"
        ),
        ask_type: "budget",
        expires_at: None,
        meta: json!({"merchant": merchant, "amount_usd": amount}),
    }
}

/// The open hold at this merchant, if any.
pub(crate) fn order_hold_for(home: &Path, merchant: &str) -> Option<Value> {
    let k = merchant_key(merchant);
    load_order_holds(home).into_iter().find(|h| h["merchant_key"].as_str() == Some(k.as_str()))
}

/// Refuse a charge at a merchant with an open hold, before any approval is
/// spent or any spend reserved. Audited and logged.
fn refuse_if_held(home: &Path, merchant: &str, session: &str, base_audit: &Value) -> Option<Response> {
    let h = order_hold_for(home, merchant)?;
    let mut a = base_audit.clone();
    a["decision"] = json!("refused_order_held");
    a["hold"] = h["id"].clone();
    audit(home, a);
    tracing::warn!(session = %session, merchant = %merchant, hold = %h["id"], measured = true, n_considered = 1,
        verdict = "order_retry_held",
        "charge refused: an earlier submit at this merchant has an uncertain outcome and the owner has not cleared it");
    // A hold from before holds had cards gets one now. One the owner chose to
    // keep is not asked about again by every retry.
    let hid = h["id"].as_str().unwrap_or("?").to_string();
    let kept = super::approval_cards::decision_of("order_hold", &hid).as_deref() == Some("rejected");
    if !kept {
        super::approval_cards::file_spawn(order_hold_ask(&h));
    }
    let next = if kept {
        "the owner looked and kept this merchant on hold. Do not retry; ask the owner if the order is still needed."
    } else {
        "the owner decides this hold in Needs you. Wait: approving it clears the hold and sends you a message."
    };
    Some(err(StatusCode::CONFLICT, json!({"ok": false, "held": true, "hold": h,
        "error": format!("uncertain: an earlier submit at {merchant} may already have charged the card. Check the merchant before retrying. \
            A retry here is refused until the owner clears hold {hid} (verdict=order_retry_held)"),
        "next": next})))
}

async fn list_order_holds() -> Response {
    Json(json!({"holds": load_order_holds(&amux_home())})).into_response()
}

/// The owner clears a hold once the merchant shows whether it was paid.
pub(crate) async fn clear_order_hold(headers: HeaderMap, AxPath(hid): AxPath<String>) -> Response {
    if non_owner_worker(&headers, "vault_order_hold_clear") {
        return err(StatusCode::FORBIDDEN, json!({"error": "a worker may not clear an order hold",
            "why": "the hold exists so the owner checks the merchant before any retry"}));
    }
    let by = if is_worker_origin(&headers) {
        origin_name(&headers)
    } else {
        match owner_decider(&headers, "vault_order_hold_clear") {
            Ok(by) => by,
            Err(refused) => return refused,
        }
    };
    let home = amux_home();
    let mut holds = load_order_holds(&home);
    let before = holds.len();
    holds.retain(|h| h["id"].as_str() != Some(hid.as_str()));
    if holds.len() == before {
        return err(StatusCode::NOT_FOUND, json!({"error": "no such order hold"}));
    }
    if let Err(e) = save_order_holds(&home, &holds) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": format!("could not save order holds: {e}")}));
    }
    audit(&home, json!({"ts": now_f64(), "event": "order_hold_cleared", "hold": hid, "by": by}));
    tracing::info!(hold = %hid, by = %by, measured = true, n_considered = 1, verdict = "order_hold_cleared",
        "an uncertain order's hold was cleared");
    super::approval_cards::resolved("order_hold", &hid, "approved", &by, None).await;
    Json(json!({"ok": true})).into_response()
}

/// The owner looked and the hold stays: its card closes, retries stay refused.
pub(crate) async fn keep_order_hold(headers: HeaderMap, hid: String, reason: Option<String>) -> Response {
    // The same rule as `clear_order_hold`: whoever may approve the card may reject it.
    if non_owner_worker(&headers, "vault_order_hold_keep") {
        return err(StatusCode::FORBIDDEN, json!({"error": "a worker may not decide an order hold"}));
    }
    let by = if is_worker_origin(&headers) {
        origin_name(&headers)
    } else {
        match owner_decider(&headers, "vault_order_hold_keep") {
            Ok(by) => by,
            Err(refused) => return refused,
        }
    };
    let home = amux_home();
    if !load_order_holds(&home).iter().any(|h| h["id"].as_str() == Some(hid.as_str())) {
        return err(StatusCode::NOT_FOUND, json!({"error": "no such order hold"}));
    }
    audit(&home, json!({"ts": now_f64(), "event": "order_hold_kept", "hold": hid, "by": by}));
    tracing::info!(hold = %hid, by = %by, measured = true, n_considered = 1, verdict = "order_hold_kept",
        "the owner kept an uncertain order's hold");
    super::approval_cards::resolved("order_hold", &hid, "rejected", &by, reason).await;
    Json(json!({"ok": true, "kept": hid})).into_response()
}

/// An address that names a failed or abandoned checkout (a cancel_url, a
/// /payment-failed page). Read on the path, never the query.
fn failure_address(url: &str) -> bool {
    let p = page_of(url).to_ascii_lowercase();
    ["cancel", "fail", "declin", "error", "denied"].iter().any(|w| p.contains(w))
}

/// The page an address names, without its query or fragment: Stripe adds a
/// fragment as its form changes, which is not the page moving on.
fn page_of(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// How a submit ended, read from the page and its payment frames (AF-1831).
/// 12-12 20:39Z a Stripe Subscribe click showed no error in its first 6 s and
/// `amux order` printed "order submitted"; the checkout never completed. A
/// submit now counts only when the page confirms it: it moves to another page
/// or shows a confirmation heading. A refusal is `rejected`, and neither
/// within `wait` is `unconfirmed`, which the caller reports as a failure.
async fn order_outcome(
    cdp: &mut crate::integrations::browser::CdpClient,
    before: &str,
    allowed: &[String],
    wait: std::time::Duration,
) -> Value {
    let deadline = std::time::Instant::now() + wait;
    let (mut last, mut polls) = (json!({}), 0usize);
    loop {
        polls += 1;
        // A fresh connection each poll: a navigation ends the old one.
        let mut fresh = cdp.reopen().await.ok();
        let c = fresh.as_mut().unwrap_or(&mut *cdp);
        if let Ok(v) = c.eval(ORDER_OUTCOME_JS, 10).await {
            last = v;
        }
        let mut errors: Vec<String> = last["errors"].as_array().into_iter().flatten()
            .filter_map(|e| e.as_str().map(str::to_string)).collect();
        let mut fields: Vec<Value> = last["fields"].as_array().cloned().unwrap_or_default();
        let mut pending = json!({"challenges": last["challenges"], "submit_buttons": last["submit_buttons"], "dialogs": last["dialogs"]});
        if let Ok(frames) = c.attach_frames(std::time::Duration::from_millis(400)).await {
            for (sid, url) in &frames {
                if payment_frame_host(url, allowed).is_none() { continue; }
                if let Ok(v) = c.eval_in(sid, ORDER_OUTCOME_JS, 5).await {
                    fields.extend(v["fields"].as_array().cloned().unwrap_or_default());
                    errors.extend(v["errors"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(str::to_string)));
                    for k in ["challenges", "submit_buttons", "dialogs"] {
                        let more = v[k].as_array().cloned().unwrap_or_default();
                        if let Some(a) = pending[k].as_array_mut() { a.extend(more); } else if !more.is_empty() { pending[k] = json!(more); }
                    }
                }
            }
        }
        errors.sort();
        errors.dedup();
        let now = last["url"].as_str().unwrap_or("").to_string();
        let moved = !now.is_empty() && !before.is_empty() && page_of(&now) != page_of(before);
        // A REFUSAL OUTRANKS A NEW PAGE (land review F1): a checkout that
        // declines can redirect to its cancel or failure page, and that is a
        // move. In order: an error on the page or in a payment frame is
        // `rejected`; a success heading is `confirmed`, even one that also
        // says "you can cancel anytime" (land review F2); a failure heading
        // or a failure address is `rejected`; then a new page is `confirmed`.
        let success = last["success"].as_bool() == Some(true);
        let failed = last["failed"].as_bool() == Some(true) || failure_address(&now);
        // Only text naming a refusal rejects (12-23: Link's "Sign in" did).
        let (mut refusals, notices) = split_refusals(errors.iter().map(String::as_str));
        let outcome = decide_order_outcome(!refusals.is_empty(), success, failed, moved, !notices.is_empty(),
            std::time::Instant::now() >= deadline);
        if outcome == Some("rejected") && refusals.is_empty() {
            refusals.push(last["heading"].as_str().filter(|h| !h.is_empty()).unwrap_or("the page moved to a failure address").to_string());
        }
        if let Some(o) = outcome {
            return json!({"outcome": o, "url_after": now, "heading": last["heading"],
                "page_errors": refusals, "notices": notices, "fields": if o == "confirmed" { json!([]) } else { json!(fields) },
                "pending": if o == "uncertain" { pending } else { json!({}) }, "polls": polls});
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Click the submit button inside the first payment-provider frame that has
/// one (AF-1617). Returns the answer (None when no payment frame answered) and
/// how many payment frames it tried, for the log's n_considered.
async fn submit_in_payment_frames(
    cdp: &mut crate::integrations::browser::CdpClient,
    allowed: &[String],
    live: bool,
) -> (Option<Value>, usize) {
    let Ok(attached) = cdp.attach_frames(std::time::Duration::from_millis(600)).await else {
        return (None, 0);
    };
    let (mut last, mut tried) = (None, 0usize);
    // One entry per payment frame tried: which frame, and what it answered.
    // Run 30 logged only "no submit button found" for 11 frames, which could
    // not tell a frame with no button from one whose script never ran.
    let mut answers: Vec<String> = Vec::new();
    for (sid, url) in &attached {
        let Some(host) = payment_frame_host(url, allowed) else { continue };
        tried += 1;
        let page = url.split('?').next().unwrap_or("").rsplit('/').next().unwrap_or("").split('-').take(3).collect::<Vec<_>>().join("-");
        let mut r = match cdp.eval_in(sid, &live_script(FRAME_SUBMIT_JS, live), 30).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(host = %host, error = %e, verdict = "order_submit_frame_unreachable",
                    "submit: a payment frame did not run the submit script");
                answers.push(format!("{page}: unreachable"));
                continue;
            }
        };
        r["where"] = json!(host);
        answers.push(format!("{page}: {}", if r["submitted"].as_bool() == Some(true) { "submitted" }
            else { r["reason"].as_str().unwrap_or("no answer") }));
        if r["submitted"].as_bool() == Some(true) || r["located"].as_bool() == Some(true) {
            r["frames"] = json!(answers);
            return (Some(r), tried);
        }
        last = Some(r);
    }
    if let Some(l) = last.as_mut() {
        l["frames"] = json!(answers);
    }
    (last, tried)
}

/// What a fill result says about the form, read the same way by both callers.
/// A fill that typed nothing, or wrote a field that did not keep its value, is
/// not a filled form (GE-1121: "order form filled by the harness (fields: )"
/// exited 0 with nothing in the page).
pub(crate) struct FillOutcome {
    pub filled: Value,
    pub not_found: Value,
    pub mismatched: Value,
    pub complete: bool,
    pub why: String,
}

pub(crate) fn fill_outcome(r: &Value) -> FillOutcome {
    let filled = r.get("filled").cloned().filter(Value::is_array).unwrap_or(json!([]));
    let not_found = r.get("not_found").cloned().filter(Value::is_array).unwrap_or(json!([]));
    let mismatched = r.get("mismatched").cloned().filter(Value::is_array).unwrap_or(json!([]));
    let n_filled = filled.as_array().map_or(0, Vec::len);
    let n_bad = mismatched.as_array().map_or(0, Vec::len);
    let why = if n_filled == 0 && n_bad == 0 {
        "no payment field on this page took a value: the form was not filled. Payment iframes are reached only when served by a payment provider (frames, frames_skipped); check payment_iframes and not_found".to_string()
    } else if n_bad > 0 {
        let keys: Vec<&str> = mismatched.as_array().into_iter().flatten()
            .filter_map(|m| m["key"].as_str()).collect();
        format!("{} field(s) did not keep the value written to them ({}): the form is not correctly filled", n_bad, keys.join(", "))
    } else {
        String::new()
    };
    FillOutcome { filled, not_found, mismatched, complete: why.is_empty(), why }
}

/// The money gate, shared by `fill` and `complete_order`: the item's rules,
/// then its spending limits, then the approval threshold, then the atomic
/// check-and-record in the spend ledger (vault_spend.rs). `Ok` carries the
/// ledger id of the recorded charge; `Err` is the response to return, already
/// audited and logged.
#[allow(clippy::too_many_arguments)]
fn gate_charge(home: &Path, id: &str, item: &Value, session: &str, amount: f64, currency: &str,
    merchant: &str, purpose: &str, path: &str, base_audit: &Value) -> Result<Reserved, Box<Response>> {
    let (mut approval, mut approval_target): (Option<Value>, String) = (None, String::new());
    let refuse_limit = |b: &super::vault_spend::Breach| {
        let mut a = base_audit.clone();
        a["decision"] = json!("refused_spend_limit");
        a["window"] = json!(b.window);
        a["limit_usd"] = json!(b.limit_usd);
        a["spent_usd"] = json!(b.spent_usd);
        audit(home, a);
        tracing::warn!(item = %id, session = %session, amount, merchant = %merchant, window = b.window,
            limit_usd = b.limit_usd, spent_usd = b.spent_usd, path, measured = true, n_considered = 1,
            verdict = "vault_spend_limit_exceeded",
            "vault charge refused: it would exceed the card's spending limit (values not logged)");
        err(StatusCode::FORBIDDEN, b.body(id))
    };
    let decision = decide(item, amount, currency);
    if let SpendDecision::Refused(why) = &decision {
        let mut a = base_audit.clone();
        a["decision"] = json!("refused");
        a["why"] = json!(why);
        audit(home, a);
        return Err(Box::new(err(StatusCode::FORBIDDEN, json!({"ok": false, "error": why}))));
    }
    // A spending limit is a hard cap: check it before an approval is spent or
    // requested, so the owner is never asked to approve what a limit refuses.
    if let Some(b) = super::vault_spend::check(home, item, amount) {
        return Err(Box::new(refuse_limit(&b)));
    }
    if let SpendDecision::NeedsApproval { limit } = decision {
        let target = spend_target(id, amount, merchant);
        // A remembered decision for exactly this worker and merchant, up to
        // the amount the owner approved, answers it without a grant
        // (governance PR 12). The spending limits above still applied.
        // take_allowance CONSUMES a one-shot approval: call it exactly once.
        // The record is kept so a charge whose card provably reached no field
        // can give it back (give_back_approval).
        approval = super::grants::take_allowance_record(home, session, &target);
        approval_target = target.clone();
        let allowed_once = approval.is_some();
        let remembered = (!allowed_once).then(|| {
            super::approval_cards::standing_use_sync("grant", session, &super::approval_cards::grant_key(merchant),
                Some(amount), &format!("grant:standing:{merchant}"), &format!("{currency} {amount:.2} at {merchant}: {purpose}"))
        }).flatten();
        if let Some(sa) = remembered {
            let mut a = base_audit.clone();
            a["decision"] = json!("standing_approval");
            a["standing_approval"] = json!(sa);
            audit(home, a);
        }
        if !allowed_once && remembered.is_none() {
            let view = public_view(item);
            let summary = format!(
                "{session} wants to charge {currency} {amount:.2} to {} ending {} at {merchant}: {purpose} (rule: approval above ${limit:.0})",
                view["brand"].as_str().unwrap_or("card"), view["last4"].as_str().unwrap_or("????"));
            let grant = super::grants::create_grant(home, "vault_spend", session, &summary, json!({
                "origin": session, "target": target, "item": id, "amount_usd": amount,
                "currency": currency, "merchant": merchant, "purpose": purpose,
            }));
            if let Some(g) = &grant {
                super::approval_cards::file_spawn(super::approval_cards::Ask {
                    kind: "grant",
                    item_id: g.clone(),
                    requester: session.to_string(),
                    title: format!("Approve {session}'s charge of {currency} {amount:.2} at {merchant}"),
                    question: format!("Let {session} charge {currency} {amount:.2} at {merchant} ({purpose})?"),
                    unblocks: format!("Approving opens exactly this one charge; {session} retries it once."),
                    desc: summary.clone(),
                    ask_type: "budget",
                    expires_at: Some(crate::config::now_f64() + 3600.0),
                    meta: json!({"key": super::approval_cards::grant_key(merchant), "amount_usd": amount,
                        "merchant": merchant, "currency": currency}),
                });
            }
            let mut a = base_audit.clone();
            a["decision"] = json!("needs_approval");
            a["grant"] = json!(grant);
            audit(home, a);
            tracing::warn!(item = %id, session = %session, amount, merchant = %merchant, path,
                measured = true, n_considered = 1, verdict = "vault_spend_needs_approval",
                "vault charge above the item's limit; owner approval requested");
            return Err(Box::new(err(StatusCode::FORBIDDEN, json!({
                "ok": false, "requires_approval": true, "grant_id": grant, "limit_usd": limit,
                "error": format!("a charge of {amount:.2} {currency} is above this card's ${limit:.0} limit and needs the owner's explicit approval"),
                "next": "the owner approves it in the dashboard (Grants). Then retry this exact request (same amount and merchant) once; the approval is single-use and expires in 1h.",
            }))));
        }
    }
    let charge = super::vault_spend::Charge { amount_usd: amount, merchant, purpose, session, path };
    let reserved = |spend: String| Reserved { spend, approval: approval.clone(), target: approval_target.clone() };
    let unused = reserved(String::new());
    match super::vault_spend::reserve(home, item, &charge) {
        Ok(spend) => Ok(reserved(spend)),
        Err(super::vault_spend::ReserveError::Limit(b)) => {
            give_back_approval(home, session, &unused, "the spend was refused before any page was touched", &mut json!({}));
            Err(Box::new(refuse_limit(&b)))
        }
        Err(super::vault_spend::ReserveError::Io(e)) => {
            give_back_approval(home, session, &unused, "the spend ledger could not be written", &mut json!({}));
            let mut a = base_audit.clone();
            a["decision"] = json!("refused_ledger_unwritable");
            a["why"] = json!(e);
            audit(home, a);
            tracing::warn!(item = %id, session = %session, error = %e, measured = true, n_considered = 1,
                verdict = "vault_spend_ledger_unwritable",
                "vault charge refused: the spend ledger could not be written, so the limits cannot be enforced");
            Err(Box::new(err(StatusCode::SERVICE_UNAVAILABLE, json!({"ok": false,
                "error": format!("the spend ledger could not be written ({e}); no charge goes through unrecorded")}))))
        }
    }
}

/// A worker asks amux to put a vault card into its amux browser page for a
/// stated charge. The rules decide; the number never comes back.
async fn fill(headers: HeaderMap, AxPath(id): AxPath<String>, Json(body): Json<Value>) -> Response {
    let home = amux_home();
    let session = body["session"].as_str().map(str::to_string).unwrap_or_else(|| origin_name(&headers));
    if let Some(item) = load_items(&home).into_iter().find(|i| i["id"].as_str() == Some(id.as_str())) {
        if item["kind"].as_str() == Some("login") {
            return fill_login(&home, &id, &item, &session, &body).await;
        }
    }
    let amount = body["amount_usd"].as_f64().unwrap_or(f64::NAN);
    let currency = body["currency"].as_str().unwrap_or("USD").to_string();
    let merchant = body["merchant"].as_str().unwrap_or("").trim().to_string();
    let purpose = body["purpose"].as_str().unwrap_or("").trim().to_string();
    if merchant.is_empty() || purpose.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({"error": "merchant and purpose are required",
            "why": "they are what the owner reads when approving, and what the audit line records"}));
    }
    let items = load_items(&home);
    let Some(item) = items.iter().find(|i| i["id"].as_str() == Some(id.as_str())).cloned() else {
        return err(StatusCode::NOT_FOUND, json!({"error": "no such vault item"}));
    };
    let base_audit = json!({"ts": now_f64(), "event": "fill", "item": id, "session": session,
        "amount_usd": amount, "currency": currency, "merchant": merchant, "purpose": purpose});
    if let Some(r) = refuse_if_held(&home, &merchant, &session, &base_audit) {
        return r;
    }
    let reserved = match gate_charge(&home, &id, &item, &session, amount, &currency, &merchant, &purpose, "fill", &base_audit) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let spend = reserved.spend.clone();
    // Fill the worker's own amux browser page.
    let f = &item["fields"];
    let yy: String = f["exp_year"].as_str().unwrap_or("").chars().rev().take(2).collect::<Vec<_>>().into_iter().rev().collect();
    let values = json!({
        "number": f["number"], "exp": format!("{}/{}", f["exp_month"].as_str().unwrap_or(""), yy),
        "exp_month": f["exp_month"], "exp_year": f["exp_year"], "cvc": f["cvc"], "name": f["name"],
        "address": f["address"], "city": f["city"], "state": f["state"], "zip": f["zip"],
        "country": f["country"], "email": f["email"],
    });
    let mut reached_page = true;
    let result = match super::browser::connect_session(&session, None).await {
        Ok((_page, mut cdp)) => fill_with_frames(&mut cdp, &values, &payment_frame_hosts()).await.map_err(|e| e.to_string()),
        Err(_) => {
            reached_page = false;
            Err(format!("no amux browser page for session '{session}': open the checkout with /api/browser/start first"))
        }
    };
    let mut a = base_audit;
    a["spend"] = json!(spend);
    match result {
        Ok(r) => {
            let o = fill_outcome(&r);
            release_if_nothing_typed(&home, &spend, &o, &mut a);
            restore_approval_if_no_field(&home, &session, &reserved, &o, &mut a);
            a["decision"] = json!(if o.complete { "filled" } else { "fill_incomplete" });
            a["filled"] = o.filled.clone();
            a["not_found"] = o.not_found.clone();
            a["mismatched"] = o.mismatched.clone();
            a["page"] = r.get("url").cloned().unwrap_or(Value::Null);
            audit(&home, a);
            if !o.complete {
                tracing::warn!(item = %id, session = %session, amount, merchant = %merchant,
                    filled = %o.filled, not_found = %o.not_found, mismatched = %o.mismatched,
                    measured = true, n_considered = 1, verdict = "vault_fill_incomplete",
                    "vault card fill did not fill the form (values not logged)");
                return err(StatusCode::UNPROCESSABLE_ENTITY, json!({"ok": false, "error": o.why,
                    "filled": o.filled, "not_found": o.not_found, "mismatched": o.mismatched,
                    "payment_iframes": r.get("payment_iframes"), "frames": r.get("frames"),
                    "frames_skipped": r.get("frames_skipped"), "page": r.get("url")}));
            }
            tracing::info!(item = %id, session = %session, amount, merchant = %merchant,
                measured = true, n_considered = 1, verdict = "vault_card_filled",
                "vault card filled into the worker's page (values not logged)");
            Json(json!({"ok": true, "filled": o.filled, "not_found": o.not_found,
                "payment_iframes": r.get("payment_iframes"),
                "frames": r.get("frames"),
                "note": "values were typed into the page by amux and are not returned. Card fields inside a payment provider's iframe are filled there (frames); anything unreached shows up in not_found."}))
                .into_response()
        }
        Err(e) => {
            a["decision"] = json!("fill_failed");
            a["why"] = json!(e);
            if !reached_page {
                super::vault_spend::release(&home, &spend, "no browser page: the card never reached a page");
                a["spend_released"] = json!(true);
                give_back_approval(&home, &session, &reserved, "no browser page: the card never reached a page", &mut a);
            }
            audit(&home, a);
            err(StatusCode::BAD_GATEWAY, json!({"ok": false, "error": e}))
        }
    }
}

/// A fill that typed no field cannot have moved money, so its reservation is
/// released. Any field typed keeps the charge counted: amux cannot see whether
/// the checkout was submitted afterwards, and over-counting is the safe side.
fn release_if_nothing_typed(home: &Path, spend: &str, o: &FillOutcome, a: &mut Value) {
    if o.filled.as_array().is_none_or(Vec::is_empty) {
        super::vault_spend::release(home, spend, "the fill typed no field");
        a["spend_released"] = json!(true);
    }
}

/// What the money gate handed out: the spend ledger id, and the owner's
/// one-shot approval it used, if it used one.
pub(crate) struct Reserved {
    pub spend: String,
    pub approval: Option<Value>,
    pub target: String,
}

/// True only when the card provably reached no field: nothing kept a value
/// and nothing was written that failed to keep one. A payment frame whose
/// script ran but found no field holds no card in any field.
pub(crate) fn card_reached_no_field(o: &FillOutcome) -> bool {
    o.filled.as_array().is_none_or(Vec::is_empty) && o.mismatched.as_array().is_none_or(Vec::is_empty)
}

/// Give the owner's one-shot approval back after a charge that cannot have
/// moved money (12-23: a fill on a checkout whose card form Link had hidden
/// filled nothing, read "not found: number, exp, cvc", and still spent the
/// approval, so the owner approved the same charge twice). Called only when
/// the card never reached a page or a field. The record goes back as it was,
/// so the approval's expiry does not move.
fn give_back_approval(home: &Path, session: &str, r: &Reserved, why: &str, a: &mut Value) {
    let Some(doc) = &r.approval else { return };
    super::grants::restore_allowance(home, session, &r.target, doc);
    a["approval_restored"] = json!(true);
    tracing::info!(session = %session, target = %r.target, grant = %doc["grant"], why = %why,
        measured = true, n_considered = 1, verdict = "vault_approval_restored",
        "the owner's one-shot approval was given back: the card reached no field");
}

/// After a fill: give the approval back when the card reached no field.
fn restore_approval_if_no_field(home: &Path, session: &str, r: &Reserved, o: &FillOutcome, a: &mut Value) {
    if card_reached_no_field(o) {
        give_back_approval(home, session, r, "the fill put the card in no field", a);
    }
}

/// JS that navigates a checkout flow: detects the current page type (product,
/// cart, checkout) and advances to the next step. Returns a JSON object
/// describing what it did and what page it ended on.
fn checkout_navigate_script(quantity: u64) -> String {
    format!(
        r#"(async () => {{
  const sleep = ms => new Promise(r => setTimeout(r, ms));
  const result = {{ steps: [], page_type: "unknown", url: location.href }};

  // Detect page type by looking for known patterns
  const hasCheckoutForm = !!document.querySelector(
    '[autocomplete="cc-number"], input[name*="cardnumber" i], #payment, .wc-credit-card-form, .payment_methods'
  );
  const hasCartTable = !!document.querySelector('.woocommerce-cart-form, .cart_totals, [class*="cart-item"]');
  const hasTicketForm = !!document.querySelector(
    '#tribe-tickets__tickets-form, .tribe-tickets__tickets-form, [class*="ticket-form"], .eventbrite-widget'
  );
  const hasBuyButton = !!document.querySelector(
    'button[class*="checkout"], .checkout-button, a[href*="checkout"], .wc-proceed-to-checkout'
  );

  if (hasCheckoutForm) {{
    result.page_type = "checkout";
    result.steps.push("already on checkout page");
    return result;
  }}

  if (hasCartTable) {{
    result.page_type = "cart";
    result.steps.push("on cart page, looking for checkout button");
    const checkoutBtn = document.querySelector(
      '.checkout-button, a[href*="checkout"], .wc-proceed-to-checkout a, a.checkout-button'
    );
    if (checkoutBtn) {{
      checkoutBtn.click();
      result.steps.push("clicked proceed to checkout");
      await sleep(3000);
      result.url = location.href;
      result.page_type = "checkout";
      return result;
    }}
    result.steps.push("no checkout button found on cart");
    return result;
  }}

  if (hasTicketForm) {{
    result.page_type = "ticket_form";
    // Set quantity
    const qtyInput = document.querySelector(
      'input[type="number"][id*="quantity"], input[type="number"][class*="quantity"]'
    );
    if (qtyInput) {{
      const nativeSet = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
      qtyInput.focus();
      nativeSet.set.call(qtyInput, '{qty}');
      qtyInput.dispatchEvent(new Event('input', {{ bubbles: true }}));
      qtyInput.dispatchEvent(new Event('change', {{ bubbles: true }}));
      qtyInput.blur();
      result.steps.push("set ticket quantity to {qty}");
    }}

    // Click "Get Tickets" or similar submit button
    const submitBtn = document.querySelector(
      'button[type="submit"]:not([disabled]), .tribe-tickets__buy button, button[class*="submit"]'
    );
    const allButtons = [...document.querySelectorAll('button')];
    const getTicketsBtn = submitBtn || allButtons.find(b =>
      /get tickets|buy|add to cart|purchase/i.test(b.textContent)
    );
    if (getTicketsBtn) {{
      getTicketsBtn.click();
      result.steps.push("clicked: " + (getTicketsBtn.textContent || "").trim().slice(0, 40));
      // Wait for navigation or AJAX
      await sleep(3000);
      result.url = location.href;

      // Check if we ended up on cart or checkout
      if (location.href.includes('/cart') || location.href.includes('/basket')) {{
        result.page_type = "cart";
        // Auto-proceed to checkout from cart
        await sleep(1000);
        const checkoutBtn2 = document.querySelector(
          '.checkout-button, a[href*="checkout"], .wc-proceed-to-checkout a'
        );
        if (checkoutBtn2) {{
          checkoutBtn2.click();
          result.steps.push("auto-proceeded to checkout from cart");
          await sleep(3000);
          result.url = location.href;
          result.page_type = "checkout";
        }}
      }} else if (location.href.includes('/checkout')) {{
        result.page_type = "checkout";
      }}
    }} else {{
      result.steps.push("no submit button found on ticket form");
    }}
    return result;
  }}

  // Generic product page: look for add-to-cart
  const addBtn = document.querySelector(
    'button[name="add-to-cart"], .single_add_to_cart_button, button[class*="add-to-cart"]'
  );
  if (addBtn) {{
    result.page_type = "product";
    addBtn.click();
    result.steps.push("clicked add to cart");
    await sleep(3000);
    result.url = location.href;
  }}

  return result;
}})()
"#,
        qty = quantity
    )
}

/// A worker asks the harness to complete the order on the page it is looking
/// at. The worker never names a vault item or touches any credential API; it
/// states the charge and the harness resolves the rest. This is the seam that
/// keeps the model out of the credential loop: the worker's action is "complete
/// my order" and the harness's action is "apply the vault item's fields."
///
/// When `url` is provided, the harness drives the entire flow: it starts a
/// browser, navigates to the URL, walks through the checkout (add to cart,
/// proceed to checkout), fills all fields from the vault, and optionally
/// submits. The worker only supplies intent (amount, merchant, purpose) and
/// never touches a form. This is the Rye/Pattern-2 approach: the model is
/// completely out of the browser loop for purchases.
///
/// Resolves the FIRST active vault item (there is typically one card). If
/// multiple items exist, `item_name` narrows it.
async fn complete_order(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let home = amux_home();
    let session = body["session"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| origin_name(&headers));
    let amount = body["amount_usd"].as_f64().unwrap_or(f64::NAN);
    let currency = body["currency"].as_str().unwrap_or("USD").to_string();
    let merchant = body["merchant"].as_str().unwrap_or("").trim().to_string();
    let purpose = body["purpose"].as_str().unwrap_or("").trim().to_string();
    let item_name = body["item_name"].as_str().unwrap_or("").trim().to_lowercase();
    let url = body["url"].as_str().unwrap_or("").trim().to_string();
    let quantity = body["quantity"].as_u64().unwrap_or(1).max(1);
    let auto_submit = body["auto_submit"].as_bool().unwrap_or(false);
    let dry_run = body["dry_run"].as_bool().unwrap_or(false);
    let profile = body["profile"].as_str().unwrap_or("default").to_string();
    let ticket_label = body["ticket_label"].as_str().unwrap_or("").trim().to_string();
    if merchant.is_empty() || purpose.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({"error": "merchant and purpose are required"}),
        );
    }
    if dry_run && auto_submit {
        return err(StatusCode::BAD_REQUEST, json!({"ok": false, "error": "dry_run and auto_submit exclude each other"}));
    }
    // AF-1831: a url that is not a web address is refused before any spend.
    // On 12-12 a caller passed a log line as its url; the navigation to it
    // went nowhere and the run filled whatever page the browser already held.
    if !url.is_empty() && !(url.starts_with("https://") || url.starts_with("http://")) {
        tracing::warn!(session = %session, merchant = %merchant, measured = true, n_considered = 1,
            verdict = "order_url_not_web", "complete-order refused: url is not an http(s) address");
        return err(StatusCode::BAD_REQUEST, json!({"ok": false,
            "error": "url must be an http(s) address of the checkout or product page"}));
    }
    if !ticket_label.is_empty() && url.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({"ok": false,
            "error": "a ticket label picks a ticket on the event page, so it needs --url; on a page you already walked to checkout, leave it out"}));
    }
    let items = load_items(&home);
    let Some(item) = pick_order_item(&items, &item_name).cloned() else {
        // Which active payment items exist, by id and name (never a value),
        // so a caller that named the wrong one can name the right one.
        let available: Vec<Value> = items.iter().filter(|i| order_item_usable(i))
            .map(|i| json!({"id": i["id"], "name": i["name"]})).collect();
        tracing::warn!(session = %session, item = %item_name, n_considered = items.len(), measured = true,
            available = available.len(), verdict = "order_item_not_found",
            "complete-order: no active payment item matches the requested id or name");
        return err(
            StatusCode::NOT_FOUND,
            json!({"error": if item_name.is_empty() { "no active vault item found".to_string() }
                       else { format!("no active vault item has the id or a name containing '{item_name}'") },
                   "available": available,
                   "hint": "--item takes an item id (vlt_...) or part of its name; the owner activates items from the dashboard"}),
        );
    };
    let id = item["id"].as_str().unwrap_or("").to_string();
    let base_audit = json!({"ts": now_f64(), "event": "complete_order", "item": id,
        "session": session, "amount_usd": amount, "currency": currency,
        "merchant": merchant, "purpose": purpose, "url": url, "dry_run": dry_run});
    if let Some(r) = refuse_if_held(&home, &merchant, &session, &base_audit) {
        return r;
    }
    let reserved = match gate_charge(&home, &id, &item, &session, amount, &currency, &merchant, &purpose, "complete_order", &base_audit) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let spend = reserved.spend.clone();

    // If a URL is provided, drive the full checkout flow server-side
    let cdp_result = if !url.is_empty() {
        checkout_with_url(&home, &session, &url, &profile, quantity, &ticket_label).await
    } else {
        // Legacy path: this session's own browser only (AF-1831), never the
        // only running browser, which can be another session's checkout.
        if crate::integrations::browser::owned_port_for_session(&session).is_none() {
            tracing::warn!(session = %session, measured = true, n_considered = 1,
                verdict = "order_no_own_browser", "complete-order: session has no browser of its own");
            Err(format!(
                "session '{session}' has no browser of its own: pass a 'url' to let the harness \
                 drive one, or start a browser for this session and navigate to the checkout page first"
            ))
        } else {
        match super::browser::connect_session(&session, None).await {
            Ok((_page, cdp)) => Ok(cdp),
            Err(_) => Err(format!(
                "no browser page for session '{session}': pass a 'url' to let the harness \
                 drive the browser, or navigate to the checkout page first"
            )),
        }
        }
    };

    let mut cdp = match cdp_result {
        Ok(cdp) => cdp,
        Err(e) => {
            let mut a = base_audit;
            a["decision"] = json!("browser_failed");
            a["why"] = json!(e);
            a["spend"] = json!(spend);
            a["spend_released"] = json!(true);
            super::vault_spend::release(&home, &spend, "no browser page: the card never reached a page");
            give_back_approval(&home, &session, &reserved, "no browser page: the card never reached a page", &mut a);
            audit(&home, a);
            return err(StatusCode::BAD_GATEWAY, json!({"ok": false, "error": e}));
        }
    };

    let f = &item["fields"];
    let yy: String = f["exp_year"]
        .as_str()
        .unwrap_or("")
        .chars()
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let values = json!({
        "number": f["number"],
        "exp": format!("{}/{}", f["exp_month"].as_str().unwrap_or(""), yy),
        "exp_month": f["exp_month"], "exp_year": f["exp_year"],
        "cvc": f["cvc"], "name": f["name"],
        "address": f["address"], "city": f["city"], "state": f["state"],
        "zip": f["zip"], "country": f["country"], "email": f["email"],
    });
    // Link's "Confirm it's you" step hides the card form; step past it first.
    let link_gate = pass_link_gate(&mut cdp, &payment_frame_hosts()).await;
    if link_gate["gate"] == true {
        tracing::info!(session = %session, clicked = %link_gate["clicked"], cleared = %link_gate["cleared"],
            place = %link_gate["where"], measured = true, n_considered = link_gate["documents"].as_u64().unwrap_or(0),
            verdict = "order_link_gate", "the checkout showed Link's confirm step; clicked Pay without Link where found");
        // The card frames mount only after the click: give them time
        // before the fill attaches to them (AF-1948 addendum).
        if link_gate["clicked"] == true {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
    }
    // A CAPTCHA, or a form inside an own-site frame, is read before the fill
    // and reported if the fill falls short (12-23: hCaptcha before an
    // Eventbrite checkout). Nothing here clicks or types.
    let blockers = scan_order_page(&mut cdp, &payment_frame_hosts()).await;
    if blockers["captcha"].as_array().is_some_and(|c| !c.is_empty()) {
        tracing::warn!(session = %session, captcha = %blockers["captcha"], measured = true, n_considered = 1,
            verdict = "order_captcha_showing", "a CAPTCHA is on show; amux never solves one");
    }
    let fill_result = fill_with_frames(&mut cdp, &values, &payment_frame_hosts())
        .await
        .map_err(|e| e.to_string());

    // Optionally click submit/place-order
    let fill_complete = fill_result.as_ref().map(|r| fill_outcome(r).complete).unwrap_or(false);
    let submit_result = if auto_submit || dry_run {
        if fill_complete {
            let top = cdp.eval(&live_script(PAGE_SUBMIT_JS, !dry_run), 30).await.ok();
            let mut tried = 1usize;
            let hit = |t: &Value| t["submitted"].as_bool() == Some(true) || t["located"].as_bool() == Some(true);
            let r = if top.as_ref().is_some_and(hit) {
                top.map(|mut t| {
                    if t["where"].is_null() { t["where"] = json!("page"); }
                    t
                })
            } else {
                // AF-1617: Stripe's hosted checkout keeps its Subscribe button
                // inside the js.stripe.com payment frame, out of the page's reach.
                // A fresh connection per attempt: the fill's frames may have
                // been rebuilt since (run 30: Stripe re-mounted its card frame
                // after the country was set, and every cached frame answered
                // "no submit button"). Up to 3 attempts, 2 s apart.
                let mut found: Option<Value> = None;
                // Every attempt's per-frame answers, so the list covers the
                // same population as n_considered (land review F1).
                let mut all_frames: Vec<Value> = Vec::new();
                for attempt in 0..3 {
                    if attempt > 0 {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                    let (f, n) = match cdp.reopen().await {
                        Ok(mut fresh) => submit_in_payment_frames(&mut fresh, &payment_frame_hosts(), !dry_run).await,
                        Err(e) => {
                            tracing::warn!(error = %e, verdict = "order_submit_reopen_failed", "submit: could not open a fresh connection; using the fill's");
                            submit_in_payment_frames(&mut cdp, &payment_frame_hosts(), !dry_run).await
                        }
                    };
                    tried += n;
                    if let Some(fs) = f.as_ref().and_then(|v| v["frames"].as_array()) {
                        all_frames.extend(fs.iter().map(|x| json!(format!("attempt {}: {}", attempt + 1, x.as_str().unwrap_or("?")))));
                    }
                    let done = f.as_ref().is_some_and(hit);
                    found = f.or(found);
                    if done {
                        break;
                    }
                }
                if let Some(v) = found.as_mut() {
                    v["frames"] = json!(all_frames);
                }
                found.or(top)
            };
            let mut r = r.unwrap_or_else(|| json!({"submitted": false, "reason": "the submit step did not run"}));
            // What the form said at the click, split: a refusal rejects, a
            // notice (Link's "Use Link to check out / Sign in") does not, and
            // the page is then watched like any other submit (12-23).
            let (refusals, notices) = split_refusals(strs(&r["errors"]));
            r["errors"] = json!(refusals);
            if !notices.is_empty() {
                r["notices"] = json!(notices);
            }
            let refused_at_click = !refusals.is_empty();
            if r["submitted"].as_bool() == Some(true) && !refused_at_click {
                let before = fill_result.as_ref().ok().and_then(|f| f["url"].as_str()).unwrap_or("").to_string();
                let o = order_outcome(&mut cdp, &before, &payment_frame_hosts(), std::time::Duration::from_secs(45)).await;
                if o["outcome"] == "rejected" {
                    r["errors"] = o["page_errors"].clone();
                    r["fields"] = o["fields"].clone();
                }
                if o["outcome"] == "uncertain" {
                    r["fields"] = o["fields"].clone();
                    r["pending"] = o["pending"].clone();
                    r["notices"] = o["notices"].clone();
                    let hold = record_order_hold(&home, &id, amount, &merchant, &session, &o);
                    tracing::warn!(item = %id, session = %session, merchant = %merchant, hold = %hold,
                        url_after = %o["url_after"], heading = %o["heading"], notices = %o["notices"],
                        measured = true, n_considered = 1, verdict = "order_submit_uncertain",
                        "submit clicked; the page proved neither a payment nor a refusal. A retry at this merchant is held for the owner");
                    r["hold"] = json!(hold);
                }
                tracing::info!(item = %id, session = %session, outcome = %o["outcome"], url_after = %o["url_after"],
                    heading = %o["heading"], page_errors = %o["page_errors"], pending = %o["pending"], fields = %o["fields"],
                    button = %r["button"], measured = true, n_considered = o["polls"].as_u64().unwrap_or(0),
                    verdict = "order_submit_outcome", "what the page showed after the submit (values not logged)");
                r["outcome"] = o["outcome"].clone();
                r["url_after"] = o["url_after"].clone();
                r["heading"] = o["heading"].clone();
            } else if r["submitted"].as_bool() == Some(true) {
                r["outcome"] = json!("rejected");
            }
            tracing::info!(item = %id, session = %session, submitted = r["submitted"].as_bool().unwrap_or(false),
                place = %r["where"].as_str().unwrap_or("-"), reason = %r["reason"].as_str().unwrap_or(""),
                form_errors = %r["errors"], frames = %r["frames"],
                link_unticked = %r["link_unticked"], fields = %r["fields"],
                dry_run, measured = true, n_considered = tried, verdict = "order_submit",
                "order auto-submit (values not logged)");
            Some(r)
        } else {
            None
        }
    } else {
        None
    };

    let mut a = base_audit;
    a["spend"] = json!(spend);
    // A dry run ends with the card off the page. Its spend is given back only
    // once that is confirmed; otherwise it stays counted against the limits.
    let wiped = if dry_run {
        let at = fill_result.as_ref().ok().and_then(|f| f["url"].as_str()).unwrap_or("").to_string();
        let w = wipe_dry_run(&mut cdp, &at).await;
        match &w {
            Ok(()) => {
                super::vault_spend::release(&home, &spend, "dry run: nothing was submitted and the form was cleared");
                a["spend_released"] = json!(true);
                tracing::info!(item = %id, session = %session, measured = true, n_considered = 1, verdict = "order_dry_run_cleared",
                    "dry run: the filled page was cleared and its spend given back");
            }
            Err(why) => tracing::warn!(item = %id, session = %session, why = %why, measured = true, n_considered = 1,
                verdict = "order_dry_run_not_cleared", "dry run: the page could not be confirmed clear, so its spend stays counted"),
        }
        Some(w)
    } else {
        None
    };
    match fill_result {
        Ok(r) => {
            let o = fill_outcome(&r);
            if wiped.is_none() {
                release_if_nothing_typed(&home, &spend, &o, &mut a);
            }
            restore_approval_if_no_field(&home, &session, &reserved, &o, &mut a);
            a["decision"] = json!(if o.complete { "filled" } else { "fill_incomplete" });
            a["filled"] = o.filled.clone();
            a["not_found"] = o.not_found.clone();
            a["mismatched"] = o.mismatched.clone();
            a["page"] = r.get("url").cloned().unwrap_or(Value::Null);
            if let Some(ref sr) = submit_result {
                a["submit"] = sr.clone();
            }
            let approval_restored = a["approval_restored"].as_bool() == Some(true);
            audit(&home, a);
            if !o.complete {
                tracing::warn!(item = %id, session = %session, amount, merchant = %merchant,
                    filled = %o.filled, not_found = %o.not_found, mismatched = %o.mismatched,
                    auto_submit, approval_restored, measured = true, n_considered = 1, verdict = "order_fill_incomplete",
                    "order form NOT filled by the harness; nothing was submitted (values not logged)");
                let mut body = json!({"ok": false, "error": o.why,
                    "filled": o.filled, "not_found": o.not_found, "mismatched": o.mismatched,
                    "payment_iframes": r.get("payment_iframes"), "frames": r.get("frames"),
                    "frames_skipped": r.get("frames_skipped"), "page": r.get("url"),
                    "submitted": false, "approval_restored": approval_restored});
                if link_gate["gate"] == true {
                    tracing::warn!(session = %session, clicked = %link_gate["clicked"], measured = true, n_considered = 1,
                        verdict = "order_link_gate_blocked", "Link's confirm step kept the card form hidden; manual steps returned");
                    body["link_gate"] = link_gate.clone();
                    body["error"] = json!(format!("the checkout is showing Link's \"Confirm it's you\" step, which hides the card form ({})", o.why));
                    body["manual_steps"] = json!(LINK_GATE_STEPS);
                    body["verdict"] = json!("order_link_gate_blocked");
                }
                let captcha = blockers["captcha"].as_array().cloned().unwrap_or_default();
                let frames_with_forms = strs(&blockers["form_frames"]).into_iter()
                    .filter(|s| s.starts_with("http")).map(str::to_string).collect::<Vec<_>>();
                if !captcha.is_empty() {
                    tracing::warn!(session = %session, captcha = %json!(captcha), measured = true, n_considered = 1,
                        verdict = "order_captcha_blocked", "a CAPTCHA kept the payment form out of reach; hand-off steps returned");
                    body["captcha"] = json!(captcha);
                    body["error"] = json!(format!("a CAPTCHA is showing ({}); amux does not solve CAPTCHAs, so the payment form was not reached ({})",
                        strs(&json!(captcha)).join(", "), o.why));
                    body["manual_steps"] = json!(CAPTCHA_STEPS);
                    body["verdict"] = json!("order_captcha_blocked");
                } else if !frames_with_forms.is_empty() && body["manual_steps"].is_null() {
                    tracing::warn!(session = %session, frames = ?frames_with_forms, measured = true, n_considered = frames_with_forms.len(),
                        verdict = "order_form_in_frame", "the form is inside an own-site frame the fill does not reach");
                    body["form_frames"] = json!(frames_with_forms);
                    body["manual_steps"] = json!([
                        format!("the form is inside a frame of the merchant's own site. Open that frame's address in your own amux browser: {}", frames_with_forms[0]),
                        "run amux order again WITHOUT --url, so it fills the page your browser is on".to_string(),
                    ]);
                    body["verdict"] = json!("order_form_in_frame");
                }
                // Say WHICH case this was (AF-1948), beside the raw lists.
                let case = classify_order_case(&blockers, &link_gate, card_reached_no_field(&o));
                tracing::warn!(session = %session, case, documents = %blockers["documents"], measured = true,
                    n_considered = blockers["documents"].as_u64().unwrap_or(0), verdict = "order_case",
                    "what kind of page kept the order from filling");
                body["case"] = json!(case);
                body["next"] = json!(order_case_next(case));
                body["page_scan"] = blockers.clone();
                return err(StatusCode::UNPROCESSABLE_ENTITY, body);
            }
            tracing::info!(item = %id, session = %session, amount, merchant = %merchant,
                measured = true, n_considered = 1, verdict = "order_completed",
                "order form filled by the harness (values not logged)");
            let mut resp = json!({"ok": true, "filled": o.filled, "not_found": o.not_found,
                "payment_iframes": r.get("payment_iframes"),
                "note": "the harness filled the order form. Values are not returned."});
            if let Some(sr) = submit_result {
                resp["submit"] = sr;
            }
            if let Some(w) = wiped {
                resp["dry_run"] = json!(true);
                resp["frames"] = r.get("frames").cloned().unwrap_or(Value::Null);
                resp["cleared"] = json!(w.is_ok());
                resp["spend_released"] = json!(w.is_ok());
                if let Err(why) = w { resp["not_cleared_why"] = json!(why); }
                resp["note"] = json!("dry run: nothing was submitted. Values are not returned.");
            }
            Json(resp).into_response()
        }
        Err(e) => {
            a["decision"] = json!("fill_failed");
            a["why"] = json!(e);
            audit(&home, a);
            err(StatusCode::BAD_GATEWAY, json!({"ok": false, "error": e}))
        }
    }
}

/// Stripe Checkout with Link and a prefilled email shows "Confirm it's you"
/// (a code sent to the customer) and hides the card form behind it, so every
/// card field read not_found (12-23). The page offers "Pay without Link", a
/// plain button that reveals the form; it carries no card data and charges
/// nothing, so it is clicked. Only a visible button, link or button-role
/// element whose WHOLE text is "Pay without Link" is clicked; "Pay with Link"
/// and the code inputs are never touched. The fill script then chooses Card
/// (AF-1617).
pub(crate) const LINK_GATE_JS: &str = r#"(async () => {
  const txt = e => (e.innerText || e.textContent || '').trim();
  const shown = e => { const r = e.getBoundingClientRect(); return r.width > 0 && r.height > 0; };
  const CONFIRM = /confirm it(['\u2019]s| is) you/i;
  const page = () => (document.body && document.body.innerText) || '';
  if (!CONFIRM.test(page()) && !/pay without link/i.test(page())) return { gate: false };
  const skip = [...document.querySelectorAll('button, a, [role="button"]')]
    .find(b => shown(b) && /^\s*pay without link\s*$/i.test(txt(b)));
  if (!skip) return { gate: true, clicked: false, cleared: false, reason: 'no "Pay without Link" button in this document' };
  skip.click();
  for (let i = 0; i < 30 && CONFIRM.test(page()); i++) await new Promise(r => setTimeout(r, 100));
  return { gate: true, clicked: true, cleared: !CONFIRM.test(page()) };
})()"#;

/// What a caller does by hand when the Link step could not be passed.
pub(crate) const LINK_GATE_STEPS: [&str; 4] = [
    "open the same checkout in your own amux browser: amux browser start <profile> <checkout url>",
    "click \"Pay without Link\" under the \"Confirm it's you\" prompt",
    "choose Card as the payment method",
    "run amux order again WITHOUT --url, so it fills the page your browser is on",
];

/// Step past Link's confirm prompt on the page, then in the payment frames.
/// Returns what it saw: `gate` (the prompt showed), `clicked`, `cleared`,
/// `where`, and `documents` (how many it read).
async fn pass_link_gate(cdp: &mut crate::integrations::browser::CdpClient, allowed: &[String]) -> Value {
    let mut seen = json!({"gate": false, "documents": 0});
    let mut docs = 0u64;
    if let Ok(v) = cdp.eval(LINK_GATE_JS, 10).await {
        docs += 1;
        if v["gate"] == true {
            seen = v;
            seen["where"] = json!("page");
            if seen["clicked"] == true {
                seen["documents"] = json!(docs);
                return seen;
            }
        }
    }
    if let Ok(frames) = cdp.attach_frames(std::time::Duration::from_millis(600)).await {
        for (sid, url) in &frames {
            let Some(host) = payment_frame_host(url, allowed) else { continue };
            let Ok(mut v) = cdp.eval_in(sid, LINK_GATE_JS, 10).await else { continue };
            docs += 1;
            if v["gate"] == true && (seen["gate"] != true || v["clicked"] == true) {
                v["where"] = json!(host);
                seen = v;
                if seen["clicked"] == true { break; }
            }
        }
    }
    seen["documents"] = json!(docs);
    seen
}

/// Pick a ticket type on an event page whose tickets each have their own
/// +/- stepper (12-23, Eventbrite: "Get tickets" opens a modal frame, one
/// stepper per ticket type, then "Continue"; there is no quantity input and
/// no add-to-cart for the generic script).
///
/// One short synchronous step per call, chosen by MODE, so no single
/// evaluate can hang: `find` (the row matching LABEL and the rows seen),
/// `open` (click the "Get tickets" opener), `plus` (one click on the row's +),
/// `continue` (the row's Continue / Check out). The live run on 12-23 timed
/// out after 40 s inside one long script with nothing to say which part.
/// Each step reads its document and that document's own-site frames; a
/// cross-site frame is reached by running the step inside it (pick_ticket).
/// Only steppers and those buttons are clicked: nothing is typed or paid.
pub(crate) const TICKET_STEP_JS: &str = r#"(() => {
  const LABEL = __LABEL__, MODE = __MODE__;
  const txt = e => (e.innerText || e.textContent || '').trim();
  const shown = e => { const r = e.getBoundingClientRect(); return r.width > 0 && r.height > 0; };
  const docs = () => { const out = [document];
    for (const f of document.querySelectorAll('iframe')) { try { if (f.contentDocument && f.contentDocument.body) out.push(f.contentDocument); } catch (e) {} }
    return out; };
  const PLUS = b => /increase|increment|plus|add (one|a |ticket)/i.test([b.getAttribute('aria-label'), b.getAttribute('data-testid'), b.title].join(' '))
    || /^\s*\+\s*$/.test(txt(b));
  const rows = () => { const out = [];
    for (const d of docs()) {
      const pluses = [...d.querySelectorAll('button')].filter(b => PLUS(b) && shown(b));
      for (const b of pluses) {
        // The row: the widest ancestor holding this + button and no other.
        let row = b;
        while (row.parentElement && row.parentElement !== d.body && pluses.filter(p => row.parentElement.contains(p)).length === 1) row = row.parentElement;
        // Its name: the first text leaf with words that is not a button.
        const leaf = [...row.querySelectorAll('*')].find(e => !e.children.length && e.tagName !== 'BUTTON' && /[a-z]{3}/i.test(txt(e)));
        const name = leaf ? txt(leaf) : (txt(row).split('\n').map(s => s.trim()).find(s => /[a-z]{3}/i.test(s)) || '');
        out.push({ doc: d, btn: b, row, name });
      }
    }
    return out; };
  const want = LABEL.toLowerCase();
  const find = () => { const rs = rows(); return rs.find(r => r.name.toLowerCase().includes(want)) || rs.find(r => txt(r.row).toLowerCase().includes(want)); };
  const labels = () => rows().map(r => r.name.slice(0, 60)).filter(Boolean).slice(0, 12);
  if (MODE === 'find') { const h = find(); return { found: !!h, ticket: h ? h.name.slice(0, 80) : null, labels: labels() }; }
  if (MODE === 'open') {
    const opener = [...document.querySelectorAll('button, a, [role="button"]')]
      .find(b => shown(b) && /^\s*((get|buy|reserve) (a )?tickets?|tickets|register|reserve a spot)\s*$/i.test(txt(b)));
    if (!opener) return { opened: null };
    opener.click();
    return { opened: txt(opener).slice(0, 40) };
  }
  if (MODE === 'plus') {
    const h = find();
    if (!h) return { clicked: false, reason: 'the ticket row is gone' };
    if (h.btn.disabled || h.btn.getAttribute('aria-disabled') === 'true') return { clicked: false, reason: 'the + button is disabled' };
    h.btn.click();
    return { clicked: true };
  }
  if (MODE === 'continue') {
    const h = find();
    const cont = [...(h ? h.doc : document).querySelectorAll('button, a, [role="button"]')]
      .find(b => shown(b) && !b.disabled && /^\s*(continue|check ?out|register|next|proceed( to checkout)?)\s*$/i.test(txt(b)));
    if (!cont) return { continued: null };
    cont.click();
    return { continued: txt(cont).slice(0, 40) };
  }
  return { error: 'unknown mode' };
})()"#;

pub(crate) fn ticket_step_script(label: &str, mode: &str) -> String {
    TICKET_STEP_JS.replacen("__LABEL__", &serde_json::to_string(label).unwrap_or_else(|_| "\"\"".into()), 1)
        .replacen("__MODE__", &serde_json::to_string(mode).unwrap_or_else(|_| "\"\"".into()), 1)
}

/// Where a ticket step runs: `None` is the page, `"ctx:<id>"` an isolated
/// world in a cross-site frame that shares the page's process, anything else
/// the session of an attached out-of-process frame.
async fn eval_on(cdp: &mut crate::integrations::browser::CdpClient, target: Option<&str>, js: &str, secs: u64) -> anyhow::Result<Value> {
    match target {
        None => cdp.eval(js, secs).await,
        Some(t) => match t.strip_prefix("ctx:").and_then(|n| n.parse::<i64>().ok()) {
            Some(ctx) => {
                let r = cdp.call_in(None, "Runtime.evaluate",
                    json!({"expression": js, "returnByValue": true, "awaitPromise": true, "contextId": ctx}),
                    std::time::Duration::from_secs(secs), None).await?;
                if let Some(ex) = r.get("exceptionDetails") {
                    anyhow::bail!("frame threw: {}", ex.pointer("/exception/description").and_then(Value::as_str)
                        .or_else(|| ex.get("text").and_then(Value::as_str)).unwrap_or("page threw"));
                }
                Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
            }
            None => cdp.eval_in(t, js, secs).await,
        },
    }
}

/// Cross-site frames that run in the page's own process (no site
/// isolation), each with an isolated world a step can run in: the page
/// script cannot read them and they have no target of their own to attach.
async fn in_process_frames(cdp: &mut crate::integrations::browser::CdpClient) -> Vec<(String, String)> {
    let d = std::time::Duration::from_secs(5);
    let Ok(tree) = cdp.call_in(None, "Page.getFrameTree", json!({}), d, None).await else { return Vec::new() };
    let origin = |u: &str| reqwest::Url::parse(u).ok().map(|x| x.origin().ascii_serialization());
    let top = origin(tree.pointer("/frameTree/frame/url").and_then(Value::as_str).unwrap_or(""));
    let mut stack: Vec<Value> = tree.pointer("/frameTree/childFrames").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut out = Vec::new();
    while let Some(f) = stack.pop() {
        stack.extend(f["childFrames"].as_array().cloned().unwrap_or_default());
        let (id, url) = (f.pointer("/frame/id").and_then(Value::as_str).unwrap_or(""), f.pointer("/frame/url").and_then(Value::as_str).unwrap_or(""));
        if id.is_empty() || origin(url).is_none() || origin(url) == top || out.len() >= 8 { continue; }
        // An out-of-process frame is not in this target's tree; one that is
        // and fails to give a world is skipped, never fatal.
        if let Ok(w) = cdp.call_in(None, "Page.createIsolatedWorld", json!({"frameId": id, "worldName": "amux_ticket"}), d, None).await {
            if let Some(ctx) = w["executionContextId"].as_i64() {
                out.push((format!("ctx:{ctx}"), url.split('?').next().unwrap_or("").chars().take(120).collect()));
            }
        }
    }
    out
}

/// Choose `qty` of the ticket named `label`, step by step, in whichever
/// document holds its stepper: the page with its own-site frames, or a
/// cross-site frame such as a widget modal. Each step is one evaluate of at
/// most 5 s; a step that times out is logged by name
/// (verdict=order_ticket_step_timeout) and named in `timeouts`.
pub(crate) async fn pick_ticket(cdp: &mut crate::integrations::browser::CdpClient, label: &str, qty: u64) -> Value {
    const STEP_S: u64 = 5;
    let mut timeouts: Vec<String> = Vec::new();
    let mut labels: Vec<Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut note = |timeouts: &mut Vec<String>, step: &str, place: &str, e: &anyhow::Error| {
        let why = e.to_string();
        if errors.len() < 6 { errors.push(format!("{step} in {place}: {}", why.chars().take(160).collect::<String>())); }
        if why.contains("timed out") {
            tracing::warn!(step, place, error = %why, measured = true, n_considered = 1,
                verdict = "order_ticket_step_timeout", "a ticket step did not answer in time");
            timeouts.push(format!("{step} in {place}"));
        }
    };
    // Every document a stepper can be in: the page, then each frame.
    async fn targets(cdp: &mut crate::integrations::browser::CdpClient) -> Vec<(Option<String>, String)> {
        let mut t = vec![(None, "page".to_string())];
        if let Ok(frames) = cdp.attach_frames(std::time::Duration::from_millis(300)).await {
            t.extend(frames.into_iter().map(|(sid, url)| (Some(sid), url.split('?').next().unwrap_or("").chars().take(120).collect())));
        }
        t.extend(in_process_frames(cdp).await.into_iter().map(|(ctx, url)| (Some(ctx), url)));
        t
    }
    let find_js = ticket_step_script(label, "find");
    let mut hit: Option<(Option<String>, String, Value)> = None;
    let mut opened = Value::Null;
    for round in 0..21 {
        for (sid, place) in targets(cdp).await {
            match eval_on(cdp, sid.as_deref(), &find_js, STEP_S).await {
                Ok(v) => {
                    for l in v["labels"].as_array().cloned().unwrap_or_default() {
                        if !labels.contains(&l) { labels.push(l); }
                    }
                    if v["found"] == true { hit = Some((sid, place, v)); break; }
                }
                Err(e) => note(&mut timeouts, "find", &place, &e),
            }
        }
        if hit.is_some() { break; }
        if round == 0 {
            match eval_on(cdp, None, &ticket_step_script(label, "open"), STEP_S).await {
                Ok(v) => { opened = v["opened"].clone(); if opened.is_null() { break; } }
                Err(e) => { note(&mut timeouts, "open", "page", &e); }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let Some((sid, place, found)) = hit else {
        return json!({"found": false, "opened": opened, "clicks": 0, "labels": labels, "timeouts": timeouts, "errors": errors});
    };
    let plus_js = ticket_step_script(label, "plus");
    let (mut clicks, mut stopped) = (0u64, Value::Null);
    for _ in 0..qty {
        match eval_on(cdp, sid.as_deref(), &plus_js, STEP_S).await {
            Ok(v) if v["clicked"] == true => clicks += 1,
            Ok(v) => { stopped = v["reason"].clone(); break; }
            Err(e) => { note(&mut timeouts, "plus", &place, &e); break; }
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    let mut continued = Value::Null;
    if clicks == qty {
        match eval_on(cdp, sid.as_deref(), &ticket_step_script(label, "continue"), STEP_S).await {
            Ok(v) => continued = v["continued"].clone(),
            Err(e) => note(&mut timeouts, "continue", &place, &e),
        }
    }
    json!({"found": true, "ticket": found["ticket"], "where": place, "opened": opened, "clicks": clicks,
        "stopped": stopped, "continued": continued, "labels": labels, "timeouts": timeouts, "errors": errors})
}

/// What stands between the harness and a payment form, read before the
/// fill: a CAPTCHA on show (never solved or bypassed by amux; it is the
/// owner's), and own-site frames that hold a form, which the fill script
/// cannot reach from the page.
pub(crate) const ORDER_BLOCKERS_JS: &str = r#"(() => {
  const shown = e => { const r = e.getBoundingClientRect(), s = getComputedStyle(e);
    return r.width > 40 && r.height > 40 && s.visibility !== 'hidden' && s.display !== 'none' && s.opacity !== '0'; };
  const docs = [document];
  for (const f of document.querySelectorAll('iframe')) { try { if (f.contentDocument && f.contentDocument.body) docs.push(f.contentDocument); } catch (e) {} }
  const captcha = [];
  for (const d of docs) for (const f of d.querySelectorAll('iframe')) {
    if (!/hcaptcha|recaptcha|captcha|challenges\.cloudflare|turnstile|arkoselabs|funcaptcha/i.test([f.src, f.title, f.name].join(' ')) || !shown(f)) continue;
    try { captcha.push(new URL(f.src).host); } catch (e) { captcha.push((f.title || 'captcha').slice(0, 60)); }
  }
  const form_frames = [];
  for (const f of document.querySelectorAll('iframe')) {
    try { const d = f.contentDocument; if (d && shown(f) && d.querySelector('input:not([type="hidden"]), select')) form_frames.push((f.src || '').slice(0, 300)); } catch (e) {}
  }
  // Which kind of page this is, so a fill that falls short can say WHICH
  // case it hit (AF-1948): a sign-in wall, an add-credits dialog opener, a
  // Link checkout offering a saved card, a ticket picker. Names only.
  const vis = e => { const r = e.getBoundingClientRect(); return r.width > 0 && r.height > 0; };
  const t = e => (e.innerText || e.textContent || '').trim();
  const clickables = docs.flatMap(d => [...d.querySelectorAll('button, a, [role="button"]')]).filter(vis);
  const text = docs.map(d => (d.body && d.body.innerText) || '').join('\n');
  const card_field = docs.some(d => [...d.querySelectorAll('[autocomplete="cc-number"], input[name*="cardnumber" i], input[name="number"][inputmode="numeric"]')].some(vis));
  const sign_in = docs.some(d => [...d.querySelectorAll('input[type="password"]')].some(vis))
    || clickables.some(b => /^\s*(sign in|log in)( with \w+)?\s*$/i.test(t(b))) && !card_field && /sign in|log in/i.test(text.slice(0, 400));
  const add_credits = clickables.filter(b => /^\s*(\+\s*)?(add|buy|purchase) credits?\s*$|^\s*top ?up\s*$|^\s*add funds\s*$/i.test(t(b))).map(b => t(b).slice(0, 40));
  const saved_card = /(•|\*){4}\s?\d{4}|ending in \d{4}/i.test(text) && clickables.some(b => /^\s*pay\b/i.test(t(b)));
  const ticket_ui = clickables.some(b => /^\s*((get|buy|reserve) (a )?tickets?|tickets)\s*$/i.test(t(b))
    || /increase|increment/i.test(b.getAttribute('aria-label') || ''));
  return { captcha: [...new Set(captcha)], form_frames, card_field, sign_in, add_credits: [...new Set(add_credits)], saved_card, ticket_ui };
})()"#;

/// ORDER_BLOCKERS_JS on the page and in each payment provider's frame (a
/// hosted Stripe checkout keeps its fields, and Link's saved card, in
/// js.stripe.com frames), merged: a flag is set if any document set it.
async fn scan_order_page(cdp: &mut crate::integrations::browser::CdpClient, allowed: &[String]) -> Value {
    let mut scans = Vec::new();
    if let Ok(v) = cdp.eval(ORDER_BLOCKERS_JS, 10).await {
        scans.push(v);
    }
    if let Ok(frames) = cdp.attach_frames(std::time::Duration::from_millis(400)).await {
        for (sid, url) in &frames {
            if payment_frame_host(url, allowed).is_none() { continue; }
            if let Ok(v) = cdp.eval_in(sid, ORDER_BLOCKERS_JS, 5).await {
                scans.push(v);
            }
        }
    }
    merge_scans(&scans)
}

pub(crate) fn merge_scans(scans: &[Value]) -> Value {
    let mut out = json!({"documents": scans.len()});
    for s in scans {
        let Some(o) = s.as_object() else { continue };
        for (k, v) in o {
            match v {
                Value::Bool(b) => { if *b || out.get(k).is_none() { out[k] = json!(*b); } }
                Value::Array(a) => {
                    let mut cur = out[k].as_array().cloned().unwrap_or_default();
                    for x in a { if !cur.contains(x) { cur.push(x.clone()); } }
                    out[k] = json!(cur);
                }
                _ => {}
            }
        }
    }
    out
}

/// What a payment page was, from the page scan, the Link step and the fill,
/// in the order a person would deal with them (AF-1948: "no payment field"
/// said nothing about which wall it hit). Pure, so every case is tested.
pub(crate) fn classify_order_case(scan: &Value, link_gate: &Value, card_reached_nothing: bool) -> &'static str {
    let yes = |k: &str| scan[k] == true || scan[k].as_array().is_some_and(|a| !a.is_empty());
    if yes("captcha") {
        "captcha"
    } else if link_gate["gate"] == true && link_gate["cleared"] != true {
        "link_confirm_code"
    } else if !card_reached_nothing {
        "card_form"
    } else if yes("sign_in") && !yes("card_field") {
        "sign_in_wall"
    } else if yes("saved_card") && !yes("card_field") {
        "link_saved_card"
    } else if yes("add_credits") {
        "add_credits_dialog"
    } else if yes("ticket_ui") {
        "ticket_picker"
    } else if yes("form_frames") {
        "form_in_frame"
    } else {
        "no_payment_field"
    }
}

/// One line per case: what the worker does next. Never "solve" a CAPTCHA,
/// never read a code from anywhere but the owner.
pub(crate) fn order_case_next(case: &str) -> &'static str {
    match case {
        "captcha" => "a CAPTCHA is showing; amux never solves one. Follow manual_steps: the owner solves it in a headed browser, then rerun without --url",
        "link_confirm_code" => "Link wants a one-time code sent to the owner. Do not look for the code yourself. Ask the owner to finish Link in a headed amux browser (or click Pay without Link), then rerun without --url",
        "sign_in_wall" => "the page wants a sign-in first. Sign in (a vault login item fills it without you seeing the password) or ask the owner, then rerun",
        "link_saved_card" => "the checkout offers a card saved in Link, with no card form. amux does not pay with a Link-saved card yet: click Pay without Link (or another way to enter a card), then rerun without --url, or ask the owner",
        "add_credits_dialog" => "the site pays through an add-credits dialog. Open it, enter the amount, continue to its checkout page, then rerun without --url",
        "ticket_picker" => "this is an event page. Rerun with --ticket \"<ticket name>\" so amux picks the ticket and continues to checkout",
        "form_in_frame" => "the form is inside a frame of the merchant's own site. Open that frame's address (form_frames) in your browser, then rerun without --url",
        "card_form" => "a card field was reached but the form is not complete; see filled, not_found and mismatched",
        _ => "no payment field was found on this page or in a payment provider's frame; check you are on the payment step",
    }
}

/// The hand-off when a CAPTCHA blocks the page: the owner solves it in a
/// browser they can see, the worker walks to the payment page, and
/// `amux order` without --url fills that page.
pub(crate) const CAPTCHA_STEPS: [&str; 4] = [
    "amux never solves or bypasses a CAPTCHA. Open the checkout in a browser window the owner can see: amux browser start <profile> <url> --headed",
    "pick the ticket and continue toward checkout in that window; ask the owner to solve the CAPTCHA there",
    "once the payment form shows, run amux order again WITHOUT --url (same --amount, --merchant, --purpose), so it fills the page that browser is on",
    "without --auto-submit, check the page and click the final pay button yourself; with it, amux clicks it and checks the result",
];

fn order_item_usable(i: &Value) -> bool {
    i["status"].as_str() == Some("active") && i["kind"].as_str() != Some("login")
}

/// The payment item an order names. Empty: the first active one. Otherwise an
/// exact id first (12-23: `--item vlt_...` answered "no active vault item
/// found" because only names were compared), then a name containing the
/// filter. Both compared without case; `filter` arrives lowercased.
pub(crate) fn pick_order_item<'a>(items: &'a [Value], filter: &str) -> Option<&'a Value> {
    let filter = filter.trim().to_lowercase();
    let mut usable = items.iter().filter(|i| order_item_usable(i));
    if filter.is_empty() {
        return usable.next();
    }
    let usable: Vec<&Value> = usable.collect();
    usable.iter().find(|i| i["id"].as_str().is_some_and(|id| id.to_lowercase() == filter))
        .or_else(|| usable.iter().find(|i| i["name"].as_str().is_some_and(|n| n.to_lowercase().contains(&filter))))
        .copied()
}

/// Drive the full checkout flow: start browser, navigate, walk through
/// add-to-cart and checkout pages, and return a connected CDP client on the
/// checkout page ready for payment field filling.
async fn checkout_with_url(
    home: &Path,
    session: &str,
    url: &str,
    profile: &str,
    quantity: u64,
    ticket_label: &str,
) -> Result<crate::integrations::browser::CdpClient, String> {
    use crate::integrations::browser as chrome;

    // Start (or join) a browser for THIS session unless it has one. The plain
    // lookup also answers with the only running browser, which on 12-12 was
    // another session's live Stripe checkout (AF-1831).
    if chrome::owned_port_for_session(session).is_none() {
        // A profile another session runs is JOINED in a tab of this session's
        // own: start() would displace that browser, ending its checkout.
        chrome::adopt_if_orphaned(home).await;
        if let Some((running, owner, ..)) = chrome::running_snapshot_for(profile) {
            chrome::join_running(session, &running, "about:blank")
                .await
                .map_err(|e| format!("failed to join the running '{running}' browser: {e:?}"))?;
            tracing::info!(session, profile = %running, owner = %owner, measured = true, n_considered = 1,
                verdict = "order_browser_joined", "complete-order joined a running browser in its own tab");
        } else {
            chrome::start(home, profile, url, session, session, true)
                .await
                .map_err(|e| format!("failed to start browser: {e}"))?;
        }
    }

    // Connect to the browser
    let page = chrome::resolve_page(session, Some(url))
        .await
        .map_err(|e| format!("failed to resolve browser page: {e:?}"))?;
    let mut cdp = chrome::CdpClient::connect(&page.ws_url)
        .await
        .map_err(|e| format!("failed to connect CDP: {e}"))?;

    // Navigate to the URL if not already there
    let current = cdp
        .eval("location.href", 5)
        .await
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    if !current.contains(url.split('/').nth(2).unwrap_or("")) {
        cdp.call(
            "Page.navigate",
            json!({"url": url}),
            std::time::Duration::from_secs(30),
        )
        .await
        .map_err(|e| format!("navigation failed: {e}"))?;
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }

    // A named ticket type: its own row's + stepper, then Continue (12-23,
    // Eventbrite). The generic script below would click whatever submit
    // button the page has, so it is skipped once a ticket was chosen.
    if !ticket_label.trim().is_empty() {
        let t = pick_ticket(&mut cdp, ticket_label, quantity).await;
        let ok = t["found"] == true && t["clicks"].as_u64() == Some(quantity);
        tracing::info!(session, url, ticket = %ticket_label, found = %t["found"], clicks = %t["clicks"],
            continued = %t["continued"], opened = %t["opened"], labels = %t["labels"], measured = true,
            n_considered = t["labels"].as_array().map_or(1, Vec::len),
            verdict = if ok { "order_ticket_chosen" } else { "order_ticket_not_chosen" },
            "ticket type chosen by its row's + stepper");
        if !ok {
            let seen = strs(&t["labels"]).join("; ");
            let slow = strs(&t["timeouts"]).join("; ");
            let mut slow = if slow.is_empty() { String::new() } else { format!("; steps that timed out: {slow} (verdict=order_ticket_step_timeout)") };
            let failed = strs(&t["errors"]).join("; ");
            if !failed.is_empty() { slow.push_str(&format!("; step errors: {failed}")); }
            return Err(if t["found"] == true {
                format!("ticket '{ticket_label}' was found but its + stepper took {} of {quantity} clicks ({}){slow}",
                    t["clicks"].as_u64().unwrap_or(0), t["stopped"].as_str().unwrap_or("sold out or a per-order limit?"))
            } else {
                format!("no ticket row matching '{ticket_label}' with a + stepper{}{slow} (verdict=order_ticket_not_chosen)",
                    if seen.is_empty() { " was found on the page or in any of its frames".to_string() } else { format!("; ticket rows seen: {seen}") })
            });
        }
        if t["continued"].is_null() {
            tracing::warn!(session, url, ticket = %ticket_label, measured = true, n_considered = 1,
                verdict = "order_ticket_no_continue", "ticket chosen, but no Continue/Check out button was found");
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        return Ok(cdp);
    }

    // Run the checkout navigation script
    let nav_result = cdp
        .eval(&checkout_navigate_script(quantity), 30)
        .await
        .map_err(|e| format!("checkout navigation failed: {e}"))?;

    tracing::info!(
        session,
        url,
        nav_result = %nav_result,
        measured = true,
        n_considered = 1,
        verdict = "checkout_navigated",
        "checkout flow navigated by the harness"
    );

    // Wait for the checkout page to settle
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    Ok(cdp)
}

pub fn routes() -> Router<super::AppState> {
    Router::new()
        .route("/api/vault", get(list).post(create))
        .route("/api/vault/{id}", axum::routing::patch(update).delete(remove))
        .route("/api/vault/{id}/fill", post(fill))
        .route("/api/browser/complete-order", post(complete_order))
        .route("/api/vault/order-holds", get(list_order_holds))
        .route("/api/vault/order-holds/{id}", axum::routing::delete(clear_order_hold))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AF-1831: Stripe rewrites its fragment as the form changes; only a new
    /// page counts as the checkout moving on.
    /// Land review F1: a redirect to a cancel or failure page is a refusal,
    /// not a confirmation, though the checkout moved.
    #[test]
    fn a_move_to_a_failure_address_is_not_a_confirmation() {
        assert!(failure_address("https://mixpeek.com/billing/cancel?session_id=cs_1"));
        assert!(failure_address("https://shop.example/payment-failed"));
        assert!(!failure_address("https://mixpeek.com/billing/success?session_id=cs_1"));
        assert!(!failure_address("https://shop.example/thanks?note=no-errors"));
    }

    /// Land review F1 and F2, one read at a time: an error rejects; a success
    /// heading confirms even when the same heading also matched a failure
    /// word ("you can cancel anytime"); a failure page rejects though it moved;
    /// a plain new page confirms; nothing yet keeps watching until time is up.
    #[test]
    fn a_dry_run_cannot_click_and_gives_spend_back_only_for_an_untouched_page() {
        for js in [FRAME_SUBMIT_JS, PAGE_SUBMIT_JS] {
            assert_eq!(js.matches("const LIVE = false;").count(), 1);
            assert_eq!(live_script(js, false), js, "a dry run gets the script that cannot click");
            assert!(live_script(js, true).contains("const LIVE = true;"));
            let stop = js.find("if (!LIVE) return").expect("the dry-run stop");
            assert!(stop < js.find("btn.click()").expect("the click"), "the stop comes before the click");
        }
        let at = "https://pay.example/c/1?x=1";
        assert!(dry_run_untouched(&json!({"url": at, "success": false}), at));
        assert!(!dry_run_untouched(&json!({"url": at, "success": true}), at), "a confirmation is a purchase");
        assert!(!dry_run_untouched(&json!({"url": "https://pay.example/thanks", "success": false}), at), "the page moved");
        assert!(!dry_run_untouched(&json!({}), at), "an unread page proves nothing");
    }

    #[test]
    fn a_submit_outcome_ranks_error_success_failure_then_a_new_page() {
        //                         refused success failed moved notices timed_out
        assert_eq!(decide_order_outcome(true, true, false, true, false, false), Some("rejected"));
        assert_eq!(decide_order_outcome(false, true, true, true, false, false), Some("confirmed"), "a thank-you heading that mentions cancel");
        assert_eq!(decide_order_outcome(false, false, true, true, false, false), Some("rejected"), "a redirect to a cancel page");
        assert_eq!(decide_order_outcome(false, false, false, true, false, false), Some("confirmed"));
        assert_eq!(decide_order_outcome(false, false, false, true, true, false), Some("uncertain"), "moved, still showing a notice");
        assert_eq!(decide_order_outcome(false, false, false, false, true, false), None, "a notice alone is no answer yet");
        assert_eq!(decide_order_outcome(false, false, false, false, false, false), None);
        assert_eq!(decide_order_outcome(false, false, false, false, true, true), Some("uncertain"));
        assert_eq!(decide_order_outcome(false, false, false, false, false, true), Some("uncertain"));
    }

    /// 12-23: a paid Stripe Checkout with Link showed "Use Link to check out"
    /// and "Sign in" in an alert region, and the submit called the payment
    /// rejected. Link text is a notice; a decline or a refused field is a
    /// refusal.
    #[test]
    fn link_text_on_a_healthy_checkout_is_not_a_refusal() {
        let (r, n) = split_refusals(["Use Link to check out", "Sign in", "Confirm it's you", "Pay without Link",
            "Save my info for faster checkout"]);
        assert!(r.is_empty(), "{r:?}");
        assert_eq!(n.len(), 5);
        let (r, n) = split_refusals(["Your card was declined.", "Your card number is incomplete.",
            "Your card's security code is invalid.", "This field is required", "Something went wrong. Try again.",
            "Your card has insufficient funds."]);
        assert_eq!(r.len(), 6, "{r:?}");
        assert!(n.is_empty());
    }

    /// AF-1948: a fill that falls short names the case it hit, in the order a
    /// person would deal with them, and frame scans merge into one.
    #[test]
    fn a_short_fill_names_the_case_it_hit() {
        let none = json!({});
        let c = |scan: Value, gate: Value, nothing: bool| classify_order_case(&scan, &gate, nothing);
        assert_eq!(c(json!({"captcha": ["hcaptcha.com"], "sign_in": true}), none.clone(), true), "captcha");
        assert_eq!(c(json!({"saved_card": true}), json!({"gate": true, "cleared": false}), true), "link_confirm_code");
        assert_eq!(c(json!({"saved_card": true}), json!({"gate": true, "cleared": true}), true), "link_saved_card");
        assert_eq!(c(json!({"sign_in": true}), none.clone(), true), "sign_in_wall");
        assert_eq!(c(json!({"sign_in": true, "card_field": true}), none.clone(), true), "no_payment_field");
        assert_eq!(c(json!({"add_credits": ["Add credits"]}), none.clone(), true), "add_credits_dialog");
        assert_eq!(c(json!({"add_credits": []}), none.clone(), true), "no_payment_field");
        assert_eq!(c(json!({"ticket_ui": true}), none.clone(), true), "ticket_picker");
        assert_eq!(c(json!({"form_frames": ["https://shop.example/f"]}), none.clone(), true), "form_in_frame");
        assert_eq!(c(json!({"sign_in": true}), none.clone(), false), "card_form", "a card that reached a field is a form problem");
        for case in ["captcha", "link_confirm_code", "sign_in_wall", "link_saved_card", "add_credits_dialog", "ticket_picker", "form_in_frame", "card_form"] {
            assert_ne!(order_case_next(case), order_case_next("no_payment_field"), "{case} has its own next step");
        }
        assert!(!order_case_next("captcha").contains("solve it yourself"));
        let m = merge_scans(&[json!({"saved_card": false, "captcha": [], "add_credits": ["Add credits"]}),
            json!({"saved_card": true, "captcha": ["x"], "add_credits": ["Add credits"]})]);
        assert_eq!(m["saved_card"], true);
        assert_eq!(m["captcha"], json!(["x"]));
        assert_eq!(m["add_credits"], json!(["Add credits"]));
        assert_eq!(m["documents"], 2);
    }

    /// An approval comes back only when no field holds or held the card: a
    /// field written that did not keep its value counts as reached.
    #[test]
    fn an_approval_comes_back_only_when_the_card_reached_no_field() {
        let none = fill_outcome(&json!({"filled": [], "not_found": ["number", "exp", "cvc"], "mismatched": []}));
        assert!(card_reached_no_field(&none));
        let typed = fill_outcome(&json!({"filled": ["number"], "not_found": [], "mismatched": []}));
        assert!(!card_reached_no_field(&typed));
        let written = fill_outcome(&json!({"filled": [], "not_found": [], "mismatched": [{"key": "number"}]}));
        assert!(!card_reached_no_field(&written));
    }

    /// `--item` takes an id or part of a name; an inactive or login item is
    /// never picked.
    #[test]
    fn an_order_item_is_named_by_id_or_by_name() {
        let items = vec![
            json!({"id": "vlt_aaa1", "name": "Ops card", "status": "active", "kind": "card"}),
            json!({"id": "vlt_bbb2", "name": "Travel card", "status": "active", "kind": "card"}),
            json!({"id": "vlt_ccc3", "name": "Old card", "status": "pending", "kind": "card"}),
            json!({"id": "vlt_ddd4", "name": "Portal login", "status": "active", "kind": "login"}),
        ];
        let id = |f: &str| pick_order_item(&items, f).map(|i| i["id"].as_str().unwrap().to_string());
        assert_eq!(id("").as_deref(), Some("vlt_aaa1"));
        assert_eq!(id("vlt_bbb2").as_deref(), Some("vlt_bbb2"), "an id names its item");
        assert_eq!(id("VLT_BBB2").as_deref(), Some("vlt_bbb2"));
        assert_eq!(id("travel").as_deref(), Some("vlt_bbb2"), "part of a name still works");
        assert_eq!(id("vlt_ccc3"), None, "an inactive item is never picked");
        assert_eq!(id("vlt_ddd4"), None, "a login is never a payment item");
        assert_eq!(id("vlt_zzz9"), None);
    }

    /// An uncertain submit holds every retry at that merchant (any card, any
    /// amount, any spelling) until the owner clears it.
    #[test]
    fn an_uncertain_order_holds_a_retry_at_that_merchant() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert!(order_hold_for(home, "Example Shop").is_none());
        let id = record_order_hold(home, "vlt_fake1", 12.0, "Example Shop", "w1",
            &json!({"url_after": "https://shop.example/dash", "heading": "", "notices": ["Sign in"]}));
        let h = order_hold_for(home, "  example   SHOP ").expect("held");
        assert_eq!(h["id"], json!(id));
        assert!(order_hold_for(home, "Another Shop").is_none());
        let refused = refuse_if_held(home, "Example shop", "w1", &json!({})).expect("refused");
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let audit = std::fs::read_to_string(audit_path(home)).unwrap();
        assert!(audit.contains("refused_order_held"), "{audit}");
    }

    /// The owner's card says what to check, and never carries the checkout
    /// link, which is a live session.
    #[test]
    fn a_hold_asks_the_owner_in_plain_words_without_the_checkout_link() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        record_order_hold(home, "vlt_fake1", 12.5, "Example Shop", "w1",
            &json!({"url_after": "https://pay.example.com/g/cs_live_secret#frag",
                "pending": {"challenges": ["js.stripe.com/v3/HCaptcha.html"]}}));
        let a = order_hold_ask(&order_hold_for(home, "Example Shop").unwrap());
        assert_eq!((a.kind, a.requester.as_str()), ("order_hold", "w1"));
        assert!(a.question.contains("Example Shop") && a.question.contains("$12.50"), "{}", a.question);
        assert!(a.desc.contains("CAPTCHA") && a.desc.contains("(pay.example.com)"), "{}", a.desc);
        let all = format!("{a:?}");
        assert!(!all.contains("cs_live_secret") && !all.contains("vlt_fake1"), "{all}");
        record_order_hold(home, "vlt_fake1", 1.0, "Plain Shop", "w1", &json!({"pending": {"challenges": []}}));
        assert!(!order_hold_ask(&order_hold_for(home, "Plain Shop").unwrap()).desc.contains("CAPTCHA"));
    }

    #[tokio::test]
    async fn a_worker_cannot_decide_a_hold() {
        let mut h = HeaderMap::new();
        h.insert("x-amux-session", "w1".parse().unwrap());
        assert_eq!(keep_order_hold(h.clone(), "hold_x".into(), None).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(clear_order_hold(h, AxPath("hold_x".to_string())).await.status(), StatusCode::FORBIDDEN, "approve and reject follow one rule");
    }

    #[test]
    fn a_fragment_or_query_change_is_the_same_page() {
        let co = "https://pay.mixpeek.com/g/pay/cs_live_1#abc";
        assert_eq!(page_of(co), page_of("https://pay.mixpeek.com/g/pay/cs_live_1#xyz"));
        assert_eq!(page_of(co), page_of("https://pay.mixpeek.com/g/pay/cs_live_1?x=1"));
        assert_ne!(page_of(co), page_of("https://mixpeek.com/billing/success"));
    }

    /// AF-1831: a url that is not a web address is refused before any item is
    /// looked up or any spend reserved (12-12: a log line was passed as url).
    #[tokio::test]
    async fn a_url_that_is_not_a_web_address_is_refused() {
        let r = complete_order(HeaderMap::new(), Json(json!({"amount_usd": 5.0, "merchant": "M",
            "purpose": "p", "session": "s", "url": "[amux] saved logins to profile 'x' (7/7 cookies)"}))).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn payment_frames_are_only_the_providers() {
        let a: Vec<String> = PAYMENT_FRAME_HOSTS.iter().map(|h| h.to_string()).collect();
        let host = |u: &str| payment_frame_host(u, &a);
        assert_eq!(host("https://js.stripe.com/v3/elements-inner-card.html#x").as_deref(), Some("js.stripe.com"));
        assert_eq!(host("https://assets.braintreegateway.com/web/3.97/html/hosted-fields-frame.min.html").as_deref(),
            Some("assets.braintreegateway.com"));
        assert_eq!(host("https://checkoutshopper-live.adyen.com:443/x").as_deref(), Some("checkoutshopper-live.adyen.com"));
        // Lookalikes and everyone else get nothing.
        assert_eq!(host("https://js.stripe.com.evil.example/x"), None);
        assert_eq!(host("https://evilstripe.com/x"), None);
        assert_eq!(host("https://user@evil.example/js.stripe.com"), None);
        assert_eq!(host("https://ads.example.com/frame"), None);
        assert_eq!(host("about:blank"), None);
    }

    #[test]
    fn frame_fills_merge_into_one_outcome() {
        let top = json!({"filled": ["email"], "not_found": ["number", "exp", "cvc", "zip"], "mismatched": [], "url": "u"});
        let frames = vec![
            ("js.stripe.com".to_string(), json!({"filled": ["number", "exp"], "not_found": ["cvc", "zip"], "mismatched": []})),
            ("js.stripe.com".to_string(), json!({"filled": ["cvc"], "not_found": [], "mismatched": [{"key": "number"}]})),
        ];
        let m = merge_frame_fills(&top, &frames, &["https://ads.example".into()]);
        assert_eq!(m["filled"], json!(["email", "number", "exp", "cvc"]));
        // A mismatch in one frame does not count when another frame filled the key.
        assert_eq!(m["mismatched"], json!([]));
        assert_eq!(m["not_found"], json!(["zip"]));
        assert_eq!(m["frames_skipped"], json!(["https://ads.example"]));
        assert!(fill_outcome(&m).complete);
        let none = merge_frame_fills(&json!({"filled": [], "not_found": ["number"], "mismatched": []}), &[], &[]);
        assert!(!fill_outcome(&none).complete);
    }

    /// A real Chromium: a checkout on 127.0.0.1 with a cross-site payment
    /// iframe (localhost, allowed) whose card number keeps only what Chrome
    /// itself types, as hosted fields do, and a cross-site iframe from a host
    /// that is not a payment provider ([::1]), which must receive nothing.
    /// Needs Playwright's headless Chromium (or AMUX_TEST_CHROME); without one
    /// it says so and passes, since CI has none.
    #[tokio::test]
    async fn fills_card_fields_inside_a_cross_origin_payment_iframe() {
        let Some(chrome) = test_chrome() else {
            eprintln!("SKIPPED fills_card_fields_inside_a_cross_origin_payment_iframe: no headless Chromium (set AMUX_TEST_CHROME)");
            return;
        };
        let v4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let v6 = std::net::TcpListener::bind("[::1]:0").unwrap();
        let (p4, p6) = (v4.local_addr().unwrap().port(), v6.local_addr().unwrap().port());
        let page = format!(r#"<input id="email" type="email"><script>window.__loaded=0</script>
<iframe src="http://localhost:{p4}/pay" onload="window.__loaded++"></iframe>
<iframe src="http://[::1]:{p6}/other" onload="window.__loaded++"></iframe>"#);
        let pay = r#"<input autocomplete="cc-number" id="n"><input autocomplete="cc-exp" id="e"><input autocomplete="cc-csc" id="c">
<script>const n=document.getElementById('n');n.addEventListener('input',e=>{if(!e.isTrusted)n.value='';});
setInterval(()=>{if(n.value&&!n.dataset.t)n.value=''},0);n.addEventListener('beforeinput',e=>{if(e.isTrusted)n.dataset.t=1});</script>"#;
        let other = r#"<input autocomplete="cc-number" id="n"><input autocomplete="cc-csc" id="c">"#;
        for (l, routes) in [(v4, vec![("/page", page.clone()), ("/pay", pay.to_string())]), (v6, vec![("/other", other.to_string())])] {
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                for mut c in l.incoming().flatten() {
                    let mut buf = [0u8; 4096];
                    let n = c.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    let body = routes.iter().find(|(p, _)| *p == path).map(|(_, b)| b.clone()).unwrap_or_default();
                    let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                }
            });
        }
        let dir = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(&chrome)
            .args(["--headless", "--site-per-process", "--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check"])
            .arg(format!("--user-data-dir={}", dir.path().display()))
            .arg("about:blank")
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let port = {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(child.stderr.take().unwrap()).lines();
            let mut port = 0u16;
            while let Ok(Ok(Some(l))) = tokio::time::timeout(std::time::Duration::from_secs(20), lines.next_line()).await {
                if let Some(rest) = l.split("ws://127.0.0.1:").nth(1) {
                    port = rest.split('/').next().unwrap().parse().unwrap();
                    break;
                }
            }
            port
        };
        assert!(port > 0, "chrome did not report its DevTools port");
        let tab = crate::integrations::browser::cdp_new_tab(port, "about:blank").await.unwrap();
        let mut cdp = crate::integrations::browser::CdpClient::connect(tab["webSocketDebuggerUrl"].as_str().unwrap()).await.unwrap();
        cdp.call("Page.navigate", json!({"url": format!("http://127.0.0.1:{p4}/page")}), std::time::Duration::from_secs(10)).await.unwrap();
        let mut loaded = false;
        for _ in 0..100 {
            if cdp.eval("window.__loaded", 5).await.ok().and_then(|v| v.as_u64()) == Some(2) { loaded = true; break; }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(loaded, "the checkout and both iframes loaded");
        let values = json!({"number": "4242424242424242", "exp": "03/29", "exp_month": "03", "exp_year": "2029",
            "cvc": "123", "email": "buyer@example.test"});
        let r = fill_with_frames(&mut cdp, &values, &["localhost".to_string()]).await.unwrap();
        let o = fill_outcome(&r);
        assert!(o.complete, "{r}");
        assert_eq!(r["frames"].as_array().map(Vec::len), Some(1), "{r}");
        assert_eq!(r["frames"][0]["host"], "localhost", "{r}");
        assert_eq!(r["frames_skipped"].as_array().map(Vec::len), Some(1), "{r}");
        for k in ["email", "number", "exp", "cvc"] {
            assert!(keys_of(&r["filled"]).contains(&k.to_string()), "{k} not filled: {r}");
        }
        // Read the frames' fields back through their own sessions.
        let ts = cdp.call("Target.getTargets", json!({}), std::time::Duration::from_secs(5)).await.unwrap();
        let mut seen = 0;
        for t in ts["targetInfos"].as_array().unwrap().iter().filter(|t| t["type"] == "iframe") {
            let a = cdp.call("Target.attachToTarget", json!({"targetId": t["targetId"], "flatten": true}),
                std::time::Duration::from_secs(5)).await.unwrap();
            let (sid, url) = (a["sessionId"].as_str().unwrap().to_string(), t["url"].as_str().unwrap_or(""));
            let n = cdp.eval_in(&sid, "document.getElementById('n').value.replace(/\\D/g,'')", 5).await.unwrap();
            if url.contains("localhost") { assert_eq!(n, "4242424242424242", "payment frame"); seen += 1; }
            if url.contains("[::1]") { assert_eq!(n, "", "a non-payment frame got a card number"); seen += 1; }
        }
        assert_eq!(seen, 2, "both frames read back");
        let _ = child.kill().await;
    }

    /// 12-23: Link's "Confirm it's you" step hides the card form. The gate
    /// script clicks "Pay without Link" and nothing else: a page with only a
    /// "Pay with Link" button is left alone. A fake page in real Chromium;
    /// passes with a note when no headless Chromium exists, as above.
    #[tokio::test]
    async fn the_link_confirm_step_is_passed_by_pay_without_link_only() {
        let Some(chrome) = test_chrome() else {
            eprintln!("SKIPPED the_link_confirm_step_is_passed_by_pay_without_link_only: no headless Chromium (set AMUX_TEST_CHROME)");
            return;
        };
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        let gated = r#"<div id="g"><h2>Confirm it's you</h2><input id="otp" aria-label="code">
<button id="wl" onclick="window.__withLink=1">Pay with Link</button>
<button id="skip" onclick="document.getElementById('g').remove();document.getElementById('f').style.display='block'">Pay without Link</button></div>
<div id="f" style="display:none"><input autocomplete="cc-number" id="n"></div>"#;
        let plain = r#"<button id="wl" onclick="window.__withLink=1">Pay with Link</button><input autocomplete="cc-number" id="n">"#;
        let routes = [("/gated", gated.to_string()), ("/plain", plain.to_string())];
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                let body = routes.iter().find(|(p, _)| *p == path).map(|(_, b)| b.clone()).unwrap_or_default();
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(&chrome)
            .args(["--headless", "--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check"])
            .arg(format!("--user-data-dir={}", dir.path().display()))
            .arg("about:blank")
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let port = {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(child.stderr.take().unwrap()).lines();
            let mut port = 0u16;
            while let Ok(Ok(Some(l))) = tokio::time::timeout(std::time::Duration::from_secs(20), lines.next_line()).await {
                if let Some(rest) = l.split("ws://127.0.0.1:").nth(1) {
                    port = rest.split('/').next().unwrap().parse().unwrap();
                    break;
                }
            }
            port
        };
        assert!(port > 0, "chrome did not report its DevTools port");
        let tab = crate::integrations::browser::cdp_new_tab(port, "about:blank").await.unwrap();
        let mut cdp = crate::integrations::browser::CdpClient::connect(tab["webSocketDebuggerUrl"].as_str().unwrap()).await.unwrap();
        let open = |path: &'static str| format!("http://127.0.0.1:{p}{path}");
        for (path, want_gate) in [("/gated", true), ("/plain", false)] {
            cdp.call("Page.navigate", json!({"url": open(path)}), std::time::Duration::from_secs(10)).await.unwrap();
            for _ in 0..50 {
                if cdp.eval("!!document.getElementById('n')", 5).await.ok() == Some(json!(true)) { break; }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let r = pass_link_gate(&mut cdp, &[]).await;
            assert_eq!(r["gate"], json!(want_gate), "{path}: {r}");
            let with_link = cdp.eval("!!window.__withLink", 5).await.unwrap();
            assert_eq!(with_link, json!(false), "{path}: Pay with Link must never be clicked");
            if want_gate {
                assert_eq!(r["clicked"], true, "{r}");
                assert_eq!(r["cleared"], true, "{r}");
                assert_eq!(r["where"], "page", "{r}");
                let card_shown = cdp.eval("document.getElementById('n').getBoundingClientRect().width > 0", 5).await.unwrap();
                assert_eq!(card_shown, json!(true), "the card form shows after Pay without Link");
            }
        }
        let _ = child.kill().await;
    }

    /// A headless Chromium on fake pages served from 127.0.0.1, for the page
    /// scripts. None (and a SKIPPED note) when no Chromium is installed.
    async fn fake_site(name: &str, routes: Vec<(&'static str, String)>)
        -> Option<(tokio::process::Child, tempfile::TempDir, crate::integrations::browser::CdpClient, u16)> {
        let Some(chrome) = test_chrome() else {
            eprintln!("SKIPPED {name}: no headless Chromium (set AMUX_TEST_CHROME)");
            return None;
        };
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                let body = routes.iter().find(|(p, _)| *p == path).map(|(_, b)| b.clone()).unwrap_or_default();
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(&chrome)
            .args(["--headless", "--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check"])
            .arg(format!("--user-data-dir={}", dir.path().display()))
            .arg("about:blank")
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let port = {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(child.stderr.take().unwrap()).lines();
            let mut port = 0u16;
            while let Ok(Ok(Some(l))) = tokio::time::timeout(std::time::Duration::from_secs(20), lines.next_line()).await {
                if let Some(rest) = l.split("ws://127.0.0.1:").nth(1) {
                    port = rest.split('/').next().unwrap().parse().unwrap();
                    break;
                }
            }
            port
        };
        assert!(port > 0, "chrome did not report its DevTools port");
        let tab = crate::integrations::browser::cdp_new_tab(port, "about:blank").await.unwrap();
        let cdp = crate::integrations::browser::CdpClient::connect(tab["webSocketDebuggerUrl"].as_str().unwrap()).await.unwrap();
        Some((child, dir, cdp, p))
    }

    async fn open_fake(cdp: &mut crate::integrations::browser::CdpClient, url: &str, ready: &str) {
        cdp.call("Page.navigate", json!({"url": url}), std::time::Duration::from_secs(10)).await.unwrap();
        for _ in 0..50 {
            if cdp.eval(ready, 5).await.ok() == Some(json!(true)) { return; }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("{url} did not become ready ({ready})");
    }

    /// 12-23, Eventbrite: tickets sit in a modal (an own-site frame) behind
    /// "Get tickets", one +/- stepper per ticket type, then Continue. The
    /// picker opens it, clicks only the named row's + the asked number of
    /// times, and continues; an unknown name lists the rows it saw. A
    /// visible hCaptcha frame is reported, never touched.
    #[tokio::test]
    async fn a_ticket_type_is_chosen_by_its_own_stepper_and_a_captcha_is_reported() {
        let modal = r#"<div class="list"><div class="row"><span>General Admission</span><b id="ga">0</b>
<button aria-label="Decrease quantity" onclick="ga.textContent--">-</button><button aria-label="Increase quantity" onclick="ga.textContent++">+</button></div>
<div class="row"><span>VIP Pass</span><b id="vip">0</b>
<button aria-label="Decrease quantity" onclick="vip.textContent--">-</button><button aria-label="Increase quantity" onclick="vip.textContent++">+</button></div></div>
<button onclick="parent.postMessage([ga.textContent, vip.textContent].join(','), '*')">Continue</button>"#;
        let event = r#"<script>addEventListener('message', e => window.__continued = e.data)</script>
<h1>Fake event</h1><button id="get" onclick="document.getElementById('m').style.display='block'">Get tickets</button>
<iframe id="m" src="/modal" style="display:none;width:600px;height:400px"></iframe>"#;
        // The modal from another site, as a widget frame: a separate process
        // the page script cannot reach, so the steps run inside it.
        let event_x = r#"<script>addEventListener('message', e => window.__continued = e.data)</script>
<h1>Fake event</h1><button id="get" onclick="document.getElementById('m').style.display='block'">Get tickets</button>
<iframe id="m" onload="window.__loaded=1" style="display:none;width:600px;height:400px"></iframe>
<script>document.getElementById('m').src = 'http://localhost:' + location.port + '/modal'</script>"#;
        let blocked = r#"<h1>Checkout</h1><iframe src="/hcaptcha-checkbox.html" title="Widget containing checkbox for hCaptcha security challenge" style="width:300px;height:80px"></iframe>"#;
        let Some((mut child, _dir, mut cdp, p)) = fake_site("a_ticket_type_is_chosen_by_its_own_stepper_and_a_captcha_is_reported",
            vec![("/event", event.to_string()), ("/event-x", event_x.to_string()), ("/modal", modal.to_string()), ("/blocked", blocked.to_string()),
                 ("/hcaptcha-checkbox.html", "<input type=checkbox>".to_string())]).await else { return };
        let frame_ready = "!!(document.getElementById('m') && document.getElementById('m').contentDocument && document.getElementById('m').contentDocument.getElementById('vip'))";
        open_fake(&mut cdp, &format!("http://127.0.0.1:{p}/event"), frame_ready).await;
        let r = pick_ticket(&mut cdp, "vip", 2).await;
        assert_eq!(r["found"], true, "{r}");
        assert_eq!(r["where"], "page", "{r}");
        assert_eq!(r["opened"], "Get tickets", "{r}");
        assert_eq!(r["clicks"], 2, "{r}");
        assert_eq!(r["continued"], "Continue", "{r}");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(cdp.eval("window.__continued", 5).await.unwrap(), json!("0,2"), "only the VIP row's + was clicked, twice");

        open_fake(&mut cdp, &format!("http://127.0.0.1:{p}/event"), frame_ready).await;
        let r = pick_ticket(&mut cdp, "Balcony", 1).await;
        assert_eq!(r["found"], false, "{r}");
        assert_eq!(r["labels"], json!(["General Admission", "VIP Pass"]), "{r}");
        assert_eq!(cdp.eval("window.__continued === undefined", 5).await.unwrap(), json!(true), "nothing continued");

        // 12-23 live: the ticket modal was a cross-site frame and one long
        // script timed out. The steps run inside the frame that has them.
        open_fake(&mut cdp, &format!("http://127.0.0.1:{p}/event-x"), "window.__loaded === 1").await;
        let r = pick_ticket(&mut cdp, "vip", 3).await;
        assert_eq!(r["found"], true, "{r}");
        assert!(r["where"].as_str().unwrap_or("").contains("localhost"), "the steps ran in the widget frame: {r}");
        assert_eq!(r["clicks"], 3, "{r}");
        assert_eq!(r["continued"], "Continue", "{r}");
        assert_eq!(r["timeouts"], json!([]), "{r}");
        let mut got = Value::Null;
        for _ in 0..20 {
            got = cdp.eval("window.__continued || null", 5).await.unwrap();
            if !got.is_null() { break; }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(got, json!("0,3"), "only the VIP row's + was clicked, three times");

        open_fake(&mut cdp, &format!("http://127.0.0.1:{p}/blocked"), "document.querySelectorAll('iframe').length === 1").await;
        let b = cdp.eval(ORDER_BLOCKERS_JS, 10).await.unwrap();
        assert_eq!(b["captcha"], json!([format!("127.0.0.1:{p}")]), "{b}");
        open_fake(&mut cdp, &format!("http://127.0.0.1:{p}/event"), frame_ready).await;
        let b = cdp.eval(ORDER_BLOCKERS_JS, 10).await.unwrap();
        assert_eq!(b["captcha"], json!([]), "no CAPTCHA on the event page: {b}");
        let _ = child.kill().await;
    }

    /// 12-23 live, Eventbrite without --url: the card frame's ZIP field was
    /// left empty, and the "Place Order" button sat in the widget-modal frame,
    /// so the run ended order_submit_missing. A ZIP named only by aria-label
    /// that appears after the number is typed is filled, and the submit is
    /// found in an own-site frame, clicked only by a live script.
    #[tokio::test]
    async fn a_late_zip_is_filled_and_place_order_is_found_in_the_modal_frame() {
        let card = r#"<input autocomplete="cc-number" id="n">
<script>n.addEventListener('input', () => setTimeout(() => { if (!document.getElementById('z')) {
  const z = document.createElement('input'); z.id = 'z'; z.setAttribute('aria-label', 'ZIP'); document.body.appendChild(z); } }, 500));</script>"#;
        let checkout = r#"<h1>Checkout</h1><iframe id="m" src="/modal-checkout" style="width:600px;height:300px"></iframe>"#;
        let modal = r#"<h2>Order summary</h2><button type="button" onclick="parent.__placed=(parent.__placed||0)+1">Place Order</button>"#;
        let Some((mut child, _dir, mut cdp, p)) = fake_site("a_late_zip_is_filled_and_place_order_is_found_in_the_modal_frame",
            vec![("/card", card.to_string()), ("/checkout", checkout.to_string()), ("/modal-checkout", modal.to_string())]).await else { return };
        open_fake(&mut cdp, &format!("http://127.0.0.1:{p}/card"), "!!document.getElementById('n')").await;
        let r = cdp.eval(&fill_script(&json!({"number": "4242424242424242", "zip": "10001"})), 15).await.unwrap();
        assert!(keys_of(&r["filled"]).contains(&"zip".to_string()), "the late ZIP was filled: {r}");
        assert_eq!(cdp.eval("document.getElementById('z').value", 5).await.unwrap(), json!("10001"));

        open_fake(&mut cdp, &format!("http://127.0.0.1:{p}/checkout"),
            "!!(document.getElementById('m').contentDocument && document.getElementById('m').contentDocument.querySelector('button'))").await;
        let dry = cdp.eval(&live_script(PAGE_SUBMIT_JS, false), 15).await.unwrap();
        assert_eq!(dry["located"], true, "{dry}");
        assert_eq!(dry["button"], "Place Order", "{dry}");
        assert_eq!(dry["where"], "frame:/modal-checkout", "{dry}");
        assert_eq!(cdp.eval("window.__placed || 0", 5).await.unwrap(), json!(0), "a dry run clicks nothing");
        let live = cdp.eval(&live_script(PAGE_SUBMIT_JS, true), 15).await.unwrap();
        assert_eq!(live["submitted"], true, "{live}");
        assert_eq!(cdp.eval("window.__placed || 0", 5).await.unwrap(), json!(1), "Place Order clicked once");
        let _ = child.kill().await;
    }

    fn test_chrome() -> Option<std::path::PathBuf> {
        if let Ok(p) = std::env::var("AMUX_TEST_CHROME") {
            return Some(p.into());
        }
        let cache = std::path::PathBuf::from(std::env::var("HOME").ok()?).join("Library/Caches/ms-playwright");
        let mut found: Vec<std::path::PathBuf> = std::fs::read_dir(&cache).ok()?.flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("chromium_headless_shell-"))
            .flat_map(|e| std::fs::read_dir(e.path()).into_iter().flatten().flatten().map(|d| d.path().join("chrome-headless-shell")))
            .filter(|p| p.exists())
            .collect();
        found.sort();
        found.pop()
    }

    #[test]
    fn login_origins_match_host_suffixes_and_nothing_else() {
        let o = vec!["netsuite.com".to_string()];
        assert!(host_allowed("system.netsuite.com", &o));
        assert!(host_allowed("1234567.app.netsuite.com", &o));
        assert!(host_allowed("netsuite.com", &o));
        assert!(!host_allowed("netsuite.com.evil.example", &o));
        assert!(!host_allowed("evilnetsuite.com", &o));
        assert!(!host_allowed("example.com", &o));
        assert!(host_allowed("login.oracle.com", &["https://*.oracle.com/".to_string()]));
        assert!(!host_allowed("anything.com", &[]));
    }

    #[test]
    fn login_view_never_carries_the_password() {
        let item = json!({"id": "vlt_x", "name": "NetSuite", "kind": "login",
            "fields": {"username": "ethan@runmixpeek.com", "password": "hunter2-secret"},
            "rules": {"origins": ["netsuite.com"]}, "status": "active"});
        let v = login_public_view(&item).to_string();
        assert!(!v.contains("hunter2-secret"), "{v}");
        assert!(!v.contains("ethan@"), "username is masked: {v}");
        assert!(v.contains("e***@runmixpeek.com"), "{v}");
        let routed = public_view(&item).to_string();
        assert!(!routed.contains("hunter2-secret"), "public_view must route logins to the login view: {routed}");
    }

    #[test]
    fn the_fill_script_carries_the_values_at_its_one_placeholder() {
        assert_eq!(FILL_SCRIPT_JS.matches("__AMUX_FILL_VALUES__").count(), 1,
            "a second mention (a comment) would take the substitution instead of the code");
        let s = fill_script(&json!({"number": "4242", "name": "a\"b"}));
        assert!(!s.contains("__AMUX_FILL_VALUES__"));
        assert!(s.contains(r#"const v = {"name":"a\"b","number":"4242"};"#) || s.contains(r#"const v = {"number":"4242","name":"a\"b"};"#), "{}", &s[..400.min(s.len())]);
    }

    #[test]
    fn an_empty_or_mismatched_fill_is_not_a_filled_form() {
        let empty = fill_outcome(&json!({"filled": [], "not_found": ["number"], "mismatched": []}));
        assert!(!empty.complete);
        assert!(empty.why.contains("not filled"), "{}", empty.why);
        let bad = fill_outcome(&json!({"filled": ["name"], "not_found": [], "mismatched": [{"key": "number"}, {"key": "exp_month"}]}));
        assert!(!bad.complete);
        assert!(bad.why.contains("number, exp_month"), "{}", bad.why);
        let missing = fill_outcome(&json!({"url": "x"}));
        assert!(!missing.complete, "a result without fields is not a fill");
        let ok = fill_outcome(&json!({"filled": ["number", "cvc"], "not_found": ["email"], "mismatched": []}));
        assert!(ok.complete && ok.why.is_empty());
    }

    #[test]
    fn login_fill_script_json_escapes_values() {
        let s = login_fill_script("a\"b", "p'\"</script>", true);
        assert!(s.contains(r#"const U = "a\"b""#), "{s}");
        assert!(s.contains("SUBMIT = true"));
    }

    fn card(limit: f64, status: &str) -> Value {
        json!({"id": "vlt_1", "status": status, "rules": {"max_usd_without_approval": limit},
               "fields": {"number": "5500000000000004", "exp_month": "09", "exp_year": "2028"}})
    }

    #[test]
    fn the_hundred_dollar_rule() {
        let c = card(100.0, "active");
        assert_eq!(decide(&c, 99.99, "USD"), SpendDecision::Allowed);
        assert_eq!(decide(&c, 100.0, "usd"), SpendDecision::Allowed);
        assert_eq!(decide(&c, 100.01, "USD"), SpendDecision::NeedsApproval { limit: 100.0 });
        assert_eq!(decide(&c, 5000.0, "USD"), SpendDecision::NeedsApproval { limit: 100.0 });
        // A foreign currency cannot be compared to a USD rule, so a human decides.
        assert_eq!(decide(&c, 1.0, "EUR"), SpendDecision::NeedsApproval { limit: 0.0 });
        assert!(matches!(decide(&c, 0.0, "USD"), SpendDecision::Refused(_)));
        assert!(matches!(decide(&c, f64::NAN, "USD"), SpendDecision::Refused(_)));
        assert!(matches!(decide(&card(100.0, "pending_owner_activation"), 1.0, "USD"), SpendDecision::Refused(_)));
    }

    #[test]
    fn the_public_view_never_carries_a_secret() {
        let mut c = card(100.0, "active");
        c["fields"]["cvc"] = json!("123");
        c["fields"]["name"] = json!("Card Holder");
        let v = public_view(&c).to_string();
        assert!(!v.contains("5500000000000004") && !v.contains("\"123\""), "{v}");
        assert!(v.contains("\"last4\":\"0004\"") && v.contains("Mastercard") && v.contains("09/28"), "{v}");
    }

    #[test]
    fn an_approval_is_for_one_amount_and_one_merchant() {
        assert_eq!(spend_target("vlt_1", 150.0, "OpenAI, Inc."), "vault_vlt_1_15000_openaiinc");
        assert_ne!(spend_target("vlt_1", 150.0, "OpenAI"), spend_target("vlt_1", 150.01, "OpenAI"));
        assert_ne!(spend_target("vlt_1", 150.0, "OpenAI"), spend_target("vlt_1", 150.0, "Anthropic"));
    }

    #[test]
    fn expiries_normalise() {
        for (s, want) in [("09/28", ("09", "2028")), ("9/2028", ("09", "2028")), ("2028-09", ("09", "2028")), ("0928", ("09", "2028"))] {
            assert_eq!(parse_exp(s), Some((want.0.to_string(), want.1.to_string())), "{s}");
        }
        assert_eq!(parse_exp("13/28"), None);
    }

    /// GOVERNANCE PR 2. A request with no worker header and no proof does not
    /// set the vault's rules in enforce mode, and a card it adds waits for the
    /// owner's activation instead of going live.
    #[tokio::test]
    async fn an_unproven_request_is_not_the_owner_of_the_vault() {
        use crate::api::human_proof::{test_override, Mode, OWNER_PROOF_HEADER};
        let _g = test_override::set(Mode::Enforce, true);
        let r = update(HeaderMap::new(), AxPath("vlt_nonexistent".into()), Json(json!({"activate": true}))).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = remove(HeaderMap::new(), AxPath("vlt_nonexistent".into())).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert_eq!(creator(&HeaderMap::new()), (true, "unproven (no worker header)".to_string()),
            "an unproven card is held for the owner, not refused and not live");
        let mut owner = HeaderMap::new();
        owner.insert(OWNER_PROOF_HEADER, axum::http::HeaderValue::from_static("1"));
        assert_eq!(creator(&owner), (false, "owner-token".to_string()));
        let _g = test_override::set(Mode::Report, true);
        assert_eq!(creator(&HeaderMap::new()), (true, "unproven (no worker header)".to_string()),
            "report mode also holds an unproven card for the owner (decision gates refuse in report mode, 068c79723)");
        test_override::clear();
    }
}
