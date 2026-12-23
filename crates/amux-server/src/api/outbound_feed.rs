//! `GET /api/outbound/feed`: every outbound message a worker wants to send, on
//! every channel, in one list for the dashboard's Outbound tab.
//!
//! A PROJECTION, NOT A STORE (A1, A10). Each kind keeps its own record and its
//! own approve path, and this module only reads them:
//! - email: the held drafts in `~/.amux/email-approvals` (api/email_approval.rs),
//!   sent with the Gmail connector;
//! - chat: `bridge_outbound`, a reply into a linked WhatsApp, Slack, Telegram,
//!   Discord or self chat (bridge/mod.rs);
//! - social: `social_queue`, a public post (api/social_publish.rs);
//! - browser: `outbound_requests`, a message a worker types on a site with no
//!   API, such as an X or LinkedIn DM (api/outbound.rs).
//! - crm: `crm_touches`, a drafted outward CRM touch (a LinkedIn connect or DM,
//!   a cold email from a sequence), decided with the CRM's own approve and skip
//!   (`/api/crm/touches/{id}/approve`, PATCH status skipped). Owner, 2026-11-30:
//!   "I dont see any in the approval flow" while TCH-65..71 and TCH-110 sat drafted.
//!
//! The full context a hold carries (reason, the message it answers, the recent
//! thread) is read from its approval card's link (`_amux_approval_cards.meta`),
//! the same object the Needs-you card renders. The recipient is matched to the
//! CRM by email or handle. Deciding goes through the existing paths:
//! `/api/approvals/decide` for every linked hold, and `/api/email/approve` for
//! an email edit or a scheduled send.
//!
//! Every item says how it will go out (`via`: api, browser or mac_app) and the
//! connector it needs, so the owner sees a send that cannot happen yet.

use std::collections::HashMap;
use std::path::Path;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use super::AppState;

/// How many decided items each source contributes to the history views.
const HISTORY: usize = 200;

/// The views the tab shows, in order. Every item is in exactly one state.
pub const STATES: &[&str] = &["needs", "scheduled", "approved", "sent", "declined", "failed"];

fn now() -> f64 {
    crate::config::now_f64()
}

/// How a channel goes out and which connector it needs.
/// `(via, connector id, connector label)`.
pub fn route_of(kind: &str, channel: &str) -> (&'static str, &'static str, &'static str) {
    match (kind, channel) {
        ("email", _) => ("api", "google-gmail", "Gmail"),
        ("chat", "slack") => ("api", "slack-bot", "Slack bot"),
        ("chat", "telegram") => ("api", "telegram", "Telegram bot"),
        ("chat", "discord") => ("api", "discord", "Discord bot"),
        ("chat", "whatsapp") => ("api", "whatsapp", "WhatsApp Cloud API"),
        ("outbound", "whatsapp") => ("api", "whatsapp-native", "WhatsApp from your own account (amux's linked device, works while the Mac is locked)"),
        ("outbound", "imessage") | ("outbound", "sms") => ("mac_app", "", "Messages on this Mac"),
        ("chat", "email") => ("api", "google-gmail", "Gmail"),
        ("chat", _) => ("mac_app", "", "the app on this Mac"),
        ("crm", "email") => ("api", "google-gmail", "Gmail, from the campaign's mailbox pool"),
        ("social", "devto") => ("api", "devto", "DEV"),
        ("social", "youtube") => ("api", "google-youtube", "YouTube"),
        ("social", _) => ("browser", "", "the amux browser"),
        _ => ("browser", "", "the amux browser"),
    }
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// The approval links that carry context, keyed by `approval_ref`.
fn links_in(conn: &Connection) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let Ok(mut st) = conn.prepare(
        "SELECT approval_ref, card_id, meta, decision, decided_at, reason FROM _amux_approval_cards
         WHERE kind IN ('email','chat','social','outbound') ORDER BY filed_at DESC LIMIT 2000",
    ) else {
        return out;
    };
    let rows = st.query_map([], |r| {
        let meta: String = r.get(2)?;
        Ok((r.get::<_, String>(0)?, json!({
            "card": r.get::<_, Option<String>>(1)?,
            "meta": serde_json::from_str::<Value>(&meta).unwrap_or_else(|_| json!({})),
            "decision": r.get::<_, Option<String>>(3)?,
            "decided_at": r.get::<_, Option<f64>>(4)?,
            "reason": r.get::<_, Option<String>>(5)?,
        })))
    });
    if let Ok(rows) = rows {
        for (k, v) in rows.flatten() {
            out.insert(k, v);
        }
    }
    out
}

/// One item in the shape the tab renders.
#[allow(clippy::too_many_arguments)]
fn item(kind: &str, id: &str, channel: &str, state: &str, worker: &str, created: f64, text: &str, links: &HashMap<String, Value>) -> Map<String, Value> {
    let approval_ref = format!("{kind}:{id}");
    let link = links.get(&approval_ref);
    let ctx = link.map(|l| l["meta"]["outbound"].clone()).filter(Value::is_object).unwrap_or_else(|| json!({}));
    let (via, connector, connector_label) = route_of(kind, channel);
    let mut m = Map::new();
    m.insert("ref".into(), json!(approval_ref));
    m.insert("kind".into(), json!(kind));
    m.insert("id".into(), json!(id));
    m.insert("channel".into(), json!(channel));
    m.insert("state".into(), json!(state));
    m.insert("worker".into(), json!(worker));
    m.insert("created".into(), json!(created));
    m.insert("text".into(), json!(if text.is_empty() { s(&ctx, "text") } else { text.to_string() }));
    m.insert("action".into(), json!(s(&ctx, "action")));
    m.insert("account".into(), json!(s(&ctx, "account")));
    m.insert("to".into(), json!(s(&ctx, "to")));
    m.insert("target".into(), json!(s(&ctx, "target")));
    m.insert("subject".into(), json!(s(&ctx, "subject")));
    m.insert("reason".into(), json!(s(&ctx, "reason")));
    m.insert("parent".into(), ctx.get("parent").cloned().unwrap_or(Value::Null));
    m.insert("thread".into(), ctx.get("thread").cloned().unwrap_or(Value::Null));
    m.insert("notes".into(), json!(s(&ctx, "notes")));
    m.insert("via".into(), json!(via));
    m.insert("connector".into(), json!(connector));
    m.insert("connector_label".into(), json!(connector_label));
    // The approval card this hold filed. `decidable` is what the Approve
    // button needs: an open link `/api/approvals/decide` can resolve.
    m.insert("card".into(), link.and_then(|l| l["card"].as_str().map(str::to_string)).map(Value::from).unwrap_or(Value::Null));
    m.insert("decidable".into(), json!(state == "needs" && link.is_some_and(|l| l["decided_at"].is_null())));
    m.insert("decision_reason".into(), link.and_then(|l| l["reason"].as_str().map(str::to_string)).map(Value::from).unwrap_or(Value::Null));
    m
}

// ── States: one mapping per source, used by the list and the totals ──────

/// Every state's total over each source's whole record, which the list (capped
/// at HISTORY per source) cannot give.
type Totals = HashMap<&'static str, u64>;

fn add(t: &mut Totals, state: &'static str, n: u64) {
    *t.entry(state).or_insert(0) += n;
}

fn browser_state(st: &str) -> &'static str {
    match st {
        "held" => "needs",
        "scheduled" => "scheduled",
        "approved" | "sending" => "approved",
        "sent" | "posted" | "done" => "sent",
        "rejected" | "cancelled" | "withdrawn" => "declined",
        _ => "failed",
    }
}

fn social_state(status: &str, future: bool) -> &'static str {
    match status {
        "held" => "needs",
        "queued" if future => "scheduled",
        "queued" | "claimed" | "publishing" => "approved",
        "posted" => "sent",
        "cancelled" | "rejected" => "declined",
        _ => "failed",
    }
}

fn chat_state(st: &str) -> &'static str {
    match st {
        "held" => "needs",
        "approved" | "sending" => "approved",
        "sent" => "sent",
        "rejected" => "declined",
        _ => "failed",
    }
}

/// The table sources' totals, grouped in SQL.
/// `w` is the worker the view is for ('' for every worker), the same
/// predicate each source's list applies, so a worker's counts are its own.
fn table_totals(conn: &Connection, w: &str, t: &mut Totals) {
    let mut group = |sql: &str, map: &dyn Fn(&str, i64) -> &'static str| {
        let Ok(mut st) = conn.prepare(sql) else { return };
        let now = now() as i64;
        let Ok(rows) = st.query_map(rusqlite::params![now, w], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))) else { return };
        for (state, flag, n) in rows.flatten() {
            add(t, map(&state, flag), n as u64);
        }
    };
    group("SELECT state, 0, COUNT(*) FROM outbound_requests WHERE ?1 IS NOT NULL AND (?2 = '' OR worker = ?2) GROUP BY state", &|s, _| browser_state(s));
    group("SELECT status, scheduled_at > ?1, COUNT(*) FROM social_queue WHERE ?2 = '' OR session = ?2 GROUP BY 1, 2", &|s, f| social_state(s, f != 0));
    group("SELECT o.state, 0, COUNT(*) FROM bridge_outbound o LEFT JOIN conversation_posts p ON p.id = o.post_id
           WHERE ?1 IS NOT NULL AND (?2 = '' OR COALESCE(p.author_key, '') IN (?2, 'worker:' || ?2)) GROUP BY o.state", &|s, _| chat_state(s));
}

// ── Email ──────────────────────────────────────────────────────────────────

fn email_items(home: &Path, w: &str, links: &HashMap<String, Value>, out: &mut Vec<Value>, totals: &mut Totals) {
    for doc in crate::api::email_approval::list_pending(home) {
        let id = s(&doc, "id");
        if id.is_empty() || (!w.is_empty() && s(&doc, "session") != w) {
            continue;
        }
        let state = if crate::api::email_approval::is_scheduled(&doc) { "scheduled" } else { "needs" };
        add(totals, state, 1);
        out.push(email_item(&doc, &id, state, None, links, true));
    }
    // Decided drafts: renamed in place to .approved / .rejected / .expired.
    let dir = crate::api::email_approval::approvals_dir(home);
    // One worker's decided drafts are told apart only by reading each one,
    // so that read happens only for a worker's view.
    let mut done: Vec<(f64, std::path::PathBuf, &str, Option<Value>)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let state = if name.ends_with(".approved.json") {
                "sent"
            } else if name.ends_with(".rejected.json") || name.ends_with(".expired.json") {
                "declined"
            } else {
                continue;
            };
            let at = e.metadata().and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0);
            let doc = if w.is_empty() {
                None
            } else {
                match std::fs::read_to_string(e.path()).ok().and_then(|r| serde_json::from_str::<Value>(&r).ok()) {
                    Some(d) if s(&d, "session") == w => Some(d),
                    _ => continue,
                }
            };
            add(totals, state, 1);
            done.push((at, e.path(), state, doc));
        }
    }
    done.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (at, path, state, doc) in done.into_iter().take(HISTORY) {
        let Some(doc) = doc.or_else(|| std::fs::read_to_string(&path).ok().and_then(|r| serde_json::from_str::<Value>(&r).ok())) else { continue };
        let id = s(&doc, "id");
        if !id.is_empty() {
            out.push(email_item(&doc, &id, state, Some(at), links, false));
        }
    }
}

fn email_item(doc: &Value, id: &str, state: &str, decided: Option<f64>, links: &HashMap<String, Value>, pending: bool) -> Value {
    let p = &doc["payload"];
    let pv = &doc["preview"];
    // A pending draft carries its whole text in `review` (list_pending drops
    // the payload, and puts a scheduled edit there); a decided one in `payload`.
    let body = doc["review"]["body"].as_str().or_else(|| p["body"].as_str()).or_else(|| pv["body"].as_str()).unwrap_or("");
    let mut m = item("email", id, "email", state, &s(doc, "session"), doc["created"].as_f64().unwrap_or(0.0), body, links);
    // The preview is what the owner reviews: it names the recipients the
    // payload resolves to (a reply's are read from the thread).
    let ctx = pv["outbound"].clone();
    let pick = |k: &str, alt: &str| {
        let v = s(pv, k);
        if !v.is_empty() { v } else if !alt.is_empty() { s(&ctx, alt) } else { String::new() }
    };
    m.insert("to".into(), json!(pick("to", "to")));
    m.insert("cc".into(), json!(s(pv, "cc")));
    let from = pick("from", "account");
    m.insert("account".into(), json!(if from.is_empty() { s(p, "from") } else { from }));
    m.insert("subject".into(), json!(pick("subject", "subject")));
    let endpoint = s(doc, "endpoint");
    let ctx_action = s(&ctx, "action");
    let action = if !ctx_action.is_empty() {
        ctx_action
    } else if endpoint == "reply" {
        // The preview records it for a pending draft; the payload for a decided one.
        if pv["reply_all"].as_bool().or_else(|| p["reply_all"].as_bool()) == Some(true) { "reply all".into() } else { "reply".into() }
    } else {
        "send".into()
    };
    m.insert("action".into(), json!(action));
    if ctx.is_object() {
        for k in ["reason", "notes"] {
            if m.get(k).and_then(Value::as_str).is_none_or(str::is_empty) {
                m.insert(k.into(), json!(s(&ctx, k)));
            }
        }
        for k in ["parent", "thread"] {
            if m.get(k).is_none_or(Value::is_null) {
                m.insert(k.into(), ctx.get(k).cloned().unwrap_or(Value::Null));
            }
        }
    }
    m.insert("attachments".into(), json!(if pending {
        doc["review"]["attachments"].as_array().cloned().unwrap_or_default()
    } else {
        p["attachments"].as_array().map(|a| a.iter().enumerate().map(|(i, x)| json!({
            "index": i, "filename": x["filename"].as_str().map(str::to_string).or_else(|| x["path"].as_str()
                .and_then(|q| Path::new(q).file_name()).map(|n| n.to_string_lossy().into_owned())).unwrap_or_else(|| "attachment".into()),
            "size": Value::Null, "ok": false,
        })).collect::<Vec<_>>()).unwrap_or_default()
    }));
    // What the worker wrote, when the approver changed it: `text` is what goes
    // out, or went.
    if let Some(d) = doc["owner_edit"]["draft"].as_str().or_else(|| doc["review"]["draft"].as_str()).filter(|d| d.trim() != body.trim()) {
        m.insert("draft_text".into(), json!(d));
    }
    if let Some(at) = doc["scheduled"]["send_at"].as_f64() {
        m.insert("scheduled_at".into(), json!(at));
    }
    if let Some(at) = decided {
        m.insert(if state == "sent" { "sent_at" } else { "decided_at" }.into(), json!(at));
    }
    // The CRM touch this email carries out, when its worker named one (a
    // decided draft keeps its payload; a pending one's is not listed).
    let touch = s(p, "crm_touch_id");
    if !touch.trim().is_empty() {
        m.insert("crm_touch".into(), json!(touch.trim()));
    }
    // Withdrawn by the lane that parked it (POST /api/email/approvals/{id}/withdraw):
    // still the `declined` bucket (nothing went out), labelled for what it was.
    if doc["withdrawn"].as_bool() == Some(true) {
        m.insert("withdrawn".into(), json!(true));
        m.insert("withdrawn_by".into(), json!(s(doc, "withdrawn_by")));
        m.insert("outcome".into(), json!("withdrawn"));
    }
    // An email is decidable from its own endpoint whether or not a card links it.
    m.insert("decidable".into(), json!(state == "needs"));
    m.insert("editable".into(), json!(pending));
    Value::Object(m)
}

// ── Browser-typed (outbound_requests) ─────────────────────────────────────

fn browser_items(conn: &Connection, w: &str, links: &HashMap<String, Value>, out: &mut Vec<Value>) {
    let Ok(mut st) = conn.prepare(
        "SELECT id, worker, channel, action, account, recipient, target_url, host, body, state, created_at, decided_at,
                done_at, result_url, result_note, window_until, decision_note, send_at, draft_body, decided_by,
                CASE WHEN json_valid(context) THEN json_object('attachments', json_extract(context, '$.attachments'), 'links', json_extract(context, '$.links')) END
         FROM outbound_requests WHERE ?2 = '' OR worker = ?2 ORDER BY (state='held') DESC, id DESC LIMIT ?1",
    ) else {
        return;
    };
    let rows = st.query_map(rusqlite::params![HISTORY as i64 + 200, w], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
            r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, String>(7)?,
            r.get::<_, String>(8)?, r.get::<_, String>(9)?, r.get::<_, i64>(10)?, r.get::<_, Option<i64>>(11)?,
            r.get::<_, Option<i64>>(12)?, r.get::<_, String>(13)?, r.get::<_, String>(14)?, r.get::<_, Option<i64>>(15)?,
            r.get::<_, String>(16)?, r.get::<_, Option<i64>>(17)?, (r.get::<_, String>(18)?, r.get::<_, String>(19)?), r.get::<_, Option<String>>(20)?))
    });
    let Ok(rows) = rows else { return };
    for (id, worker, channel, action, account, to, target, host, body, st_, created, decided, done, url, note, window, dnote, send_at, (draft, decided_by), extra) in rows.flatten() {
        let label = crate::api::outbound::id_label(id);
        let state = browser_state(&st_);
        let mut m = item("outbound", &label, &channel, state, &worker, created as f64, &body, links);
        // Taken back by the worker that filed it, shown like a withdrawn email.
        if st_ == "withdrawn" {
            m.insert("withdrawn".into(), json!(true));
            m.insert("withdrawn_by".into(), json!(worker));
            m.insert("outcome".into(), json!("withdrawn"));
        }
        m.insert("recorded_by".into(), json!(decided_by));
        m.insert("action".into(), json!(action));
        m.insert("account".into(), json!(account));
        m.insert("to".into(), json!(to));
        m.insert("target".into(), json!(target));
        m.insert("host".into(), json!(host));
        // The files and links the worker filed with it (OUT-42: the owner was
        // asked to approve a reply whose files the list never showed).
        let extra: Value = extra.and_then(|e| serde_json::from_str(&e).ok()).unwrap_or(Value::Null);
        m.insert("attachments".into(), json!(crate::api::outbound_files::for_feed(&crate::api::outbound_files::of(&extra))));
        m.insert("links".into(), extra.get("links").filter(|l| l.is_array()).cloned().unwrap_or_else(|| json!([])));
        if let Some(d) = decided {
            m.insert("decided_at".into(), json!(d));
        }
        if let Some(d) = done {
            m.insert("sent_at".into(), json!(d));
        }
        if let Some(w) = window {
            m.insert("window_until".into(), json!(w));
        }
        m.insert("result_url".into(), json!(url));
        if !note.is_empty() {
            m.insert("result_note".into(), json!(note));
        }
        if !dnote.is_empty() && m.get("decision_reason").is_none_or(Value::is_null) {
            m.insert("decision_reason".into(), json!(dnote));
        }
        // A message the server sends itself takes the email primitives: the
        // owner may edit and schedule it before approving, and cancel it
        // while it is scheduled.
        let direct = crate::api::outbound::server_sends(&channel);
        m.insert("server_sends".into(), json!(direct));
        // Every held message takes the owner's words (AF-1661); one the worker
        // posts itself is told the edited text with its approval.
        m.insert("editable".into(), json!(state == "needs"));
        m.insert("schedulable".into(), json!(direct && state == "needs"));
        m.insert("cancellable".into(), json!(direct && (st_ == "scheduled" || (st_ == "approved" && direct))));
        if let Some(t) = send_at {
            m.insert("scheduled_at".into(), json!(t));
        }
        if !draft.is_empty() {
            m.insert("draft_text".into(), json!(draft));
        }
        if state == "failed" && !note.is_empty() {
            m.insert("error".into(), json!(note));
        }
        out.push(Value::Object(m));
    }
}

// ── CRM touches ───────────────────────────────────────────────────────────

/// A CRM touch's state in this feed: drafted waits for the owner; planned has
/// no text yet and is not shown.
fn crm_state(status: &str) -> Option<&'static str> {
    match status {
        "drafted" => Some("needs"),
        "approved" => Some("approved"),
        "done" => Some("sent"),
        "skipped" => Some("declined"),
        "failed" => Some("failed"),
        _ => None,
    }
}

/// Why a drafted touch cannot be approved yet (shown as "blocked" in Outbound):
/// the person opted out, bounced or is do-not-contact, or the text breaks the
/// voice with no override. Empty when it can.
fn crm_blocked(unsub: bool, bounced: bool, status: &str, voice: &str) -> String {
    if unsub {
        return "they unsubscribed".into();
    }
    if bounced {
        return "their email bounced".into();
    }
    if status == "do_not_contact" {
        return "marked do not contact".into();
    }
    let v: Value = serde_json::from_str(voice).unwrap_or(Value::Null);
    if v["ok"] == false && v["override"].as_str().is_none_or(str::is_empty) {
        let p: Vec<&str> = v["problems"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        return format!("voice: {}", if p.is_empty() { "does not fit".to_string() } else { p.join("; ") });
    }
    String::new()
}

/// `crm` is this source's own count per state over its whole record: the
/// Outbound tab filtered to CRM touches (the CRM tab's Outbound entry) shows
/// these, and the CRM tab's badge (crm summary `outbound_needs`) counts the
/// same drafted outward touches.
fn crm_items(conn: &Connection, accounts: &[String], w: &str, links: &HashMap<String, Value>, out: &mut Vec<Value>, totals: &mut Totals, crm: &mut Totals) {
    if let Ok(mut st) = conn.prepare("SELECT status, action, COUNT(*) FROM crm_touches WHERE deleted IS NULL AND (?1 = '' OR assignee = ?1) GROUP BY status, action") {
        if let Ok(rows) = st.query_map([w], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))) {
            for (status, action, n) in rows.flatten() {
                if let Some(state) = crm_state(&status).filter(|_| crate::api::crm_outbound::outward(&action)) {
                    add(totals, state, n as u64);
                    add(crm, state, n as u64);
                }
            }
        }
    }
    let Ok(mut st) = conn.prepare(
        "SELECT t.id, t.assignee, t.channel, t.action, t.body, t.status, t.created, t.approved_at, t.done_at, t.result,
                t.result_url, t.target_url, t.sequence, t.step, COALESCE(t.voice_check,''), COALESCE(c.name,''),
                COALESCE(c.email,''), COALESCE(c.linkedin,''), c.unsubscribed_at IS NOT NULL, c.bounced_at IS NOT NULL,
                COALESCE(c.status,''), COALESCE(a.name,''), COALESCE(t.mailbox,''), COALESCE(t.contact_id,''), COALESCE(t.approved_by,''),
                COALESCE((SELECT e.before FROM crm_voice_examples e WHERE e.touch_id=t.id AND e.kind='owner_edit' ORDER BY e.id LIMIT 1),'')
         FROM crm_touches t LEFT JOIN crm_contacts c ON c.id=t.contact_id LEFT JOIN crm_accounts a ON a.id=t.account_id
         WHERE t.deleted IS NULL AND t.status <> 'planned' AND (?2 = '' OR t.assignee = ?2)
         ORDER BY (t.status='drafted') DESC, CASE WHEN t.status='drafted' THEN t.rowid END ASC, t.updated DESC LIMIT ?1",
    ) else {
        return;
    };
    let rows = st.query_map(rusqlite::params![HISTORY as i64 + 2000, w], |r| {
        Ok((
            (r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?),
            (r.get::<_, i64>(6)?, r.get::<_, Option<i64>>(7)?, r.get::<_, Option<i64>>(8)?, r.get::<_, String>(9)?, r.get::<_, String>(10)?, r.get::<_, String>(11)?),
            (r.get::<_, String>(12)?, r.get::<_, i64>(13)?, r.get::<_, String>(14)?, r.get::<_, String>(15)?, r.get::<_, String>(16)?, r.get::<_, String>(17)?),
            (r.get::<_, bool>(18)?, r.get::<_, bool>(19)?, r.get::<_, String>(20)?, r.get::<_, String>(21)?, r.get::<_, String>(22)?, r.get::<_, String>(23)?),
            (r.get::<_, String>(24)?, r.get::<_, String>(25)?),
        ))
    });
    // Waiting drafts in the order they were written, so ties in `created`
    // (one second) keep that order through the feed's stable sort below.
    let Ok(rows) = rows else { return };
    let mut decided = 0usize;
    for ((id, worker, channel, action, body, status), (created, approved, done, result, url, target), (seq, step, voice, name, email, linkedin), (unsub, bounced, cstatus, account, mailbox, contact_id), (approved_by, first_draft)) in rows.flatten() {
        if !crate::api::crm_outbound::outward(&action) {
            continue;
        }
        let Some(state) = crm_state(&status) else { continue };
        if state != "needs" {
            if decided >= HISTORY {
                continue;
            }
            decided += 1;
        }
        let (subject, text) = match body.strip_prefix("Subject:").and_then(|b| b.split_once('\n')) {
            Some((subj, rest)) if channel == "email" => (subj.trim().to_string(), rest.trim_start().to_string()),
            _ => (String::new(), body.clone()),
        };
        let mut m = item("crm", &id, &channel, state, &worker, created as f64, &text, links);
        let who = if name.is_empty() { account.clone() } else { name.clone() };
        m.insert("action".into(), json!(action));
        m.insert("to".into(), json!(if channel == "email" && !email.is_empty() { email.clone() } else { who.clone() }));
        m.insert("to_name".into(), json!(who));
        m.insert("target".into(), json!(if target.is_empty() && channel == "linkedin" { linkedin.clone() } else { target.clone() }));
        m.insert("subject".into(), json!(subject));
        // WHICH INBOX IT GOES FROM (owner, 2026-12-08: "these need to say the
        // email that is sending it"). A pooled cold email's inbox is assigned
        // when the touch is drafted or approved (crm_mailboxes::pick) and was
        // never read here, so 52 of 55 waiting emails had one and the
        // approval list showed none. Not assigned yet: the pool it picks from.
        if channel == "email" {
            let from = if !mailbox.is_empty() {
                mailbox.clone()
            } else {
                let pool = if seq.is_empty() { Vec::new() } else { crate::api::crm_mailboxes::sequence_pool(conn, &seq) };
                match pool.len() {
                    0 => String::new(),
                    1 => pool[0].clone(),
                    _ => format!("one of {} (picked when it sends)", pool.join(", ")),
                }
            };
            // A ONE-OFF email has no pool: offer the owner's connected accounts
            // (owner, 2026-12-21: the address was missing from the card).
            let from = if from.is_empty() && seq.is_empty() && state == "needs" && !accounts.is_empty() {
                m.insert("from_options".into(), json!(accounts));
                crate::api::crm_mailboxes::one_off_from(conn, &id, accounts).unwrap_or_default()
            } else {
                from
            };
            if !from.is_empty() {
                if !mailbox.is_empty() {
                    m.insert("connector_label".into(), json!(format!("Gmail, from {mailbox}")));
                }
                m.insert("account".into(), json!(from));
            }
        }
        m.insert("reason".into(), json!(if seq.is_empty() { "a one-off CRM touch".to_string() } else { format!("step {step} of sequence {seq}") }));
        // The person and the sequence step, so the Outbound tab can open the
        // person in the CRM and say where the touch sits.
        m.insert("recorded_by".into(), json!(approved_by));
        if !first_draft.trim().is_empty() && first_draft.trim() != body.trim() {
            let d = first_draft.strip_prefix("Subject:").and_then(|b| b.split_once('\n')).filter(|_| channel == "email").map(|(_, r)| r.trim_start()).unwrap_or(&first_draft);
            m.insert("draft_text".into(), json!(d));
        }
        m.insert("contact_id".into(), json!(contact_id));
        m.insert("sequence".into(), json!(seq));
        m.insert("step".into(), json!(step));
        // The steps an approval of this one approves with it, the same card
        // the CRM shows (AF-1672: the Outbound tab showed only "step 1 of").
        if state == "needs" {
            if let Some(later) = crate::api::crm_agent::later_copy(conn, &seq, &contact_id, step) {
                m.insert("later_copy".into(), later);
            }
        }
        if let Some(a) = approved {
            m.insert("decided_at".into(), json!(a));
        }
        if let Some(d) = done {
            m.insert("sent_at".into(), json!(d));
        }
        m.insert("result_url".into(), json!(url));
        if !result.is_empty() {
            m.insert("result_note".into(), json!(result));
        }
        let mut blocked = if state == "needs" { crm_blocked(unsub, bounced, &cstatus, &voice) } else { String::new() };
        // SAY IT BEFORE THE CLICK (owner, 12-09 screenshot of TCH-1066): an
        // email the CRM would refuse at approval for having no Subject line
        // showed an Approve button, and the reason only after it was pressed.
        // Same test as the approve path (crm_mailboxes::subject_refusal).
        if blocked.is_empty() && state == "needs" && channel == "email" {
            if let Some(why) = crate::api::crm_mailboxes::subject_refusal(conn, &id) {
                tracing::info!(target: "amux::outbound", touch = %id, measured = true, n_considered = 1,
                    verdict = "outbound_feed_subject_missing_shown", "an email the CRM would refuse for no Subject is flagged before approval");
                blocked = format!("no Subject line: {why}");
            }
        }
        m.insert("decidable".into(), json!(state == "needs" && blocked.is_empty()));
        // A drafted touch with words is edited through the CRM's own PATCH,
        // which checks the voice and keeps the owner's edit as an example.
        m.insert("editable".into(), json!(state == "needs" && !text.trim().is_empty()));
        if !blocked.is_empty() {
            // The owner is already looking at it (here or in the CRM tab, one
            // list): say what can move it, not where to go.
            m.insert("blocked".into(), json!(blocked));
            m.insert("decision_reason".into(), json!(format!(
                "Cannot be approved yet: {blocked}. Edit it, ask its worker to redraft it, or discard it so the worker moves on.")));
        }
        out.push(Value::Object(m));
    }
}

// ── Social posts ──────────────────────────────────────────────────────────

fn social_items(conn: &Connection, w: &str, links: &HashMap<String, Value>, out: &mut Vec<Value>) {
    let Ok(mut st) = conn.prepare(
        "SELECT id, platform, account, draft, scheduled_at, status, error, url, session, created_at, updated_at
         FROM social_queue WHERE ?2 = '' OR session = ?2 ORDER BY (status='held') DESC, id DESC LIMIT ?1",
    ) else {
        return;
    };
    let rows = st.query_map(rusqlite::params![HISTORY as i64 + 200, w], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?, r.get::<_, String>(5)?, r.get::<_, Option<String>>(6)?, r.get::<_, String>(7)?,
            r.get::<_, String>(8)?, r.get::<_, i64>(9)?, r.get::<_, i64>(10)?))
    });
    let Ok(rows) = rows else { return };
    let t = now() as i64;
    for (id, platform, account, draft, when, status, error, url, session, created, updated) in rows.flatten() {
        let d: Value = serde_json::from_str(&draft).unwrap_or_else(|_| json!({}));
        let state = social_state(&status, when > t);
        let mut m = item("social", &id.to_string(), &platform, state, &session, created as f64, &s(&d, "caption"), links);
        m.insert("action".into(), json!("post"));
        m.insert("account".into(), json!(account));
        if m.get("subject").and_then(Value::as_str).is_none_or(str::is_empty) {
            m.insert("subject".into(), json!(s(&d, "title")));
        }
        m.insert("scheduled_at".into(), json!(when));
        if state == "sent" {
            m.insert("sent_at".into(), json!(updated));
        }
        m.insert("result_url".into(), json!(url));
        if let Some(e) = error.filter(|e| !e.is_empty()) {
            m.insert("error".into(), json!(e));
        }
        let file = s(&d, "file");
        if !file.is_empty() {
            let name = Path::new(&file).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(file.clone());
            m.insert("attachments".into(), json!([{"index": 0, "filename": name, "path": file, "size": Value::Null, "ok": false}]));
        }
        out.push(Value::Object(m));
    }
}

// ── Chat bridge replies ───────────────────────────────────────────────────

fn chat_items(conn: &Connection, w: &str, links: &HashMap<String, Value>, out: &mut Vec<Value>) {
    let Ok(mut st) = conn.prepare(
        "SELECT o.id, o.platform, o.conversation, o.state, o.error, o.created_at, o.sent_at,
                COALESCE(p.body, ''), COALESCE(p.author_key, ''), COALESCE(p.conv, '')
         FROM bridge_outbound o LEFT JOIN conversation_posts p ON p.id = o.post_id
         WHERE ?2 = '' OR COALESCE(p.author_key, '') IN (?2, 'worker:' || ?2)
         ORDER BY (o.state='held') DESC, o.created_at DESC LIMIT ?1",
    ) else {
        return;
    };
    let rows = st.query_map(rusqlite::params![HISTORY as i64 + 200, w], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?, r.get::<_, i64>(5)?, r.get::<_, Option<i64>>(6)?,
            r.get::<_, String>(7)?, r.get::<_, String>(8)?, r.get::<_, String>(9)?))
    });
    let Ok(rows) = rows else { return };
    for (id, platform, conversation, st_, error, created, sent, body, author, conv) in rows.flatten() {
        let state = chat_state(&st_);
        // created_at is milliseconds in this table.
        let created_s = if created > 100_000_000_000 { created as f64 / 1000.0 } else { created as f64 };
        let worker = author.trim_start_matches("worker:").to_string();
        let mut m = item("chat", &id, &platform, state, &worker, created_s, &body, links);
        if m.get("to").and_then(Value::as_str).is_none_or(str::is_empty) {
            m.insert("to".into(), json!(conversation));
        }
        m.insert("conv".into(), json!(conv));
        if m.get("action").and_then(Value::as_str).is_none_or(str::is_empty) {
            m.insert("action".into(), json!("message"));
        }
        if let Some(t) = sent {
            m.insert("sent_at".into(), json!(if t > 100_000_000_000 { t as f64 / 1000.0 } else { t as f64 }));
        }
        if let Some(e) = error.filter(|e| !e.is_empty()) {
            m.insert("error".into(), json!(e));
        }
        out.push(Value::Object(m));
    }
}

// ── CRM ────────────────────────────────────────────────────────────────────

/// The first email address in a recipient list.
fn first_email(to: &str) -> Option<String> {
    to.split([',', ';']).find_map(|part| {
        let p = part.trim();
        let addr = match (p.rfind('<'), p.rfind('>')) {
            (Some(a), Some(b)) if b > a => &p[a + 1..b],
            _ => p,
        };
        let addr = addr.trim().to_ascii_lowercase();
        // local@domain.tld: a handle like `@rio` has no local part.
        let ok = addr.split_once('@').is_some_and(|(l, d)| !l.is_empty() && d.contains('.') && !d.starts_with('.'))
            && !addr.contains(' ');
        ok.then_some(addr)
    })
}

/// The CRM contact and company a recipient matches, by email or handle.
pub fn crm_for(conn: &Connection, channel: &str, to: &str, target: &str) -> Value {
    let contact = |sql: &str, key: &str| -> Option<Value> {
        conn.query_row(sql, [key], |r| Ok(json!({
            "id": r.get::<_, String>(0)?, "name": r.get::<_, Option<String>>(1)?, "role": r.get::<_, Option<String>>(2)?,
            "company": r.get::<_, Option<String>>(3)?, "email": r.get::<_, Option<String>>(4)?,
            "status": r.get::<_, Option<String>>(5)?, "account_id": r.get::<_, Option<String>>(6)?,
            "linkedin": r.get::<_, Option<String>>(7)?, "twitter": r.get::<_, Option<String>>(8)?,
        }))).optional().ok().flatten()
    };
    const COLS: &str = "id, name, role, company, email, status, account_id, linkedin, twitter";
    let found = if let Some(email) = first_email(to) {
        contact(&format!("SELECT {COLS} FROM crm_contacts WHERE deleted IS NULL AND lower(email) = ?1 LIMIT 1"), &email)
    } else {
        let handle = to.trim().trim_start_matches('@').to_ascii_lowercase();
        let col = match channel {
            "x" | "twitter" => Some("twitter"),
            "linkedin" => Some("linkedin"),
            _ => None,
        };
        col.and_then(|c| {
            let key = if !target.is_empty() && c == "linkedin" { target.to_ascii_lowercase() } else { handle.clone() };
            (!key.is_empty()).then(|| contact(&format!(
                "SELECT {COLS} FROM crm_contacts WHERE deleted IS NULL AND {c} <> '' AND (lower({c}) = ?1 OR instr(?1, lower({c})) > 0 OR instr(lower({c}), ?1) > 0) LIMIT 1"), &key)).flatten()
        })
    };
    let Some(c) = found else { return Value::Null };
    enrich(conn, c)
}

/// The CRM contact a touch belongs to, by its id (AF-1672): a CRM touch is
/// never matched by its recipient text. TCH-952 (a LinkedIn connect for the
/// owner) showed a templates e2e contact, because the LinkedIn match is a
/// loose `instr` with LIMIT 1.
pub fn crm_for_id(conn: &Connection, contact_id: &str) -> Value {
    let c = conn.query_row(
        "SELECT id, name, role, company, email, status, account_id, linkedin, twitter FROM crm_contacts WHERE id = ?1 AND deleted IS NULL",
        [contact_id],
        |r| Ok(json!({
            "id": r.get::<_, String>(0)?, "name": r.get::<_, Option<String>>(1)?, "role": r.get::<_, Option<String>>(2)?,
            "company": r.get::<_, Option<String>>(3)?, "email": r.get::<_, Option<String>>(4)?,
            "status": r.get::<_, Option<String>>(5)?, "account_id": r.get::<_, Option<String>>(6)?,
            "linkedin": r.get::<_, Option<String>>(7)?, "twitter": r.get::<_, Option<String>>(8)?,
        })),
    ).optional().ok().flatten();
    match c {
        Some(c) => enrich(conn, c),
        None => Value::Null,
    }
}

/// A contact's company and last interaction, for the Outbound side panel.
fn enrich(conn: &Connection, mut c: Value) -> Value {
    if let Some(aid) = c["account_id"].as_str().filter(|a| !a.is_empty()).map(str::to_string) {
        let acct = conn.query_row(
            "SELECT id, name, domain, status, industry FROM crm_accounts WHERE id = ?1 AND deleted IS NULL",
            [&aid],
            |r| Ok(json!({"id": r.get::<_, String>(0)?, "name": r.get::<_, Option<String>>(1)?, "domain": r.get::<_, Option<String>>(2)?,
                "status": r.get::<_, Option<String>>(3)?, "industry": r.get::<_, Option<String>>(4)?})),
        ).optional().ok().flatten();
        c["account"] = acct.unwrap_or(Value::Null);
    }
    let last = conn.query_row(
        "SELECT MAX(date) FROM crm_interactions WHERE contact_id = ?1",
        [c["id"].as_str().unwrap_or("")],
        |r| r.get::<_, Option<String>>(0),
    ).ok().flatten();
    c["last_touch"] = json!(last);
    c
}

// ── The route ─────────────────────────────────────────────────────────────

#[derive(serde::Deserialize, Default)]
pub struct FeedQuery {
    /// One of [`STATES`], or `all` (the default).
    #[serde(default)]
    pub state: Option<String>,
    /// One worker's items only (a worker's own Outbound tab). Each item's
    /// `worker`: the requesting session for email, browser and social, the
    /// author for a chat reply, the assignee for a CRM touch. Every count in
    /// the reply (per state, per channel, per kind) is over that worker's
    /// items, so the tab's chips describe what it lists.
    #[serde(default)]
    pub worker: Option<String>,
}

/// Every item from every source, newest first, with the count per state.
/// One send, one row (owner, 2026-12-09: outbound, CRM and sequences
/// cohesive). A worker that carries out a CRM touch through the email API
/// leaves two records of the same email: the touch, done, and the released
/// approval, sent. Both were listed and both counted, so the feed showed the
/// email twice and only one row named the sequence. A sent approval whose
/// touch is listed as sent folds into the touch row, which gains the approval
/// id and, when it had none, the inbox. Returns how many were folded; the
/// caller takes them out of the sent count. A waiting or declined approval is
/// a different decision from its touch and stays its own row.
fn fold_sent_touch_emails(items: &mut Vec<Value>) -> usize {
    let touches: HashMap<String, usize> = items
        .iter()
        .enumerate()
        .filter(|(_, it)| it["kind"] == "crm" && it["state"] == "sent")
        .filter_map(|(i, it)| it["id"].as_str().map(|id| (id.to_string(), i)))
        .collect();
    let mut drop = Vec::new();
    for (i, it) in items.iter().enumerate() {
        if it["kind"] != "email" || it["state"] != "sent" {
            continue;
        }
        if let Some(&t) = it["crm_touch"].as_str().and_then(|id| touches.get(id)) {
            drop.push((i, t));
        }
    }
    for &(i, t) in &drop {
        let (apr, account) = (items[i]["id"].clone(), items[i]["account"].clone());
        let touch = &mut items[t];
        touch["email_approval"] = apr;
        if touch["account"].as_str().is_none_or(str::is_empty) {
            touch["account"] = account;
        }
    }
    let gone: std::collections::HashSet<usize> = drop.iter().map(|(i, _)| *i).collect();
    let mut i = 0;
    items.retain(|_| {
        let keep = !gone.contains(&i);
        i += 1;
        keep
    });
    if !gone.is_empty() {
        tracing::debug!(target: "amux::outbound", folded = gone.len(), measured = true, n_considered = gone.len(),
            verdict = "outbound_feed_touch_email_folded", "a sent approval that carried out a CRM touch is shown once, on the touch");
    }
    gone.len()
}

/// For one worker's view, how many listed items each rule admitted, and how
/// many rows carry a label that rule does not explain (AF-1781). Every source
/// but sequences admits by the item's own worker (requester, author,
/// assignee), so its row must read that worker; a sequence is admitted as its
/// owner (`worker` is the view's) or as the writer of one of its drafts (the
/// view's worker is in `touches_by`). A sequence row with no `matched_by` in a
/// worker's view means the fold admitted it with no rule, which is the
/// original bug, and counts as a mismatch. Null for the fleet view.
fn matched_by(w: &str, items: &[Value]) -> (Value, Value) {
    if w.is_empty() {
        return (Value::Null, Value::Null);
    }
    let mut by: Map<String, Value> = ["worker", "sequence_owner", "sequence_touches"].iter().map(|k| (k.to_string(), json!(0))).collect();
    let mut bad = Vec::new();
    for it in items {
        let seq = it["is_sequence"] == true;
        let rule = it["matched_by"].as_str().unwrap_or(if seq { "none" } else { "worker" });
        let ok = match rule {
            "worker" | "sequence_owner" => it["worker"] == w,
            "sequence_touches" => it["touches_by"].as_array().is_some_and(|a| a.iter().any(|t| t == w)),
            _ => false,
        };
        let n = by.entry(rule.to_string()).or_insert(json!(0));
        *n = json!(n.as_u64().unwrap_or(0) + 1);
        if !ok {
            bad.push(it["ref"].as_str().unwrap_or("").to_string());
        }
    }
    if !bad.is_empty() {
        tracing::warn!(target: "amux::outbound", worker = w, n = bad.len(), refs = %bad.join(","), measured = true, n_considered = items.len(),
            verdict = "outbound_feed_label_disagrees_with_rule", "a worker's Outbound feed listed a row whose worker label its matching rule does not explain");
    }
    (Value::Object(by), json!(bad.len()))
}

pub fn build(conn: &Connection, home: &Path, q: &FeedQuery) -> Value {
    let links = links_in(conn);
    let w = q.worker.as_deref().map(str::trim).unwrap_or("");
    let mut items = Vec::new();
    let mut totals = Totals::new();
    email_items(home, w, &links, &mut items, &mut totals);
    table_totals(conn, w, &mut totals);
    browser_items(conn, w, &links, &mut items);
    let mut crm_totals = Totals::new();
    crm_items(conn, &crate::integrations::email::connected_accounts_in(home), w, &links, &mut items, &mut totals, &mut crm_totals);
    // A sequence's drafts wait as ONE item for its approval, and the ones its
    // approval covers read scheduled (api/crm_seq_approval.rs).
    crate::api::crm_seq_approval::fold_feed(conn, w, &mut items, &mut totals, &mut crm_totals);
    social_items(conn, w, &links, &mut items);
    chat_items(conn, w, &links, &mut items);
    let folded = fold_sent_touch_emails(&mut items);
    // Over the same items as `listed`.
    let (matched_by, label_mismatch) = matched_by(w, &items);
    if folded > 0 {
        let n = totals.entry("sent").or_insert(0);
        *n = n.saturating_sub(folded as u64);
    }
    // Counts are over each source's whole record; the list keeps the
    // waiting items and the latest HISTORY decided ones per source.
    let counts: Map<String, Value> = STATES.iter().map(|s| (s.to_string(), json!(totals.get(s).copied().unwrap_or(0)))).collect();
    let n_considered: u64 = totals.values().sum();
    // Per-kind counts over the whole record, for a view filtered to one kind.
    let crm_counts: Map<String, Value> = STATES.iter().map(|s| (s.to_string(), json!(crm_totals.get(s).copied().unwrap_or(0)))).collect();
    let listed = items.len();
    let mut channels: Map<String, Value> = Map::new();
    for it in &items {
        let st = it["state"].as_str().unwrap_or("");
        let ch = it["channel"].as_str().unwrap_or("").to_string();
        let e = channels.entry(ch).or_insert_with(|| json!({"total": 0, "needs": 0, "via": it["via"], "connector": it["connector"], "connector_label": it["connector_label"]}));
        e["total"] = json!(e["total"].as_u64().unwrap_or(0) + 1);
        if st == "needs" {
            e["needs"] = json!(e["needs"].as_u64().unwrap_or(0) + 1);
        }
    }
    let want = q.state.as_deref().filter(|s| !s.is_empty() && *s != "all");
    let mut items: Vec<Value> = items.into_iter().filter(|it| want.is_none_or(|w| it["state"] == w)).collect();
    // Waiting items oldest first (the longest wait is the most urgent);
    // everything else newest first.
    let key = |it: &Value| it["sent_at"].as_f64().or_else(|| it["decided_at"].as_f64()).unwrap_or_else(|| it["created"].as_f64().unwrap_or(0.0));
    items.sort_by(|a, b| {
        let (an, bn) = (a["state"] == "needs", b["state"] == "needs");
        bn.cmp(&an).then_with(|| if an && bn { key(a).total_cmp(&key(b)) } else { key(b).total_cmp(&key(a)) })
    });
    for it in items.iter_mut() {
        let crm = match (it["kind"].as_str(), it["contact_id"].as_str().filter(|c| !c.is_empty())) {
            (Some("crm"), Some(cid)) => crm_for_id(conn, cid),
            _ => crm_for(conn, it["channel"].as_str().unwrap_or(""), it["to"].as_str().unwrap_or(""), it["target"].as_str().unwrap_or("")),
        };
        it["crm"] = crm;
    }
    // Who asked, edited, approved and sent each one (attribution.rs).
    crate::api::attribution::annotate(conn, home, &mut items);
    json!({
        "items": items, "counts": counts, "channels": channels, "states": STATES,
        "kinds": {"crm": {"counts": crm_counts, "n_considered": crm_totals.values().sum::<u64>()}},
        "measured": true, "n_considered": n_considered, "listed": listed, "folded": folded,
        "worker": if w.is_empty() { Value::Null } else { json!(w) },
        "matched_by": matched_by, "label_mismatch": label_mismatch,
        "sources": ["email", "chat", "social", "outbound", "crm"],
        "history_per_source": HISTORY,
    })
}

async fn feed(State(state): State<AppState>, Query(q): Query<FeedQuery>) -> Response {
    let store = state.store.clone();
    let home = crate::config::amux_home();
    let t0 = std::time::Instant::now();
    let res = tokio::task::spawn_blocking(move || {
        let conn = store.read().map_err(|e| e.to_string())?;
        Ok::<Value, String>(build(&conn, &home, &q))
    })
    .await;
    let msg = match res {
        Ok(Ok(v)) => {
            tracing::debug!(n = v["n_considered"].as_u64().unwrap_or(0), ms = t0.elapsed().as_millis() as u64,
                verdict = "outbound_feed_built", "outbound feed");
            return Json(v).into_response();
        }
        Ok(Err(e)) => e,
        Err(e) => e.to_string(),
    };
    tracing::warn!(error = %msg, verdict = "outbound_feed_failed", "the outbound feed could not be built");
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"measured": false, "n_considered": 0, "why_unmeasured": msg, "items": [], "counts": {}}))).into_response()
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/outbound/feed", axum::routing::get(feed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        crate::db::migrate::test_memdb()
    }

    #[test]
    fn each_channel_names_how_it_goes_out() {
        assert_eq!(route_of("email", "email"), ("api", "google-gmail", "Gmail"));
        assert_eq!(route_of("chat", "slack").0, "api");
        assert_eq!(route_of("chat", "whatsapp_app").0, "mac_app");
        assert_eq!(route_of("social", "devto").0, "api");
        assert_eq!(route_of("social", "linkedin").0, "browser");
        assert_eq!(route_of("outbound", "x").0, "browser");
    }

    /// The route census (`GET /api/debug/routes`) and the request log read
    /// ROUTE_TABLE, and tests/route_table.rs only scans mod.rs, so a route
    /// declared in this merged sub-router would be unlogged without this.
    #[test]
    fn the_feed_route_is_in_the_route_table() {
        assert!(
            crate::api::request_log::ROUTE_TABLE.iter().any(|r| r.path == "/api/outbound/feed" && r.methods.contains(&"GET")),
            "GET /api/outbound/feed must be in request_log::ROUTE_TABLE"
        );
    }

    #[test]
    fn the_first_address_is_read_from_a_named_list() {
        assert_eq!(first_email("Max <Max@TREYRESEARCH.com>, d@treyresearch.com").as_deref(), Some("max@treyresearch.com"));
        assert_eq!(first_email("@rio_longacre"), None);
    }

    // Owner, 2026-11-30: "I dont see any in the approval flow" while drafted
    // LinkedIn connects sat in the CRM. Drafted outward touches are waiting
    /// AF-1672: TCH-952, a LinkedIn connect for the owner, showed another
    /// contact as its recipient (a loose LinkedIn match picked an e2e contact)
    /// and no later steps. A CRM row's person comes from its contact_id, and
    /// it carries the later steps its approval approves.
    #[test]
    fn a_crm_touch_names_its_own_contact_and_the_later_steps_its_approval_approves() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate::apply_all(&mut c).unwrap();
        c.execute_batch(
            "INSERT INTO crm_contacts (id, name, email, linkedin, created, updated) VALUES ('p-tpl', 'World', 'owner+templates@mixpeek.com', 'linkedin.com/in/owner', 1, 1);
             INSERT INTO crm_contacts (id, name, email, linkedin, created, updated) VALUES ('p-me', 'Owner', 'owner@mixpeek.com', 'linkedin.com/in/owner-Owner', 2, 2);
             INSERT INTO crm_enrollments (sequence_id, contact_id, enrolled_by, created, updated, copy) VALUES ('SEQ-32', 'p-me', 'owner', 3, 3, '{\"1\":\"Hi\",\"2\":\"Following up\",\"3\":\"Last one\"}');
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, created, updated)
               VALUES ('TCH-952', 'p-me', 'linkedin', 'connect', 'Hi', 'gtm-engine', 'drafted', 'SEQ-32', 1, 4, 4);",
        )
        .unwrap();
        let v = build(&c, tmp.path(), &FeedQuery::default());
        let it = v["items"].as_array().unwrap().iter().find(|i| i["id"] == "TCH-952").cloned().expect("the touch is listed");
        assert_eq!(it["crm"]["id"], "p-me", "its own contact, not a LinkedIn look-alike: {it}");
        assert_eq!(it["later_copy"].as_array().map(|a| a.len()), Some(2), "steps 2 and 3 go with it: {it}");
    }

    // items here; an auto action (like) is not outward; a blocked one says why.
    #[test]
    fn drafted_crm_touches_wait_here_and_a_blocked_one_says_why() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        c.execute_batch(
            "INSERT INTO crm_contacts (id, name, email, linkedin, created, updated) VALUES ('p1', 'Abbey Thomas', 'abbey@acme.io', 'linkedin.com/in/abbey', 1, 1);
             INSERT INTO crm_contacts (id, name, created, updated, unsubscribed_at) VALUES ('p2', 'Opted Out', 1, 1, 5);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, created, updated)
               VALUES ('TCH-110', 'p1', 'linkedin', 'connect', 'Hi Abbey, saw you on our site.', 'gtm-engine', 'drafted', 'SEQ-9', 1, 100, 100);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, created, updated)
               VALUES ('TCH-111', 'p1', 'linkedin', 'like', '', 'gtm-engine', 'drafted', 100, 100);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, created, updated)
               VALUES ('TCH-112', 'p2', 'linkedin', 'dm', 'Hello', 'gtm-engine', 'drafted', 101, 101);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, created, updated, approved_at, done_at)
               VALUES ('TCH-90', 'p1', 'email', 'email', 'Subject: hi Abbey\nHello there', 'crm-sender', 'done', 50, 60, 55, 60);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, created, updated)
               VALUES ('TCH-113', 'p1', 'linkedin', 'dm', '', 'gtm-engine', 'planned', 102, 102);",
        )
        .unwrap();
        let v = build(&c, tmp.path(), &FeedQuery::default());
        let items = v["items"].as_array().unwrap();
        let by = |id: &str| items.iter().find(|i| i["kind"] == "crm" && i["id"] == id).cloned();
        let connect = by("TCH-110").expect("a drafted connect waits for the owner");
        assert_eq!((connect["state"].as_str(), connect["decidable"].as_bool(), connect["to"].as_str(), connect["ref"].as_str()),
            (Some("needs"), Some(true), Some("Abbey Thomas"), Some("crm:TCH-110")));
        assert_eq!(connect["target"], "linkedin.com/in/abbey", "the profile it goes to");
        assert_eq!(connect["reason"], "step 1 of sequence SEQ-9");
        assert_eq!(connect["editable"], true, "the owner can change a drafted touch's words (AF-1661)");
        assert_eq!((connect["contact_id"].as_str(), connect["sequence"].as_str(), connect["step"].as_i64()), (Some("p1"), Some("SEQ-9"), Some(1)),
            "the person and the step, so Outbound can open the person");
        assert!(by("TCH-111").is_none(), "a like is not outward");
        assert!(by("TCH-113").is_none(), "a planned touch has no text to approve");
        let blocked = by("TCH-112").unwrap();
        assert_eq!(blocked["decidable"], false);
        let why = blocked["decision_reason"].as_str().unwrap();
        assert!(why.contains("unsubscribed") && why.contains("redraft") && !why.contains("CRM tab"), "says what moves it: {blocked}");
        assert_eq!(blocked["blocked"], "they unsubscribed");
        let sent = by("TCH-90").unwrap();
        assert_eq!(sent["editable"], false, "a sent touch is not edited");
        assert_eq!((sent["state"].as_str(), sent["subject"].as_str(), sent["text"].as_str(), sent["to"].as_str()),
            (Some("sent"), Some("hi Abbey"), Some("Hello there"), Some("abbey@acme.io")));
        assert_eq!(v["counts"]["needs"], 2, "the connect and the blocked dm: {}", v["counts"]);
        assert_eq!(v["channels"]["linkedin"]["needs"], 2);
        // The CRM kind's own counts: what the CRM tab's Outbound entry shows.
        assert_eq!((v["kinds"]["crm"]["counts"]["needs"].as_u64(), v["kinds"]["crm"]["counts"]["sent"].as_u64(), v["kinds"]["crm"]["n_considered"].as_u64()),
            (Some(2), Some(1), Some(3)), "{}", v["kinds"]);
    }

    // The owner, 2026-12-08, on the approval list: "these need to say the email
    // that is sending it". A pooled email's inbox is on the touch; one not
    // assigned yet names the pool it is picked from; a LinkedIn step has none.
    #[test]
    fn a_waiting_crm_email_names_the_inbox_it_goes_from() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        // Held by the owner (seq_hold), so each touch is asked on its own
        // rather than as its sequence's one approval (crm_seq_approval.rs).
        c.execute_batch(
            "INSERT INTO crm_contacts (id, name, email, linkedin, created, updated) VALUES ('p1', 'Tiffani I', 'ti@elf.com', 'linkedin.com/in/ti', 1, 1);
             INSERT INTO crm_sequences (id, name, created, updated, mailboxes) VALUES ('SEQ-50', 'brand', 1, 1, '[\"a@mxp.co\",\"b@mxp.co\"]');
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, created, updated)
               VALUES ('TCH-123', 'p1', 'email', 'email', 'Subject: a note\nHi', 'brand', 'drafted', 103, 103);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, mailbox, created, updated, seq_hold)
               VALUES ('TCH-120', 'p1', 'email', 'email', 'Subject: 27 videos\nHi', 'brand', 'drafted', 'SEQ-50', 1, 'owner@usemixpeek.com', 100, 100, 1);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, created, updated, seq_hold)
               VALUES ('TCH-121', 'p1', 'email', 'email', 'Subject: 27 videos\nHi', 'brand', 'drafted', 'SEQ-50', 1, 101, 101, 1);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, created, updated, seq_hold)
               VALUES ('TCH-122', 'p1', 'linkedin', 'connect', 'Hi', 'brand', 'drafted', 'SEQ-50', 2, 102, 102, 1);",
        )
        .unwrap();
        std::fs::create_dir_all(tmp.path().join("gmail-tokens")).unwrap();
        for a in ["info@mxp.com", "me@mxp.com"] {
            std::fs::write(tmp.path().join("gmail-tokens").join(format!("{a}.json")), "{}").unwrap();
        }
        let v = build(&c, tmp.path(), &FeedQuery::default());
        let items = v["items"].as_array().unwrap();
        let by = |id: &str| items.iter().find(|i| i["kind"] == "crm" && i["id"] == id).cloned().unwrap();
        // One-off: the owner picks from the connected accounts; nothing is assumed.
        assert_eq!((by("TCH-123")["from_options"].clone(), by("TCH-123")["account"].clone()), (json!(["info@mxp.com", "me@mxp.com"]), json!("")));
        assert!(by("TCH-121")["from_options"].is_null(), "a sequence sends from its own inboxes");
        let assigned = by("TCH-120");
        assert_eq!(assigned["account"], "owner@usemixpeek.com", "{assigned}");
        assert_eq!(assigned["connector_label"], "Gmail, from owner@usemixpeek.com");
        assert_eq!(by("TCH-121")["account"], "one of a@mxp.co, b@mxp.co (picked when it sends)");
        assert_eq!(by("TCH-122")["account"], "", "a LinkedIn step sends from no inbox");
        assert_eq!(by("TCH-121")["decidable"], true, "an email with a Subject is approvable");
    }

    // The owner, 12-09 (TCH-1066): an email the approve path refuses for having no
    // Subject line showed an Approve button and said why only after the click.
    #[test]
    fn an_email_with_no_subject_and_no_thread_says_so_before_approval() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        c.execute_batch(
            "INSERT INTO crm_contacts (id, name, email, created, updated) VALUES ('p1', 'Ada', 'ada@acme.io', 1, 1);
             INSERT INTO crm_sequences (id, name, created, updated, mailboxes) VALUES ('SEQ-60', 'auctions', 1, 1, '[\"a@mxp.co\"]');
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, created, updated, seq_hold)
               VALUES ('TCH-130', 'p1', 'email', 'email', 'Hi Ada,\n\nthe matches are on one page', 'amux', 'drafted', 'SEQ-60', 3, 100, 100, 1);",
        )
        .unwrap();
        let v = build(&c, tmp.path(), &FeedQuery::default());
        let t = v["items"].as_array().unwrap().iter().find(|i| i["id"] == "TCH-130").cloned().unwrap();
        assert_eq!(t["decidable"], false, "{t}");
        assert!(t["blocked"].as_str().unwrap().starts_with("no Subject line"), "{t}");
        assert!(t["decision_reason"].as_str().unwrap().contains("Subject"), "{t}");
    }

    // Owner, 2026-12-09: the queue lists a sequence awaiting approval as one
    // item with its summary, not its touches.
    #[test]
    fn a_sequences_drafts_wait_as_one_item() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        c.execute_batch(
            "INSERT INTO crm_contacts (id, name, linkedin, created, updated) VALUES ('p1', 'Ada', 'linkedin.com/in/ada', 1, 1), ('p2', 'Bo', 'linkedin.com/in/bo', 1, 1);
             INSERT INTO crm_sequences (id, name, steps, assignee, created, updated) VALUES ('SEQ-70', 'connects', '[{\"day\":0,\"channel\":\"linkedin\",\"action\":\"connect\"}]', 'gtm', 1, 1);
             INSERT INTO crm_enrollments (sequence_id, contact_id, step, created, updated) VALUES ('SEQ-70', 'p1', 1, 1, 1), ('SEQ-70', 'p2', 1, 1, 1);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, created, updated)
               VALUES ('TCH-140', 'p1', 'linkedin', 'connect', 'Hi Ada', 'gtm', 'drafted', 'SEQ-70', 1, 100, 100),
                      ('TCH-141', 'p2', 'linkedin', 'connect', 'Hi Bo', 'gtm', 'drafted', 'SEQ-70', 1, 101, 101);",
        )
        .unwrap();
        let v = build(&c, tmp.path(), &FeedQuery::default());
        let items = v["items"].as_array().unwrap();
        assert!(items.iter().all(|i| i["id"] != "TCH-140" && i["id"] != "TCH-141"), "{items:?}");
        let s = items.iter().find(|i| i["ref"] == "crm:SEQ-70").expect("the sequence is one item");
        assert_eq!((s["state"].as_str(), s["is_sequence"].as_bool()), (Some("needs"), Some(true)));
        assert_eq!(s["sequence_approval"]["by_channel"]["linkedin"], 2, "{s}");
        assert_eq!(v["counts"]["needs"], 1);
        assert_eq!(v["kinds"]["crm"]["counts"]["needs"], 1);
    }

    // AF-1781 (owner, MSG-138591): gtm-campaigns' Outbound tab listed every
    // waiting sequence in the fleet, labelled amux, amux-gtm and gtm-engine.
    // A worker's view lists what it made or drafted for, each row labelled by
    // the rule that admitted it; the fleet view still lists everything.
    #[test]
    fn a_workers_feed_lists_only_its_own_items_and_the_sequences_it_owns_or_drafted_for() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        c.execute_batch(
            "INSERT INTO outbound_requests (worker, channel, action, recipient, host, body, state, created_at)
               VALUES ('alpha', 'x', 'dm', '@rio', 'x.com', 'alpha dm', 'held', 100), ('beta', 'x', 'dm', '@fei', 'x.com', 'beta dm', 'held', 101);
             INSERT INTO crm_contacts (id, name, linkedin, created, updated) VALUES
               ('p1', 'Ada', 'linkedin.com/in/ada', 1, 1), ('p2', 'Bo', 'linkedin.com/in/bo', 1, 1), ('p3', 'Cy', 'linkedin.com/in/cy', 1, 1), ('p4', 'Di', 'linkedin.com/in/di', 1, 1);
             INSERT INTO crm_sequences (id, name, steps, assignee, created, updated) VALUES
               ('SEQ-80', 'beta own', '[{\"day\":0,\"channel\":\"linkedin\",\"action\":\"connect\"}]', 'beta', 1, 1),
               ('SEQ-81', 'beta built, alpha drafts', '[{\"day\":0,\"channel\":\"linkedin\",\"action\":\"connect\"}]', 'beta', 1, 1),
               ('SEQ-82', 'gamma own', '[{\"day\":0,\"channel\":\"linkedin\",\"action\":\"connect\"}]', 'gamma', 1, 1);
             INSERT INTO crm_enrollments (sequence_id, contact_id, step, created, updated) VALUES
               ('SEQ-80', 'p1', 1, 1, 1), ('SEQ-81', 'p2', 1, 1, 1), ('SEQ-82', 'p3', 1, 1, 1);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, created, updated) VALUES
               ('TCH-180', 'p1', 'linkedin', 'connect', 'Hi Ada', 'beta', 'drafted', 'SEQ-80', 1, 100, 100),
               ('TCH-181', 'p2', 'linkedin', 'connect', 'Hi Bo', 'alpha', 'drafted', 'SEQ-81', 1, 101, 101),
               ('TCH-182', 'p3', 'linkedin', 'connect', 'Hi Cy', 'gamma', 'drafted', 'SEQ-82', 1, 102, 102);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, created, updated) VALUES
               ('TCH-183', 'p4', 'linkedin', 'dm', 'Hi Di', 'alpha', 'drafted', 103, 103);",
        )
        .unwrap();
        let view = |w: &str| build(&c, tmp.path(), &FeedQuery { worker: Some(w.into()), ..Default::default() });
        let refs = |v: &Value| -> Vec<String> {
            let mut r: Vec<String> = v["items"].as_array().unwrap().iter().filter(|i| i["kind"] == "crm").map(|i| i["ref"].as_str().unwrap().to_string()).collect();
            r.sort();
            r
        };

        let a = view("alpha");
        assert_eq!(refs(&a), ["crm:SEQ-81", "crm:TCH-183"], "alpha: its own touch and the sequence it drafted for, nothing of gamma's or beta's own: {a}");
        let items = a["items"].as_array().unwrap();
        assert!(items.iter().filter(|i| i["kind"] == "outbound").all(|i| i["worker"] == "alpha"), "{a}");
        let shared = items.iter().find(|i| i["ref"] == "crm:SEQ-81").unwrap();
        assert_eq!((shared["worker"].as_str(), shared["worker_label"].as_str(), shared["matched_by"].as_str()),
            (Some("beta"), Some("beta, touches by alpha"), Some("sequence_touches")), "{shared}");
        assert_eq!(a["matched_by"], json!({"worker": 2, "sequence_owner": 0, "sequence_touches": 1}));
        assert_eq!(a["label_mismatch"], 0);
        assert_eq!(a["counts"]["needs"], 3, "alpha's dm, its ad-hoc touch, one sequence");
        assert_eq!(a["kinds"]["crm"]["counts"]["needs"], 2);

        let b = view("beta");
        assert_eq!(refs(&b), ["crm:SEQ-80", "crm:SEQ-81"], "beta owns both, gamma's stays off: {b}");
        assert!(b["items"].as_array().unwrap().iter().all(|i| i["worker"] == "beta"), "every row reads beta: {b}");
        assert_eq!(b["matched_by"], json!({"worker": 1, "sequence_owner": 2, "sequence_touches": 0}));
        assert_eq!(b["label_mismatch"], 0);

        let g = view("gamma");
        assert_eq!(refs(&g), ["crm:SEQ-82"]);
        assert_eq!(g["items"][0]["worker"], "gamma");
        assert!(g["items"][0].get("worker_label").is_none(), "one worker's own sequence needs no second name");

        // The fleet view is as it was: every sequence, no per-rule fields.
        let all = build(&c, tmp.path(), &FeedQuery::default());
        assert_eq!(refs(&all), ["crm:SEQ-80", "crm:SEQ-81", "crm:SEQ-82", "crm:TCH-183"]);
        assert!(all["items"].as_array().unwrap().iter().all(|i| i.get("matched_by").is_none() && i.get("worker_label").is_none()));
        assert_eq!((all["matched_by"].clone(), all["label_mismatch"].clone()), (Value::Null, Value::Null));
    }

    // The log signal: a row whose label its rule does not explain is counted.
    #[test]
    fn a_row_its_rule_does_not_explain_is_counted_as_a_label_mismatch() {
        let items = vec![
            json!({"ref": "outbound:1", "kind": "outbound", "worker": "alpha"}),
            json!({"ref": "outbound:2", "kind": "outbound", "worker": "beta"}),
            json!({"ref": "crm:SEQ-1", "kind": "crm", "is_sequence": true, "worker": "beta"}),
            json!({"ref": "crm:SEQ-2", "kind": "crm", "is_sequence": true, "worker": "beta", "matched_by": "sequence_touches", "touches_by": ["alpha"]}),
        ];
        let (by, bad) = matched_by("alpha", &items);
        assert_eq!(by, json!({"worker": 2, "sequence_owner": 0, "sequence_touches": 1, "none": 1}));
        assert_eq!(bad, 2, "beta's dm and the sequence admitted with no rule");
        assert_eq!(matched_by("", &items), (Value::Null, Value::Null));
    }

    #[test]
    fn every_source_lands_in_one_list_with_its_state_and_context() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        // Browser-typed: one held, one sent.
        c.execute_batch(
            "INSERT INTO outbound_requests (worker, channel, action, recipient, host, body, state, created_at)
               VALUES ('bizdev', 'x', 'dm', '@rio', 'x.com', 'Following up on MVS', 'held', 100);
             INSERT INTO outbound_requests (worker, channel, action, recipient, host, body, state, created_at, done_at, result_url)
               VALUES ('bizdev', 'linkedin', 'comment', 'Fei', 'linkedin.com', 'Congrats', 'sent', 50, 60, 'https://linkedin.com/p/1');
             INSERT INTO social_queue (group_id, platform, account, draft, scheduled_at, next_attempt_at, status, session, created_at, updated_at)
               VALUES ('g', 'devto', 'mixpeek', '{\"caption\":\"New on MVS\"}', 9999999999, 9999999999, 'queued', 'marketing', 10, 10);
             INSERT INTO crm_contacts (id, name, company, twitter, created, updated) VALUES ('c1', 'Rio Longacre', 'Signal', 'rio', 1, 1);",
        ).unwrap();
        c.execute(
            "INSERT INTO _amux_approval_cards (approval_ref, kind, item_id, card_id, requester, meta, filed_at)
             VALUES ('outbound:OUT-1', 'outbound', 'OUT-1', 'AMUX-9', 'bizdev', ?1, 100)",
            [json!({"outbound": {"reason": "they asked for the release date", "parent": {"author": "@rio", "text": "when?"}}}).to_string()],
        ).unwrap();
        let v = build(&c, tmp.path(), &FeedQuery::default());
        assert_eq!(v["measured"], true);
        assert_eq!(v["counts"]["needs"], 1);
        assert_eq!(v["counts"]["sent"], 1);
        assert_eq!(v["counts"]["scheduled"], 1);
        let first = &v["items"][0];
        assert_eq!(first["ref"], "outbound:OUT-1", "the waiting item leads");
        assert_eq!(first["reason"], "they asked for the release date");
        assert_eq!(first["parent"]["text"], "when?");
        assert_eq!(first["decidable"], true);
        assert_eq!(first["card"], "AMUX-9");
        assert_eq!(first["via"], "browser");
        assert_eq!((first["editable"].as_bool(), first["schedulable"].as_bool()), (Some(true), Some(false)),
            "a browser-typed message takes the owner's words but not a time (AF-1661)");
        assert_eq!(first["crm"]["name"], "Rio Longacre", "an X handle matches the CRM contact");
        let only = build(&c, tmp.path(), &FeedQuery { state: Some("sent".into()), ..Default::default() });
        assert_eq!(only["items"].as_array().unwrap().len(), 1);
        assert_eq!(only["items"][0]["result_url"], "https://linkedin.com/p/1");
        assert_eq!(only["counts"]["needs"], 1, "counts cover every state whatever the filter");
    }

    #[test]
    fn counts_cover_the_whole_record_while_the_list_is_capped() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..(HISTORY + 250) {
            c.execute(
                "INSERT INTO outbound_requests (worker, channel, action, recipient, host, body, state, created_at) VALUES ('w', 'x', 'dm', '@a', 'x.com', ?1, 'sent', ?2)",
                rusqlite::params![format!("m{i}"), i as i64],
            ).unwrap();
        }
        let v = build(&c, tmp.path(), &FeedQuery { state: Some("sent".into()), ..Default::default() });
        assert_eq!(v["counts"]["sent"], (HISTORY + 250) as u64, "the count is every sent message");
        assert!(v["items"].as_array().unwrap().len() < HISTORY + 250, "the list is capped");
        assert_eq!(v["n_considered"], (HISTORY + 250) as u64);
    }

    /// A held email its lane withdrew shows as withdrawn (in the declined
    /// bucket, since nothing went out), naming the lane.
    #[test]
    fn a_withdrawn_email_shows_as_withdrawn() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        let id = crate::api::email_approval::create_approval(tmp.path(), "gtm-campaigns", "send",
            json!({"to": "a@ext.com", "body": "b"}), json!({"to": "a@ext.com", "subject": "s"})).unwrap();
        assert!(matches!(crate::api::email_approval::withdraw(tmp.path(), &id, "gtm-campaigns"),
            crate::api::email_approval::Withdraw::Done(_)));
        let v = build(&c, tmp.path(), &FeedQuery::default());
        let it = v["items"].as_array().unwrap().iter().find(|i| i["id"] == json!(id)).cloned().unwrap();
        assert_eq!((it["state"].as_str(), it["withdrawn"].as_bool(), it["withdrawn_by"].as_str(), it["outcome"].as_str()),
            (Some("declined"), Some(true), Some("gtm-campaigns"), Some("withdrawn")), "{it}");
    }

    #[test]
    fn an_email_that_carried_out_a_touch_is_one_row_on_the_touch() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        c.execute_batch(
            "INSERT INTO crm_contacts (id, name, email, created, updated) VALUES ('c1', 'James', 'james@example.com', 1, 1);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, created, updated, approved_at, done_at)
               VALUES ('TCH-1', 'c1', 'email', 'email', 'hi', 'gtm', 'done', 'SEQ-1', 1, 10, 20, 15, 20);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, sequence, step, created, updated)
               VALUES ('TCH-2', 'c1', 'email', 'email', 'Subject: next\nhi again', 'gtm', 'drafted', 'SEQ-1', 2, 30, 30);",
        ).unwrap();
        let dir = crate::api::email_approval::approvals_dir(tmp.path());
        let doc = |id: &str, touch: &str| json!({"id": id, "session": "gtm", "endpoint": "send", "created": 12.0,
            "preview": {"to": "james@example.com", "from": "owner@mixpeek.com", "subject": "the piece"},
            "payload": {"body": "hi", "from": "owner@mixpeek.com", "crm_touch_id": touch}});
        std::fs::write(dir.join("apr_00000000000000a1.approved.json"), doc("apr_00000000000000a1", "TCH-1").to_string()).unwrap();
        // A held email for the next step is its own decision and stays a row.
        std::fs::write(dir.join("apr_00000000000000a2.json"), doc("apr_00000000000000a2", "TCH-2").to_string()).unwrap();
        let v = build(&c, tmp.path(), &FeedQuery::default());
        let items = v["items"].as_array().unwrap();
        assert!(items.iter().all(|i| i["id"] != "apr_00000000000000a1"), "the sent approval is not a second row: {items:?}");
        let t = items.iter().find(|i| i["id"] == "TCH-1").unwrap();
        assert_eq!((t["state"].as_str(), t["email_approval"].as_str(), t["account"].as_str()),
            (Some("sent"), Some("apr_00000000000000a1"), Some("owner@mixpeek.com")), "{t}");
        assert_eq!(v["counts"]["sent"], 1, "one send counts once");
        assert_eq!(v["folded"], 1);
        assert!(items.iter().any(|i| i["id"] == "apr_00000000000000a2" && i["state"] == "needs"), "the held one stays its own decision");
    }

    // Owner, 2026-12-09: "in the worker page, include a tab for outbound where
    // it only shows the outbound stuff relevant to that particular worker".
    // Every source is narrowed to the worker, and every count is over what is
    // left, so the worker tab's chips match its list.
    #[test]
    fn a_worker_view_lists_and_counts_only_that_workers_items() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        c.execute_batch(
            "INSERT INTO crm_contacts (id, name, email, created, updated) VALUES ('p1', 'Ada', 'ada@acme.io', 1, 1);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, created, updated)
               VALUES ('TCH-1', 'p1', 'linkedin', 'dm', 'Hi Ada', 'alpha', 'drafted', 10, 10);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, created, updated)
               VALUES ('TCH-2', 'p1', 'linkedin', 'dm', 'Hello', 'beta', 'drafted', 11, 11);
             INSERT INTO crm_touches (id, contact_id, channel, action, body, assignee, status, created, updated, approved_at, done_at)
               VALUES ('TCH-3', 'p1', 'email', 'email', 'Subject: s\nbody', 'beta', 'done', 5, 6, 5, 6);
             INSERT INTO outbound_requests (worker, channel, action, recipient, host, body, state, created_at)
               VALUES ('alpha', 'x', 'dm', '@rio', 'x.com', 'from alpha', 'held', 100);
             INSERT INTO outbound_requests (worker, channel, action, recipient, host, body, state, created_at)
               VALUES ('beta', 'x', 'dm', '@rio', 'x.com', 'from beta', 'sent', 90);
             INSERT INTO social_queue (group_id, platform, account, draft, scheduled_at, next_attempt_at, status, session, created_at, updated_at)
               VALUES ('g', 'devto', 'mixpeek', '{\"caption\":\"post\"}', 9999999999, 9999999999, 'queued', 'beta', 10, 10);",
        )
        .unwrap();
        let dir = crate::api::email_approval::approvals_dir(tmp.path());
        let doc = |id: &str, who: &str| json!({"id": id, "session": who, "endpoint": "send", "created": now(),
            "preview": {"to": "a@b.co", "from": "owner@mixpeek.com", "subject": "s"}, "payload": {"body": "hi"}});
        std::fs::write(dir.join("apr_00000000000000c1.json"), doc("apr_00000000000000c1", "alpha").to_string()).unwrap();
        std::fs::write(dir.join("apr_00000000000000c2.json"), doc("apr_00000000000000c2", "beta").to_string()).unwrap();
        std::fs::write(dir.join("apr_00000000000000c3.rejected.json"), doc("apr_00000000000000c3", "alpha").to_string()).unwrap();

        let everyone = build(&c, tmp.path(), &FeedQuery::default());
        assert_eq!(everyone["counts"]["needs"], 5, "{}", everyone["counts"]);
        assert_eq!(everyone["worker"], Value::Null);

        let a = build(&c, tmp.path(), &FeedQuery { worker: Some("alpha".into()), ..Default::default() });
        let items = a["items"].as_array().unwrap();
        assert!(!items.is_empty() && items.iter().all(|i| i["worker"] == "alpha"), "only alpha's: {items:?}");
        let refs: Vec<&str> = items.iter().filter_map(|i| i["ref"].as_str()).collect();
        for want in ["crm:TCH-1", "email:apr_00000000000000c1", "email:apr_00000000000000c3"] {
            assert!(refs.contains(&want), "{want} is alpha's: {refs:?}");
        }
        assert!(refs.iter().any(|r| r.starts_with("outbound:")), "alpha's browser dm: {refs:?}");
        // Counts per state, per channel and per kind are over alpha's items.
        assert_eq!((a["counts"]["needs"].as_u64(), a["counts"]["declined"].as_u64(), a["counts"]["sent"].as_u64(), a["counts"]["scheduled"].as_u64()),
            (Some(3), Some(1), Some(0), Some(0)), "{}", a["counts"]);
        assert_eq!(a["n_considered"], 4);
        assert_eq!(a["kinds"]["crm"]["counts"]["needs"], 1);
        assert_eq!(a["channels"]["linkedin"]["needs"], 1);
        assert!(a["channels"].get("devto").is_none(), "beta's channel is not on alpha's chips: {}", a["channels"]);
        assert_eq!(a["worker"], "alpha");

        let b = build(&c, tmp.path(), &FeedQuery { worker: Some("beta".into()), ..Default::default() });
        assert!(b["items"].as_array().unwrap().iter().all(|i| i["worker"] == "beta"));
        assert_eq!((b["counts"]["needs"].as_u64(), b["counts"]["sent"].as_u64(), b["counts"]["scheduled"].as_u64()),
            (Some(2), Some(2), Some(1)), "{}", b["counts"]);

        let nobody = build(&c, tmp.path(), &FeedQuery { worker: Some("gamma".into()), ..Default::default() });
        assert_eq!((nobody["items"].as_array().map(Vec::len), nobody["n_considered"].as_u64(), nobody["measured"].as_bool()),
            (Some(0), Some(0), Some(true)), "an empty worker view is still a measured one");
    }

    #[test]
    fn a_held_email_is_read_from_its_draft_with_the_full_body() {
        let c = conn();
        let tmp = tempfile::tempdir().unwrap();
        let dir = crate::api::email_approval::approvals_dir(tmp.path());
        let doc = json!({"id": "apr_00000000000000aa", "session": "gtm-engine", "endpoint": "reply", "created": now(),
            "preview": {"to": "max@example.com", "from": "owner@mixpeek.com", "subject": "Re: call", "body": "short", "reply_all": true,
                "outbound": {"reason": "answering his question", "parent": {"author": "Max", "text": "where is it live?"}}},
            "payload": {"body": "the whole body", "reply_all": true}});
        std::fs::write(dir.join("apr_00000000000000aa.json"), doc.to_string()).unwrap();
        let mut sent = doc.clone();
        sent["id"] = json!("apr_00000000000000bb");
        std::fs::write(dir.join("apr_00000000000000bb.approved.json"), sent.to_string()).unwrap();
        let v = build(&c, tmp.path(), &FeedQuery::default());
        assert_eq!(v["counts"]["needs"], 1);
        assert_eq!(v["counts"]["sent"], 1);
        let held = v["items"].as_array().unwrap().iter().find(|i| i["state"] == "needs").unwrap();
        assert_eq!(held["text"], "the whole body", "the frozen payload, not the clipped preview");
        assert_eq!(held["action"], "reply all");
        assert_eq!(held["reason"], "answering his question");
        assert_eq!(held["decidable"], true);
        assert_eq!(held["editable"], true);
    }
}
