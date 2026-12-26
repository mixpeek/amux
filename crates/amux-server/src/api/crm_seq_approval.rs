//! One approval per sequence (owner, 2026-12-09 22:19: "I want to be able to
//! click approve for the sequence and all go out without me approving
//! individual emails/LinkedIn stuff etc. if it's tied to a sequence").
//!
//! THE STATE. A sequence records who approved it, when, the VERSION they saw
//! (a hash of its steps with channel, action, day, template and step assignee,
//! its sending mailboxes, its assignee, its campaign and stop rule) and the
//! AUDIENCE it covers (each active person with a hash of their own copy).
//! Every approve, pause and resume is a row in `crm_sequence_approvals` with
//! the summary the owner saw. `state` is one of:
//!   unapproved              never approved
//!   approved                current version, every active person covered
//!   changed_since_approval  a material change since: nothing more goes out
//!                           until the owner approves the new version
//!   new_enrollees_pending   people enrolled (or whose copy changed) after the
//!                           approval; the covered people keep going, the new
//!                           ones wait for an approval of them alone
//! An unchanged approved sequence never asks again.
//!
//! AUTOMATIC APPROVAL. On the CRM's tick (and right after an approve), every
//! drafted touch of an approved, unpaused sequence whose person is covered and
//! whose day has come is approved through the same function the owner's
//! approve uses (crm_agent::approve_in_as: campaign hold, mailbox pick and
//! caps, the Subject guard, opt-out, bounce and do-not-contact), recorded as
//! `approved_by = sequence:<SEQ-id>@<version prefix>`, and crm.touch.approved
//! goes to its worker. A touch a rail refuses stays drafted with the reason in
//! `seq_held_reason` (verdict sequence_touch_held) and is tried again next
//! tick. The voice check is a rail too: a text that breaks the voice with no
//! override is held. The send window, campaign schedule and daily limit, the
//! mailbox caps, warm-up and rotation, and reply detection stay where they
//! were (runtime_jobs/crm_sender.rs, crm_outbound::on_reply).
//!
//! WHAT STILL ASKS PER ITEM. A touch with no sequence (ad hoc), and a touch the
//! owner opened and held (`POST /touches/{id}/hold`). An owner's edit of a
//! touch's words does not hold it: the owner wrote them, and the sequence's
//! approval covers the rest. A worker's redraft of a waiting touch is approved
//! again by the sequence, through the same rails.
//!
//! THE BROWSER WINDOW. A LinkedIn or X touch is typed by its worker inside the
//! window api/outbound.rs opens for an approved touch. The window runs from
//! the approval or from `window_opened_at`, which the assignee sets with
//! `POST /touches/{id}/window` when it starts the send, for a touch its
//! approved sequence covers (per-item approved ones included), so an approval
//! from yesterday is never stale.
//!
//! Routes (under /api/crm):
//!   GET  /sequences/{id}/approval   the summary and the recorded approval
//!   POST /sequences/{id}/approve    {version, audience?}  owner only; 409 with the new summary when it changed
//!   POST /sequences/{id}/pause      owner only: nothing is approved, sent or typed
//!   POST /sequences/{id}/resume     owner only
//!   POST /touches/{id}/window       its assignee (or the owner): open the browser window now
//!   POST /touches/{id}/hold         {hold: bool}  owner only: hold one touch for a per-item decision
//!
//! Verdicts: sequence_approved, sequence_approve_refused, sequence_touch_auto_approved,
//! sequence_touch_held, sequence_changed_needs_reapproval, sequence_paused,
//! sequence_resumed, crm_touch_window_opened, crm_touch_window_refused,
//! crm_touch_held_by_owner.

use super::crm_accounts::{ev, now_secs};
use super::{internal, AppState};
use crate::db::WriteOutcome;
use amux_core::revision::MutationKind;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/sequences/{id}/approval", get(approval_route))
        .route("/sequences/{id}/approve", post(approve_route))
        .route("/sequences/{id}/pause", post(pause_route))
        .route("/sequences/{id}/resume", post(resume_route))
        .route("/touches/{id}/window", post(window_route))
        .route("/touches/{id}/hold", post(hold_route))
}

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn slot<T>(s: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---- version and audience --------------------------------------------------------

/// JSON with object keys sorted at every level, so a hash does not depend on
/// how serde_json orders a map in this build.
fn canonical(v: &Value) -> String {
    match v {
        Value::Object(o) => {
            let m: BTreeMap<&String, String> = o.iter().map(|(k, x)| (k, canonical(x))).collect();
            format!("{{{}}}", m.iter().map(|(k, x)| format!("{}:{x}", Value::String((*k).clone()))).collect::<Vec<_>>().join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canonical).collect::<Vec<_>>().join(",")),
        x => x.to_string(),
    }
}

fn hash(s: &str, n: usize) -> String {
    let d = Sha256::digest(s.as_bytes());
    hex::encode(d).chars().take(n).collect()
}

/// The version of what a sequence sends: its steps (channel, action, day,
/// template, step assignee, after), the From pool its email rotates across,
/// its assignee, campaign and stop rule. None for no such sequence.
pub(crate) fn version(conn: &rusqlite::Connection, seq: &str) -> Option<String> {
    let (steps, assignee, campaign, stop, rules): (String, String, String, i64, String) = conn
        .query_row("SELECT steps, assignee, campaign_id, stop_on_reply, rules FROM crm_sequences WHERE id=?1 AND deleted IS NULL", [seq],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .ok()?;
    let steps: Value = serde_json::from_str(&steps).unwrap_or(Value::Null);
    let mut pool = super::crm_mailboxes::sequence_pool(conn, seq);
    pool.sort();
    let mut v = json!({ "steps": steps, "pool": pool, "assignee": assignee, "campaign": campaign, "stop_on_reply": stop });
    // Only when there are some, so every approval given before rules existed stands.
    if !rules.is_empty() {
        v["rules"] = serde_json::from_str(&rules).unwrap_or(Value::Null);
    }
    Some(hash(&canonical(&v), 16))
}

/// A hash of a person's own copy, '' when they have none.
fn copy_hash(copy: &str) -> String {
    if copy.trim().is_empty() { String::new() } else { hash(copy, 12) }
}

/// The active people of a sequence, each with the hash of their copy.
fn audience(conn: &rusqlite::Connection, seq: &str) -> Vec<(String, String)> {
    conn.prepare("SELECT contact_id, copy FROM crm_enrollments WHERE sequence_id=?1 AND status='active' ORDER BY created")
        .and_then(|mut st| st.query_map([seq], |r| Ok((r.get::<_, String>(0)?, copy_hash(&r.get::<_, String>(1)?))))?.collect())
        .unwrap_or_default()
}

/// What is recorded for a sequence.
#[derive(Debug, Clone, Default)]
pub(crate) struct Recorded {
    pub version: String,
    pub by: String,
    pub at: Option<i64>,
    pub contacts: HashMap<String, String>,
}

pub(crate) fn recorded(conn: &rusqlite::Connection, seq: &str) -> Option<Recorded> {
    conn.query_row(
        "SELECT approved_version, approved_by, approved_at, approved_contacts FROM crm_sequences WHERE id=?1 AND deleted IS NULL",
        [seq],
        |r| {
            Ok(Recorded {
                version: r.get(0)?,
                by: r.get(1)?,
                at: r.get(2)?,
                contacts: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
            })
        },
    )
    .ok()
}

/// Where a sequence stands, and the active people its approval does not cover.
pub(crate) fn state_of(conn: &rusqlite::Connection, seq: &str) -> Option<(&'static str, Vec<String>)> {
    let rec = recorded(conn, seq)?;
    let current = version(conn, seq)?;
    let aud = audience(conn, seq);
    if rec.version.is_empty() {
        return Some(("unapproved", aud.into_iter().map(|a| a.0).collect()));
    }
    if rec.version != current {
        return Some(("changed_since_approval", aud.into_iter().map(|a| a.0).collect()));
    }
    let pending: Vec<String> = aud.into_iter().filter(|(c, h)| rec.contacts.get(c) != Some(h)).map(|a| a.0).collect();
    Some((if pending.is_empty() { "approved" } else { "new_enrollees_pending" }, pending))
}

/// Whether the owner's approval of `seq` covers this person now: the current
/// version is the approved one and the person (with their copy as it is) is
/// in the approved audience. A pause does not change cover; it stops sends.
pub(crate) fn covers(conn: &rusqlite::Connection, seq: &str, contact: &str) -> bool {
    let Some(rec) = recorded(conn, seq) else { return false };
    if rec.version.is_empty() || version(conn, seq).as_deref() != Some(rec.version.as_str()) {
        return false;
    }
    let copy: String = conn
        .query_row("SELECT copy FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [seq, contact], |r| r.get(0))
        .unwrap_or_default();
    rec.contacts.get(contact) == Some(&copy_hash(&copy))
}

/// Whether a waiting touch needs the owner (owner, 12-10 09:03: "Follow ups if
/// part of the sequence should not need approval"). A drafted or planned step
/// of an approved, unpaused sequence whose person is covered is approved by the
/// sequence on its due day (not before: approving picks the inbox and counts
/// against today's cap), so it reads as covered, never as waiting for the
/// owner: Ok({sequence, version, goes_on}). Otherwise Err(why it waits).
/// None for a touch with no sequence.
pub(crate) fn coverage(conn: &rusqlite::Connection, touch: &str, seq: &str, contact: &str, due: &str) -> Option<Result<Value, String>> {
    if seq.is_empty() {
        return None;
    }
    if let Some(why) = sequence_paused(conn, touch) {
        return Some(Err(why));
    }
    let held: i64 = conn.query_row("SELECT COALESCE(seq_hold,0) FROM crm_touches WHERE id=?1", [touch], |r| r.get(0)).unwrap_or(0);
    if held != 0 {
        return Some(Err("the owner held this touch: it waits for an approval of its own".into()));
    }
    if covers(conn, seq, contact) {
        let v = recorded(conn, seq).map(|r| r.version.chars().take(8).collect::<String>()).unwrap_or_default();
        // A person's own pause moves the day; it asks the owner nothing.
        let on = super::crm_seq_rules::touch_paused(conn, touch).map(|p| p.0).filter(|u| u.as_str() > due).unwrap_or_else(|| due.to_string());
        return Some(Ok(json!({ "sequence": seq, "version": v, "goes_on": on })));
    }
    Some(Err(match recorded(conn, seq) {
        Some(r) if !r.version.is_empty() && version(conn, seq).as_deref() != Some(r.version.as_str()) =>
            format!("{seq} changed since its approval: re-approve the sequence"),
        Some(r) if !r.version.is_empty() => format!("this person joined {seq} after its approval: approve the new enrollees"),
        _ => format!("{seq} is not approved yet"),
    }))
}

/// Why a touch may not go out now because its sequence, or this person in it,
/// is paused. Read by approve_in_as, the CRM sender and the browser window.
pub(crate) fn paused_hold(conn: &rusqlite::Connection, touch: &str) -> Option<String> {
    sequence_paused(conn, touch).or_else(|| super::crm_seq_rules::touch_paused(conn, touch).map(|p| p.1))
}

fn sequence_paused(conn: &rusqlite::Connection, touch: &str) -> Option<String> {
    let (seq, at, by): (String, Option<i64>, String) = conn
        .query_row("SELECT s.id, s.paused_at, s.paused_by FROM crm_touches t JOIN crm_sequences s ON s.id=t.sequence WHERE t.id=?1", [touch],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok()?;
    at.map(|_| format!("sequence {seq} is paused{}; resume it to send its touches", if by.is_empty() { String::new() } else { format!(" by {by}") }))
}

/// Whether a touch waits on its sequence's approval rather than on its own:
/// it is in a live sequence and the owner did not hold it.
pub(crate) fn sequence_level(conn: &rusqlite::Connection, touch: &str) -> Option<String> {
    conn.query_row(
        "SELECT t.sequence FROM crm_touches t JOIN crm_sequences s ON s.id=t.sequence AND s.deleted IS NULL WHERE t.id=?1 AND t.seq_hold=0",
        [touch],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// The voice check's refusal, when the text breaks the voice with no override.
fn voice_refusal(voice: &str) -> Option<String> {
    let v: Value = serde_json::from_str(voice).ok()?;
    if v["ok"] == false && v["override"].as_str().is_none_or(str::is_empty) {
        let p: Vec<&str> = v["problems"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        return Some(format!("the voice check: {}", if p.is_empty() { "does not fit".to_string() } else { p.join("; ") }));
    }
    None
}

// ---- the summary ------------------------------------------------------------------

const RAILS: &[&str] = &[
    "nobody who unsubscribed, bounced or is do-not-contact (checked at approval and again at send)",
    "a reply, a booked meeting or an unsubscribe stops the rest for that person",
    "each mailbox's daily cap, warm-up ramp, health and rotation",
    "the send window and the campaign's schedule and daily limit",
    "the voice check, and an email without a Subject line is held",
    "a touch a rail refuses is held with its reason, not sent",
];

/// What one Approve covers: per step and channel what would go out, the
/// audience, the send window, the mailboxes and accounts, and the recorded
/// approval. None for no such sequence.
pub(crate) fn summary(conn: &rusqlite::Connection, seq: &str) -> Option<Value> {
    let (name, steps, assignee, campaign, paused_at, paused_by): (String, String, String, String, Option<i64>, String) = conn
        .query_row("SELECT name, steps, assignee, campaign_id, paused_at, paused_by FROM crm_sequences WHERE id=?1 AND deleted IS NULL", [seq],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        .ok()?;
    let steps: Vec<Value> = serde_json::from_str(&steps).unwrap_or_default();
    let ver = version(conn, seq)?;
    let (state, pending) = state_of(conn, seq)?;
    let rec = recorded(conn, seq).unwrap_or_default();
    let active: Vec<(String, i64, String)> = conn
        .prepare("SELECT contact_id, step, copy FROM crm_enrollments WHERE sequence_id=?1 AND status='active'")
        .and_then(|mut st| st.query_map([seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
        .unwrap_or_default();
    let with_copy = |n: usize| active.iter().filter(|a| serde_json::from_str::<Value>(&a.2).ok().is_some_and(|v| v.get(n.to_string()).and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty()))).count();
    let count = |sql: &str, n: i64| -> i64 { conn.query_row(sql, rusqlite::params![seq, n], |r| r.get(0)).unwrap_or(0) };
    let mut by_channel: BTreeMap<String, i64> = BTreeMap::new();
    let mut per_step = Vec::new();
    let mut accounts: Vec<Value> = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        let n = i + 1;
        let g = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let (channel, action) = (g("channel"), g("action"));
        // Up to this many people get this step: the active ones not past it.
        let would = active.iter().filter(|a| a.1 <= n as i64).count() as i64;
        let outward = super::crm_outbound::outward(&action);
        if outward {
            *by_channel.entry(channel.clone()).or_insert(0) += would;
        }
        let copies = with_copy(n);
        let template = g("template");
        let source = if copies > 0 && copies == active.len() {
            "each person's own copy".to_string()
        } else if copies > 0 {
            format!("each person's own copy ({copies} people), else the template")
        } else if !template.trim().is_empty() {
            "the template, filled per person".to_string()
        } else {
            "written by the worker for each person (voice-checked)".to_string()
        };
        let who = [g("assignee"), assignee.clone()].into_iter().find(|a| !a.is_empty()).unwrap_or_default();
        if matches!(channel.as_str(), "linkedin" | "x" | "instagram") && !accounts.iter().any(|a| a["channel"] == channel.as_str() && a["worker"] == who.as_str()) {
            accounts.push(json!({ "channel": channel, "worker": who, "how": format!("typed by {} in its amux browser, signed in as the owner", if who.is_empty() { "the assignee" } else { &who }) }));
        }
        per_step.push(json!({
            "step": n, "channel": channel, "action": action, "day": s.get("day").and_then(Value::as_i64).unwrap_or(0),
            "after": s.get("after"), "outward": outward, "assignee": who, "text": source,
            "template": template.chars().take(600).collect::<String>(),
            // Every text one Approve sends, not only the first.
            "variants": super::crm_seq_rules::variants(s).iter().map(|(k, t)| json!({ "key": k, "template": t.chars().take(600).collect::<String>(),
                "on": !s.get("off").and_then(Value::as_array).is_some_and(|o| o.iter().any(|x| x == k.as_str())) })).collect::<Vec<_>>(),
            "would_go": would, "only_if_accepted": s.get("after").and_then(Value::as_str) == Some("accepted"),
            "drafted": count("SELECT COUNT(*) FROM crm_touches WHERE sequence=?1 AND step=?2 AND status='drafted' AND deleted IS NULL", n as i64),
            "planned": count("SELECT COUNT(*) FROM crm_touches WHERE sequence=?1 AND step=?2 AND status='planned' AND deleted IS NULL", n as i64),
            "approved": count("SELECT COUNT(*) FROM crm_touches WHERE sequence=?1 AND step=?2 AND status='approved' AND deleted IS NULL", n as i64),
            "done": count("SELECT COUNT(*) FROM crm_touches WHERE sequence=?1 AND step=?2 AND status='done' AND deleted IS NULL", n as i64),
        }));
    }
    let pool = super::crm_mailboxes::sequence_pool(conn, seq);
    let mailboxes: Vec<Value> = pool.iter().map(|a| {
        let r: Option<(String, i64)> = conn.query_row("SELECT status, daily_cap FROM crm_mailboxes WHERE address=?1", [a], |r| Ok((r.get(0)?, r.get(1)?))).ok();
        json!({ "address": a, "status": r.as_ref().map(|x| x.0.clone()), "daily_cap": r.map(|x| x.1) })
    }).collect();
    let camp: Option<(String, String, String, String, i64)> = if campaign.is_empty() { None } else {
        conn.query_row("SELECT id, name, status, schedule, daily_limit FROM crm_campaigns WHERE id=?1 AND deleted IS NULL", [&campaign],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).ok()
    };
    let (h0, h1) = crate::runtime_jobs::crm_sender::hours();
    let weekends = std::env::var("AMUX_CRM_SEND_WEEKENDS").is_ok_and(|v| v == "1");
    let window = match camp.as_ref().filter(|c| !c.3.trim().is_empty()) {
        Some(c) => format!("campaign {} schedule {}", c.0, c.3),
        None => format!("{h0}:00 to {h1}:00 local, {}", if weekends { "every day" } else { "weekdays" }),
    };
    let held: Vec<Value> = conn
        .prepare("SELECT id, contact_id, step, seq_held_reason FROM crm_touches WHERE sequence=?1 AND deleted IS NULL AND status IN ('planned','drafted') AND seq_held_reason<>'' ORDER BY id LIMIT 50")
        .and_then(|mut st| st.query_map([seq], |r| Ok(json!({ "touch": r.get::<_, String>(0)?, "contact_id": r.get::<_, String>(1)?, "step": r.get::<_, i64>(2)?, "reason": r.get::<_, String>(3)? })))?.collect())
        .unwrap_or_default();
    let owner_held: i64 = conn.query_row("SELECT COUNT(*) FROM crm_touches WHERE sequence=?1 AND deleted IS NULL AND seq_hold=1 AND status IN ('planned','drafted')", [seq], |r| r.get(0)).unwrap_or(0);
    let history: Vec<Value> = conn
        .prepare("SELECT action, version, by, at, audience FROM crm_sequence_approvals WHERE sequence_id=?1 ORDER BY id DESC LIMIT 10")
        .and_then(|mut st| st.query_map([seq], |r| Ok(json!({ "action": r.get::<_, String>(0)?, "version": r.get::<_, String>(1)?, "by": r.get::<_, String>(2)?, "at": r.get::<_, i64>(3)?, "audience": r.get::<_, i64>(4)? })))?.collect())
        .unwrap_or_default();
    let total: i64 = by_channel.values().sum();
    Some(json!({
        "id": seq, "name": name, "version": ver, "state": state,
        "paused": paused_at.is_some(), "paused_at": paused_at, "paused_by": paused_by,
        "approval": if rec.version.is_empty() { Value::Null } else { json!({ "by": rec.by, "at": rec.at, "version": rec.version, "audience": rec.contacts.len(), "current": rec.version == ver }) },
        "audience": { "active": active.len(), "covered": active.len() - pending.len(), "pending": pending.len(), "pending_ids": pending.iter().take(50).collect::<Vec<_>>() },
        "steps": per_step, "by_channel": by_channel, "would_go": total,
        "send": { "window": window, "campaign": camp.as_ref().map(|c| json!({ "id": c.0, "name": c.1, "status": c.2, "schedule": c.3, "daily_limit": c.4 })),
                  "message_daily_cap": crate::config::env_i64("AMUX_CRM_MESSAGE_DAILY_CAP", 30) },
        "mailboxes": mailboxes, "accounts": accounts, "assignee": assignee,
        "held": held, "held_by_owner": owner_held, "rails": RAILS, "history": history,
        "measured": true, "n_considered": active.len(),
    }))
}

async fn approval_route(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> { Ok(summary(&*store.read()?, &id)) }).await {
        Ok(Ok(Some(v))) => Json(v).into_response(),
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, json!({ "error": "no sequence with that id", "code": "not_found" })),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

// ---- approve, pause, resume ---------------------------------------------------------

fn actor(headers: &HeaderMap) -> String {
    super::human_proof::proven(headers).map(|p| p.actor()).unwrap_or_else(|| "owner".into())
}

fn log_row(conn: &rusqlite::Connection, seq: &str, action: &str, ver: &str, by: &str, audience: i64, summary: &Value) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO crm_sequence_approvals (sequence_id, action, version, by, at, audience, summary) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        rusqlite::params![seq, action, ver, by, now_secs(), audience, summary.to_string()],
    )?;
    Ok(())
}

/// The outcome of an approve: Ok(summary after) or Err((status, body)).
type Decided = Result<Value, (StatusCode, Value)>;

/// Approve `seq` at `seen` (the version the owner saw), optionally checking
/// the audience size they saw. Shared by the route and the Needs-you card.
pub(crate) async fn approve(state: &AppState, headers: &HeaderMap, uri: &axum::http::Uri, seq: &str, seen: &str, audience_seen: Option<i64>) -> Response {
    if let Err(r) = super::land_approvals::owner_only(state, headers, uri, "sequence_approve_refused", "approve a sequence") {
        return *r;
    }
    let by = actor(headers);
    let (who, trace) = (super::attribution::current(), super::trace::current());
    let out: Arc<Mutex<Option<Decided>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let (s, seen, by2) = (seq.to_string(), seen.trim().to_string(), by.clone());
    let res = state
        .store
        .write_async(move |conn| {
            let Some(before) = summary(conn, &s) else {
                *slot(&w) = Some(Err((StatusCode::NOT_FOUND, json!({ "error": "no sequence with that id", "code": "not_found" }))));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            };
            let current = before["version"].as_str().unwrap_or("").to_string();
            if seen.is_empty() || seen != current {
                *slot(&w) = Some(Err((StatusCode::CONFLICT, json!({
                    "error": if seen.is_empty() { "send the version you are approving (from GET /approval)".to_string() } else { format!("the sequence changed since you saw it ({seen}); it is now {current}") },
                    "code": "crm_sequence_changed", "summary": before }))));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            let aud = audience(conn, &s);
            if let Some(n) = audience_seen.filter(|n| *n != aud.len() as i64) {
                *slot(&w) = Some(Err((StatusCode::CONFLICT, json!({
                    "error": format!("you saw {n} people; {} are enrolled now", aud.len()), "code": "crm_sequence_audience_changed", "summary": before }))));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            let contacts: BTreeMap<String, String> = aud.iter().cloned().collect();
            conn.execute(
                "UPDATE crm_sequences SET approved_version=?2, approved_by=?3, approved_at=?4, approved_contacts=?5, updated=?4 WHERE id=?1",
                rusqlite::params![&s, &current, &by2, now_secs(), json!(contacts).to_string()],
            )?;
            // A held reason belongs to the last attempt; the next tick writes it again if it still holds.
            conn.execute("UPDATE crm_touches SET seq_held_reason='' WHERE sequence=?1 AND status IN ('planned','drafted')", [&s])?;
            log_row(conn, &s, "approved", &current, &by2, aud.len() as i64, &before)?;
            super::attribution::note_in(conn, who.as_ref(), trace.as_ref(), "crm_sequence", &s, "approved", &by2, None);
            *slot(&w) = Some(Ok(summary(conn, &s).unwrap_or(Value::Null)));
            Ok(WriteOutcome { applied: true, events: vec![ev("crm_sequence", &s, MutationKind::Updated)] })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let taken = slot(&out).take();
    match taken {
        Some(Ok(after)) => {
            tracing::info!(target: "amux::crm", sequence = %seq, version = %seen_prefix(after["version"].as_str().unwrap_or("")), by = %by,
                audience = after["audience"]["active"].as_i64().unwrap_or(0), measured = true, n_considered = 1, verdict = "sequence_approved",
                "the owner approved a sequence: its covered touches go out on schedule without asking per touch");
            let (approved, held) = auto_approve(state, Some(seq)).await;
            super::crm_approvals::sync(state).await;
            let store = state.store.clone();
            let s = seq.to_string();
            let fresh = tokio::task::spawn_blocking(move || store.read().ok().and_then(|c| summary(&c, &s))).await.ok().flatten().unwrap_or(after);
            Json(json!({ "ok": true, "approval": fresh, "auto_approved": approved, "held": held })).into_response()
        }
        Some(Err((code, body))) => {
            tracing::info!(target: "amux::crm", sequence = %seq, code = %body["code"].as_str().unwrap_or(""), measured = true, n_considered = 1,
                verdict = "sequence_approve_refused", "a sequence approval was refused: {}", body["error"].as_str().unwrap_or(""));
            err(code, body)
        }
        None => internal(anyhow::anyhow!("sequence approve produced no outcome")),
    }
}

fn seen_prefix(v: &str) -> String {
    v.chars().take(8).collect()
}

async fn approve_route(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap, Path(id): Path<String>, body: Option<Json<Value>>) -> Response {
    let body = body.map(|b| b.0).unwrap_or(Value::Null);
    let seen = body.get("version").and_then(Value::as_str).unwrap_or("").to_string();
    approve(&state, &headers, &uri, &id, &seen, body.get("audience").and_then(Value::as_i64)).await
}

async fn set_paused(state: AppState, uri: axum::http::Uri, headers: HeaderMap, seq: String, pause: bool) -> Response {
    let what = if pause { "pause a sequence" } else { "resume a sequence" };
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "sequence_pause_refused", what) {
        return *r;
    }
    let by = actor(&headers);
    let found = Arc::new(Mutex::new(false));
    let f = found.clone();
    let (s, b) = (seq.clone(), by.clone());
    let res = state
        .store
        .write_async(move |conn| {
            let Some(sum) = summary(conn, &s) else { return Ok(WriteOutcome { applied: false, events: vec![] }) };
            *slot(&f) = true;
            let now = now_secs();
            let n = if pause {
                conn.execute("UPDATE crm_sequences SET paused_at=?2, paused_by=?3, updated=?2 WHERE id=?1 AND paused_at IS NULL", rusqlite::params![&s, now, &b])?
            } else {
                conn.execute("UPDATE crm_sequences SET paused_at=NULL, paused_by='', updated=?2 WHERE id=?1 AND paused_at IS NOT NULL", rusqlite::params![&s, now])?
            };
            if n > 0 {
                log_row(conn, &s, if pause { "paused" } else { "resumed" }, sum["version"].as_str().unwrap_or(""), &b,
                    sum["audience"]["active"].as_i64().unwrap_or(0), &sum)?;
            }
            Ok(WriteOutcome { applied: n > 0, events: if n > 0 { vec![ev("crm_sequence", &s, MutationKind::Updated)] } else { vec![] } })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    if !*slot(&found) {
        return err(StatusCode::NOT_FOUND, json!({ "error": "no sequence with that id", "code": "not_found" }));
    }
    tracing::info!(target: "amux::crm", sequence = %seq, by = %by, measured = true, n_considered = 1,
        verdict = if pause { "sequence_paused" } else { "sequence_resumed" },
        "{}", if pause { "the owner paused a sequence: nothing of it is approved, sent or typed" } else { "the owner resumed a sequence" });
    if !pause {
        auto_approve(&state, Some(&seq)).await;
    }
    super::crm_approvals::sync(&state).await;
    let store = state.store.clone();
    let sum = tokio::task::spawn_blocking(move || store.read().ok().and_then(|c| summary(&c, &seq))).await.ok().flatten();
    Json(json!({ "ok": true, "approval": sum })).into_response()
}

async fn pause_route(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap, Path(id): Path<String>) -> Response {
    set_paused(state, uri, headers, id, true).await
}

async fn resume_route(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap, Path(id): Path<String>) -> Response {
    set_paused(state, uri, headers, id, false).await
}

// ---- automatic approval -----------------------------------------------------------------

/// Changes already reported, so a changed sequence is logged once per version.
static CHANGED_SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// The touches an approved sequence approves now: drafted, outward, not held
/// by the owner, due, their person covered, no earlier step still open.
/// (touch, sequence, version, previous held reason)
fn candidates(conn: &rusqlite::Connection, only: Option<&str>, today: &str) -> rusqlite::Result<Vec<(String, String, String, String)>> {
    let seqs: Vec<(String, String)> = conn
        .prepare("SELECT id, approved_version FROM crm_sequences WHERE deleted IS NULL AND approved_version<>'' AND paused_at IS NULL AND (?1='' OR id=?1)")?
        .query_map([only.unwrap_or("")], |r| Ok((r.get(0)?, r.get(1)?)))?
        .filter_map(Result::ok)
        .collect();
    let mut out = Vec::new();
    for (seq, approved) in seqs {
        let current = version(conn, &seq).unwrap_or_default();
        if current != approved {
            let key = format!("{seq}@{current}");
            let mut g = slot(&CHANGED_SEEN);
            if g.get_or_insert_with(HashSet::new).insert(key) {
                tracing::info!(target: "amux::crm", sequence = %seq, approved = %seen_prefix(&approved), current = %seen_prefix(&current), measured = true, n_considered = 1,
                    verdict = "sequence_changed_needs_reapproval", "a sequence changed after its approval; nothing more of it goes out until the owner approves the new version");
            }
            continue;
        }
        let rows: Vec<(String, String, String, i64, String)> = conn
            .prepare("SELECT id, contact_id, action, step, seq_held_reason FROM crm_touches WHERE sequence=?1 AND deleted IS NULL AND status='drafted' \
                      AND seq_hold=0 AND trim(body)<>'' AND (due_date='' OR due_date<=?2) ORDER BY step, id")?
            .query_map(rusqlite::params![&seq, today], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .filter_map(Result::ok)
            .collect();
        for (id, contact, action, step, held) in rows {
            if !super::crm_outbound::outward(&action) || !covers(conn, &seq, &contact) {
                continue;
            }
            if super::crm_outbound::earlier_open(conn, &seq, &contact, step.max(0) as usize)?.is_some() {
                continue;
            }
            out.push((id, seq.clone(), approved.clone(), held));
        }
    }
    Ok(out)
}

fn hold_touch(conn: &rusqlite::Connection, id: &str, seq: &str, rail: &str, why: &str, before: &str) -> rusqlite::Result<()> {
    if before != why {
        conn.execute("UPDATE crm_touches SET seq_held_reason=?2 WHERE id=?1", rusqlite::params![id, why])?;
        tracing::info!(target: "amux::crm", touch = %id, sequence = %seq, rail, measured = true, n_considered = 1,
            verdict = "sequence_touch_held", "a touch its approved sequence covers was held by a rail: {why}");
    }
    Ok(())
}

/// Approve every touch an approved sequence covers whose day has come
/// (`only`: one sequence). Returns (approved, held). Runs on the CRM tick.
pub(crate) async fn auto_approve(state: &AppState, only: Option<&str>) -> (usize, usize) {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    // An email to an unchecked address is checked first, as the owner's approve does.
    let unchecked: Vec<String> = {
        let (store, t, o) = (state.store.clone(), today.clone(), only.map(str::to_string));
        tokio::task::spawn_blocking(move || -> Vec<String> {
            let Ok(conn) = store.read() else { return vec![] };
            let ids: Vec<String> = candidates(&conn, o.as_deref(), &t).unwrap_or_default().into_iter().map(|c| c.0).collect();
            ids.iter().filter_map(|id| conn.query_row(
                "SELECT t.contact_id FROM crm_touches t JOIN crm_contacts c ON c.id=t.contact_id WHERE t.id=?1 AND t.channel='email' AND c.email_check=''",
                [id], |r| r.get::<_, String>(0)).ok()).take(10).collect()
        }).await.unwrap_or_default()
    };
    for c in &unchecked {
        super::crm_close::check_and_store(state, c).await;
    }
    let out: Arc<Mutex<(Vec<Value>, usize)>> = Arc::new(Mutex::new((vec![], 0)));
    let w = out.clone();
    let o = only.map(str::to_string);
    let res = state
        .store
        .write_async(move |conn| {
            let mut events = vec![];
            for (id, seq, ver, before) in candidates(conn, o.as_deref(), &today)? {
                let voice: String = conn.query_row("SELECT COALESCE(voice_check,'') FROM crm_touches WHERE id=?1", [&id], |r| r.get(0)).unwrap_or_default();
                if let Some(why) = voice_refusal(&voice) {
                    hold_touch(conn, &id, &seq, "crm_voice", &why, &before)?;
                    slot(&w).1 += 1;
                    continue;
                }
                let by = format!("sequence:{seq}@{}", seen_prefix(&ver));
                match super::crm_agent::approve_in_as(conn, &id, &by)? {
                    Ok(n) if n > 0 => {
                        conn.execute("UPDATE crm_touches SET seq_held_reason='' WHERE id=?1", [&id])?;
                        if let Some(mut t) = super::crm_agent::touch_row(conn, &id)? {
                            t["approved_by_sequence"] = json!(seq);
                            t["window"] = json!(format!("POST /api/crm/touches/{id}/window when you start the send (amux crm window {id})"));
                            slot(&w).0.push(t);
                        }
                        events.push(ev("crm_touch", &id, MutationKind::Updated));
                        tracing::info!(target: "amux::crm", touch = %id, sequence = %seq, by = %by, measured = true, n_considered = 1,
                            verdict = "sequence_touch_auto_approved", "a touch its approved sequence covers was approved on its day");
                    }
                    Ok(_) => {}
                    Err((rail, why, _)) => {
                        hold_touch(conn, &id, &seq, rail, &why, &before)?;
                        slot(&w).1 += 1;
                    }
                }
            }
            let applied = !events.is_empty();
            Ok(WriteOutcome { applied, events })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(target: "amux::crm", error = %e, measured = false, n_considered = 0, verdict = "sequence_auto_approve_failed",
            "the approved sequences' due touches could not be approved this pass");
        return (0, 0);
    }
    let (rows, held) = std::mem::take(&mut *slot(&out));
    let n = rows.len();
    for t in rows {
        super::crm_agent::emit(state, "crm.touch.approved", t).await;
    }
    (n, held)
}

// ---- the browser window and the owner's hold -----------------------------------------

fn worker_of(headers: &HeaderMap) -> Option<String> {
    ["x-amux-session", "x-amux-worker"].iter().find_map(|h| {
        headers.get(*h).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    })
}

/// Why `caller` (None: the owner) may not open the window for `touch`, or None.
pub(crate) fn window_refusal(conn: &rusqlite::Connection, touch: &str, caller: Option<&str>) -> Option<(&'static str, String)> {
    let row: Option<(String, String, String, String)> = conn
        .query_row("SELECT status, assignee, sequence, contact_id FROM crm_touches WHERE id=?1 AND deleted IS NULL", [touch],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .ok();
    let Some((status, assignee, seq, contact)) = row else { return Some(("not_found", "no touch with that id".into())) };
    if status != "approved" {
        return Some(("crm_window_not_approved", format!("the touch is {status}; only an approved touch opens a window")));
    }
    if let Some(w) = caller.filter(|w| *w != assignee) {
        return Some(("crm_window_not_assignee", format!("{w} is not this touch's assignee ({assignee})")));
    }
    if seq.is_empty() {
        return Some(("crm_window_not_sequence", "an ad-hoc touch's window runs from the owner's approval; ask for a new approval if it closed".into()));
    }
    if let Some(why) = paused_hold(conn, touch) {
        return Some(("crm_sequence_paused", why));
    }
    if !covers(conn, &seq, &contact) {
        return Some(("crm_window_not_sequence_approved", format!("sequence {seq} is not approved for this person at its current version")));
    }
    if let Some((_, why, _)) = super::crm_outbound::repeat_first_touch(conn, touch) {
        return Some(("crm_touch_repeat", why));
    }
    None
}

/// When the window opened, or why it was refused (code, why).
type Opened = Result<i64, (&'static str, String)>;

async fn window_route(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let caller = worker_of(&headers);
    if caller.is_none() {
        if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "crm_touch_window_refused", "open a touch's window") {
            return *r;
        }
    }
    let out: Arc<Mutex<Option<Opened>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let (tid, c) = (id.clone(), caller.clone());
    let res = state
        .store
        .write_async(move |conn| {
            if let Some(r) = window_refusal(conn, &tid, c.as_deref()) {
                *slot(&w) = Some(Err(r));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            let now = now_secs();
            conn.execute("UPDATE crm_touches SET window_opened_at=?2 WHERE id=?1", rusqlite::params![&tid, now])?;
            *slot(&w) = Some(Ok(now));
            Ok(WriteOutcome { applied: true, events: vec![ev("crm_touch", &tid, MutationKind::Updated)] })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let taken = slot(&out).take();
    match taken {
        Some(Ok(at)) => {
            let until = at + super::outbound::window_s();
            tracing::info!(target: "amux::crm", touch = %id, worker = %caller.as_deref().unwrap_or("owner"), measured = true, n_considered = 1,
                verdict = "crm_touch_window_opened", "the assignee began a sequence-approved touch: its browser window is open");
            Json(json!({ "ok": true, "touch": id, "window_until": until })).into_response()
        }
        Some(Err((code, why))) => {
            tracing::info!(target: "amux::crm", touch = %id, code, measured = true, n_considered = 1, verdict = "crm_touch_window_refused",
                "a touch's window was not opened: {why}");
            let status = if code == "not_found" { StatusCode::NOT_FOUND } else if code == "crm_window_not_assignee" { StatusCode::FORBIDDEN } else { StatusCode::CONFLICT };
            err(status, json!({ "error": why, "code": code }))
        }
        None => internal(anyhow::anyhow!("window produced no outcome")),
    }
}

async fn hold_route(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap, Path(id): Path<String>, body: Option<Json<Value>>) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "crm_touch_hold_refused", "hold a touch") {
        return *r;
    }
    let hold = body.map(|b| b.0).unwrap_or(Value::Null).get("hold").and_then(Value::as_bool).unwrap_or(true);
    let found = Arc::new(Mutex::new(false));
    let f = found.clone();
    let tid = id.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let n = conn.execute("UPDATE crm_touches SET seq_hold=?2, updated=?3 WHERE id=?1 AND deleted IS NULL AND status IN ('planned','drafted','approved')",
                rusqlite::params![&tid, hold as i64, now_secs()])?;
            // Held after approval and not yet out: it comes back for the owner's own decision.
            if n > 0 && hold {
                conn.execute("UPDATE crm_touches SET status='drafted', approved_by='', approved_at=NULL WHERE id=?1 AND status='approved' AND trim(body)<>''", [&tid])?;
            }
            *slot(&f) = n > 0;
            Ok(WriteOutcome { applied: n > 0, events: if n > 0 { vec![ev("crm_touch", &tid, MutationKind::Updated)] } else { vec![] } })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    if !*slot(&found) {
        return err(StatusCode::CONFLICT, json!({ "error": "no open touch with that id", "code": "not_holdable" }));
    }
    tracing::info!(target: "amux::crm", touch = %id, hold, measured = true, n_considered = 1, verdict = "crm_touch_held_by_owner",
        "{}", if hold { "the owner held one touch for a per-item decision" } else { "the owner released a held touch back to its sequence" });
    if !hold {
        auto_approve(&state, None).await;
    }
    super::crm_approvals::sync(&state).await;
    Json(json!({ "ok": true, "touch": id, "hold": hold })).into_response()
}

// ---- the approval queue ------------------------------------------------------------------

/// One sequence waiting for the owner: its drafted outward touches that no
/// approval covers.
#[derive(Debug, Clone)]
pub(crate) struct Waiting {
    pub seq: String,
    pub name: String,
    pub assignee: String,
    pub state: &'static str,
    pub version: String,
    pub touches: Vec<String>,
    /// Who wrote the waiting drafts (each touch's assignee), distinct, in
    /// first-seen order. Often the sequence's own assignee; a sequence one
    /// worker built can have its touches drafted by another (AF-1781).
    pub touch_workers: Vec<String>,
    pub oldest: i64,
}

/// Every sequence with drafts that wait on its approval, oldest wait first.
pub(crate) fn waiting(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<Waiting>> {
    let rows: Vec<(String, String, String, String, i64, String)> = conn
        .prepare("SELECT t.id, t.sequence, t.contact_id, t.action, t.created, COALESCE(t.assignee, '') FROM crm_touches t JOIN crm_sequences s ON s.id=t.sequence AND s.deleted IS NULL \
                  WHERE t.deleted IS NULL AND t.status='drafted' AND t.seq_hold=0 ORDER BY t.created, t.id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .filter_map(Result::ok)
        .collect();
    let mut out: Vec<Waiting> = Vec::new();
    let mut seen: HashMap<String, Option<usize>> = HashMap::new();
    for (id, seq, contact, action, created, by) in rows {
        if !super::crm_outbound::outward(&action) || covers(conn, &seq, &contact) {
            continue;
        }
        let i = match seen.get(&seq) {
            Some(i) => *i,
            None => {
                let i = (|| {
                    let (name, assignee): (String, String) = conn.query_row("SELECT name, assignee FROM crm_sequences WHERE id=?1", [&seq], |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
                    let (state, _) = state_of(conn, &seq)?;
                    out.push(Waiting { seq: seq.clone(), name, assignee, state, version: version(conn, &seq)?, touches: vec![], touch_workers: vec![], oldest: created });
                    Some(out.len() - 1)
                })();
                seen.insert(seq.clone(), i);
                i
            }
        };
        if let Some(i) = i {
            out[i].touches.push(id);
            if !by.is_empty() && !out[i].touch_workers.contains(&by) {
                out[i].touch_workers.push(by);
            }
        }
    }
    Ok(out)
}

/// The Outbound tab's waiting count for the CRM: touches still asked one by
/// one (ad hoc or held by the owner) plus one per sequence waiting.
pub(crate) fn needs_count(conn: &rusqlite::Connection) -> i64 {
    let per_item: i64 = conn
        .prepare("SELECT t.id, t.action FROM crm_touches t LEFT JOIN crm_sequences s ON s.id=t.sequence AND s.deleted IS NULL \
                  WHERE t.deleted IS NULL AND t.status='drafted' AND (s.id IS NULL OR t.seq_hold=1)")
        .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<String>>>())
        .map(|v| v.iter().filter(|a| super::crm_outbound::outward(a)).count() as i64)
        .unwrap_or(0);
    per_item + waiting(conn).map(|w| w.len() as i64).unwrap_or(0)
}

/// Fold the Outbound feed's CRM items: a drafted touch its sequence covers
/// reads `scheduled` (it goes out on its day without asking), one its
/// sequence's approval would cover is replaced by ONE item for the sequence
/// with the summary, and ad-hoc or owner-held touches stay as they are.
/// How a waiting sequence belongs to one worker's view: the worker owns the
/// sequence (its assignee), or wrote one of the drafts its approval would
/// send. None when it is neither, and the sequence stays off that worker's
/// Outbound tab. The fleet view (`w` empty) takes every sequence, unlabelled
/// by rule, as it always has.
pub(crate) fn sequence_match(w: &str, s: &Waiting) -> Option<&'static str> {
    if s.assignee == w {
        Some("sequence_owner")
    } else if s.touch_workers.iter().any(|t| t == w) {
        Some("sequence_touches")
    } else {
        None
    }
}

/// `w` is the worker the view is for ('' for every worker). Before AF-1781
/// this pushed EVERY waiting sequence into every worker's feed, labelled
/// with the sequence's assignee, so gtm-campaigns' tab listed amux's,
/// amux-gtm's and gtm-engine's sequences. A worker's view now gets the
/// sequences it owns or drafted for, each tagged `matched_by`.
pub(crate) fn fold_feed(conn: &rusqlite::Connection, w: &str, items: &mut Vec<Value>, totals: &mut HashMap<&'static str, u64>, crm: &mut HashMap<&'static str, u64>) {
    let mut keep = Vec::with_capacity(items.len());
    let (mut removed, mut moved) = (0u64, 0u64);
    for mut it in std::mem::take(items) {
        let is_crm_need = it["kind"] == "crm" && it["state"] == "needs";
        let id = it["id"].as_str().unwrap_or("").to_string();
        if !is_crm_need {
            keep.push(it);
            continue;
        }
        let Some(seq) = sequence_level(conn, &id) else { keep.push(it); continue };
        let contact = it["contact_id"].as_str().unwrap_or("").to_string();
        if covers(conn, &seq, &contact) {
            let held: String = conn.query_row("SELECT seq_held_reason FROM crm_touches WHERE id=?1", [&id], |r| r.get(0)).unwrap_or_default();
            let due: String = conn.query_row("SELECT due_date FROM crm_touches WHERE id=?1", [&id], |r| r.get(0)).unwrap_or_default();
            it["state"] = json!("scheduled");
            it["decidable"] = json!(false);
            it["editable"] = json!(false);
            it["approved_by_sequence"] = json!(seq);
            it["decision_reason"] = json!(if !held.is_empty() {
                format!("Approved with sequence {seq}, held by a rail: {held}")
            } else if let Some(why) = paused_hold(conn, &id) {
                format!("Approved with {why}")
            } else {
                format!("Approved with sequence {seq}; it goes out on {}", if due.is_empty() { "its day".to_string() } else { due })
            });
            moved += 1;
            keep.push(it);
        } else {
            removed += 1;
        }
    }
    let view = w;
    let mut n = 0u64;
    for w in &waiting(conn).unwrap_or_default() {
        let matched = if view.is_empty() { None } else {
            match sequence_match(view, w) {
                Some(rule) => Some(rule),
                None => continue,
            }
        };
        let Some(sum) = summary(conn, &w.seq) else { continue };
        n += 1;
        let by_ch = sum["by_channel"].as_object().map(|o| o.iter().map(|(k, v)| format!("{} {k}", v.as_i64().unwrap_or(0))).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let pending = sum["audience"]["pending"].as_i64().unwrap_or(0);
        let lead = match w.state {
            "changed_since_approval" => "Changed since you approved it".to_string(),
            "new_enrollees_pending" => format!("{pending} new {} since you approved it", if pending == 1 { "person" } else { "people" }),
            _ => "Approve once and every step goes out on schedule".to_string(),
        };
        let mut row = json!({
            "ref": format!("crm:{}", w.seq), "kind": "crm", "id": w.seq, "channel": "sequence", "state": "needs",
            "worker": w.assignee, "created": w.oldest as f64, "action": "sequence",
            "text": format!("{}\n{lead}. {} waiting draft{} now; up to {by_ch} over the sequence.", w.name, w.touches.len(), if w.touches.len() == 1 { "" } else { "s" }),
            "subject": format!("Sequence {}: {}", w.seq, w.name), "to": format!("{} people", sum["audience"]["active"].as_i64().unwrap_or(0)),
            "to_name": w.name, "account": sum["mailboxes"].as_array().map(|a| a.iter().filter_map(|m| m["address"].as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default(),
            "reason": lead, "sequence": w.seq, "is_sequence": true, "decidable": false, "editable": false,
            "via": "api", "connector": "", "connector_label": "the CRM", "touches": w.touches, "sequence_approval": sum,
        });
        if let Some(rule) = matched {
            // Two workers can share one sequence: the row stays the
            // sequence owner's (its approval and redraft go to them) and
            // says who wrote the drafts when that is someone else.
            let others: Vec<&String> = w.touch_workers.iter().filter(|t| **t != w.assignee).collect();
            row["matched_by"] = json!(rule);
            if !others.is_empty() {
                row["touches_by"] = json!(others);
                row["worker_label"] = json!(format!("{}, touches by {}", w.assignee, others.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
            }
        }
        keep.push(row);
    }
    for t in [totals, crm] {
        let needs = t.entry("needs").or_insert(0);
        *needs = needs.saturating_sub(removed + moved) + n;
        *t.entry("scheduled").or_insert(0) += moved;
    }
    *items = keep;
}

/// The owner's Reject on a sequence's Needs-you card: decline the drafts that
/// wait on its approval, with the owner's note (as a batch Reject did).
pub(crate) fn waiting_for(conn: &rusqlite::Connection, seq: &str) -> Vec<String> {
    waiting(conn).unwrap_or_default().into_iter().find(|w| w.seq == seq).map(|w| w.touches).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::standing_approvals::tests::{call, test_state};

    const OWNER: [(&str, &str); 1] = [("authorization", "Bearer owner-secret")];
    const GTM: [(&str, &str); 1] = [("x-amux-session", "gtm")];

    async fn setup(steps: Value) -> (Router, AppState, String, Vec<String>) {
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(crate::api::crm_agent::routes())
            .merge(crate::api::crm_outbound::routes()).merge(routes()).with_state(state.clone());
        let (_, sq) = call(&app, "POST", "/sequences", &GTM, Some(json!({"name": "e.l.f.", "steps": steps}))).await;
        let seq = sq["id"].as_str().unwrap().to_string();
        let mut ids = vec![];
        for (n, e, l) in [("Ada One", "ada@acme.io", "linkedin.com/in/ada-one"), ("Bo Two", "bo@beta.io", "linkedin.com/in/bo-two")] {
            let (_, p) = call(&app, "POST", "/contacts", &OWNER, Some(json!({"name": n, "email": e, "linkedin": l, "company": "Acme"}))).await;
            ids.push(p["id"].as_str().unwrap().to_string());
        }
        // Mark the addresses checked so approval does not reach out to a verifier.
        state.store.write_async(|c| { c.execute("UPDATE crm_contacts SET email_check='ok'", [])?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        (app, state, seq, ids)
    }

    async fn enroll(app: &Router, seq: &str, ids: &[String]) -> Vec<String> {
        let (st, e) = call(app, "POST", &format!("/sequences/{seq}/enroll"), &GTM, Some(json!({"contact_ids": ids, "assignee": "gtm"}))).await;
        assert!(st.is_success(), "{e}");
        e["enrolled"].as_array().unwrap().iter().map(|t| t["touch_id"].as_str().unwrap().to_string()).collect()
    }

    fn touch(state: &AppState, id: &str) -> (String, String, String) {
        state.store.read().unwrap()
            .query_row("SELECT status, approved_by, seq_held_reason FROM crm_touches WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
    }

    fn linkedin_steps() -> Value {
        json!([{"day": 0, "channel": "linkedin", "action": "connect", "template": "Hi {first_name}, saw your work at {company}."},
               {"day": 1, "channel": "linkedin", "action": "dm", "after": "accepted", "template": "Thanks for connecting, {first_name}."}])
    }

    async fn approve_now(app: &Router, seq: &str) -> (StatusCode, Value) {
        let (_, a) = call(app, "GET", &format!("/sequences/{seq}/approval"), &OWNER, None).await;
        call(app, "POST", &format!("/sequences/{seq}/approve"), &OWNER, Some(json!({"version": a["version"], "audience": a["audience"]["active"]}))).await
    }

    // The owner's one click records the approval and approves the covered,
    // due touches as the sequence, with no per-touch approve.
    #[tokio::test]
    async fn one_approve_records_the_state_and_approves_every_covered_due_touch() {
        let (app, state, seq, ids) = setup(linkedin_steps()).await;
        let touches = enroll(&app, &seq, &ids).await;
        let (_, a) = call(&app, "GET", &format!("/sequences/{seq}/approval"), &OWNER, None).await;
        assert_eq!(a["state"], "unapproved", "{a}");
        assert_eq!(a["audience"]["active"], 2);
        assert_eq!(a["by_channel"]["linkedin"], 4, "two people, a connect and a DM each: {a}");
        assert_eq!(a["steps"][1]["only_if_accepted"], true);
        let (st, r) = approve_now(&app, &seq).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert_eq!(r["auto_approved"], 2, "{r}");
        assert_eq!(r["approval"]["state"], "approved");
        assert_eq!(r["approval"]["approval"]["audience"], 2);
        for t in &touches {
            let (status, by, _) = touch(&state, t);
            assert_eq!(status, "approved");
            assert!(by.starts_with(&format!("sequence:{seq}@")), "{by}");
        }
        let logged: i64 = state.store.read().unwrap().query_row("SELECT COUNT(*) FROM crm_sequence_approvals WHERE sequence_id=?1 AND action='approved'", [&seq], |r| r.get(0)).unwrap();
        assert_eq!(logged, 1, "who approved what is kept");
        // An unchanged approved sequence asks nothing again.
        assert!(waiting(&state.store.read().unwrap()).unwrap().is_empty());
    }

    // Owner, 12-10 09:03: "Follow ups if part of the sequence should not need
    // approval". A later step planned after the approval reads as covered by
    // the sequence (approved on its day), not as waiting for the owner; after
    // a change it says it waits for a re-approve.
    #[tokio::test]
    async fn a_later_step_of_an_approved_sequence_reads_covered_not_waiting() {
        let (app, state, seq, ids) = setup(linkedin_steps()).await;
        enroll(&app, &seq, &ids[..1]).await;
        assert_eq!(approve_now(&app, &seq).await.0, StatusCode::OK);
        let (s2, who) = (seq.clone(), ids[0].clone());
        state.store.write_async(move |c| {
            c.execute("INSERT INTO crm_touches (id, contact_id, channel, action, sequence, step, status, due_date, created, updated) \
                       VALUES ('TCH-777', ?1, 'linkedin', 'dm', ?2, 2, 'drafted', '2099-01-05', 1, 1)", rusqlite::params![who, s2])?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let row = |app: Router, who: String| async move {
            let (_, t) = call(&app, "GET", &format!("/touches?contact_id={who}"), &OWNER, None).await;
            t.as_array().unwrap().iter().find(|x| x["id"] == "TCH-777").cloned().unwrap()
        };
        let r = row(app.clone(), ids[0].clone()).await;
        assert_eq!((r["covered_by"]["sequence"].as_str(), r["covered_by"]["goes_on"].as_str()), (Some(seq.as_str()), Some("2099-01-05")), "{r}");
        assert!(r.get("awaiting").is_none(), "{r}");
        let mut steps = linkedin_steps();
        steps[1]["template"] = json!("Thanks, {first_name}. A new line.");
        call(&app, "PATCH", &format!("/sequences/{seq}"), &OWNER, Some(json!({"steps": steps}))).await;
        let r = row(app.clone(), ids[0].clone()).await;
        assert!(r.get("covered_by").is_none(), "{r}");
        assert!(r["awaiting"].as_str().unwrap_or("").contains("re-approve"), "{r}");
    }

    // A stale version is refused with the new summary, and a step-copy change
    // after approval stops the automatic approval until it is approved again.
    #[tokio::test]
    async fn a_template_change_needs_reapproval_and_stops_automatic_approval() {
        let (app, state, seq, ids) = setup(linkedin_steps()).await;
        enroll(&app, &seq, &ids[..1]).await;
        let (st, _) = approve_now(&app, &seq).await;
        assert_eq!(st, StatusCode::OK);
        let (_, before) = call(&app, "GET", &format!("/sequences/{seq}/approval"), &OWNER, None).await;
        let mut steps = linkedin_steps();
        steps[0]["template"] = json!("Hi {first_name}, a different note.");
        call(&app, "PATCH", &format!("/sequences/{seq}"), &OWNER, Some(json!({"steps": steps}))).await;
        let (_, after) = call(&app, "GET", &format!("/sequences/{seq}/approval"), &OWNER, None).await;
        assert_eq!(after["state"], "changed_since_approval", "{after}");
        let (st, r) = call(&app, "POST", &format!("/sequences/{seq}/approve"), &OWNER, Some(json!({"version": before["version"]}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_sequence_changed")));
        assert_eq!(r["summary"]["version"], after["version"], "the refusal carries the new summary");
        // Bo enrolled now waits: the changed sequence does not approve him.
        let bo = enroll(&app, &seq, &ids[1..]).await;
        assert_eq!(auto_approve(&state, Some(&seq)).await.0, 0);
        assert_eq!(touch(&state, &bo[0]).0, "drafted");
        let w = waiting(&state.store.read().unwrap()).unwrap();
        assert_eq!((w.len(), w[0].state), (1, "changed_since_approval"));
    }

    // A person enrolled after the approval waits alone; the covered keep going.
    #[tokio::test]
    async fn a_new_enrollee_is_pending_alone() {
        let (app, state, seq, ids) = setup(linkedin_steps()).await;
        enroll(&app, &seq, &ids[..1]).await;
        approve_now(&app, &seq).await;
        let bo = enroll(&app, &seq, &ids[1..]).await;
        let (_, a) = call(&app, "GET", &format!("/sequences/{seq}/approval"), &OWNER, None).await;
        assert_eq!(a["state"], "new_enrollees_pending");
        assert_eq!((a["audience"]["pending"].as_i64(), a["audience"]["covered"].as_i64()), (Some(1), Some(1)));
        assert_eq!(a["audience"]["pending_ids"][0], ids[1].as_str());
        assert_eq!(auto_approve(&state, Some(&seq)).await.0, 0);
        assert_eq!(touch(&state, &bo[0]).0, "drafted");
        let w = waiting(&state.store.read().unwrap()).unwrap();
        assert_eq!(w[0].touches, bo, "only the new person's touch waits");
        let (st, r) = approve_now(&app, &seq).await;
        assert_eq!((st, r["auto_approved"].as_i64()), (StatusCode::OK, Some(1)), "{r}");
    }

    // Pause is the kill switch: nothing is approved, the window stays shut.
    #[tokio::test]
    async fn pause_stops_it_and_resume_picks_it_up() {
        let (app, state, seq, ids) = setup(linkedin_steps()).await;
        let (_, s) = call(&app, "POST", &format!("/sequences/{seq}/pause"), &OWNER, None).await;
        assert_eq!(s["approval"]["paused"], true, "{s}");
        let ts = enroll(&app, &seq, &ids).await;
        approve_now(&app, &seq).await;
        assert_eq!(touch(&state, &ts[0]).0, "drafted", "a paused sequence approves nothing");
        let (_, r) = call(&app, "POST", &format!("/sequences/{seq}/resume"), &OWNER, None).await;
        assert_eq!(r["approval"]["paused"], false);
        assert_eq!(touch(&state, &ts[0]).0, "approved");
        call(&app, "POST", &format!("/sequences/{seq}/pause"), &OWNER, None).await;
        let conn = state.store.read().unwrap();
        assert!(paused_hold(&conn, &ts[0]).is_some());
        assert!(window_refusal(&conn, &ts[0], Some("gtm")).is_some_and(|r| r.0 == "crm_sequence_paused"));
        assert_eq!(super::super::outbound::window_in(&conn, "gtm", "linkedin.com", now_secs()), None, "a paused sequence's touch opens no window");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM crm_sequence_approvals WHERE sequence_id=?1 AND action IN ('paused','resumed')", [&seq], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
    }

    // An opted-out person's touch is held with its reason, not sent.
    #[tokio::test]
    async fn an_opted_out_contact_is_held_with_the_reason() {
        let (app, state, seq, ids) = setup(linkedin_steps()).await;
        let ts = enroll(&app, &seq, &ids).await;
        state.store.write_async({ let a = ids[0].clone(); move |c| { c.execute("UPDATE crm_contacts SET unsubscribed_at=1 WHERE id=?1", [&a])?; Ok(WriteOutcome { applied: true, events: vec![] }) } }).await.unwrap();
        let (_, r) = approve_now(&app, &seq).await;
        assert_eq!((r["auto_approved"].as_i64(), r["held"].as_i64()), (Some(1), Some(1)), "{r}");
        let (status, _, why) = touch(&state, &ts[0]);
        assert_eq!(status, "drafted");
        assert!(!why.is_empty(), "the hold says why");
        assert_eq!(touch(&state, &ts[1]).0, "approved");
    }

    // Only the owner approves, pauses or holds; a worker is refused with why.
    #[tokio::test]
    async fn a_worker_cannot_approve_pause_or_hold() {
        let (app, _state, seq, ids) = setup(linkedin_steps()).await;
        let ts = enroll(&app, &seq, &ids).await;
        let (_, a) = call(&app, "GET", &format!("/sequences/{seq}/approval"), &GTM, None).await;
        let (st, r) = call(&app, "POST", &format!("/sequences/{seq}/approve"), &[("authorization", "Bearer owner-secret"), ("x-amux-session", "gtm")], Some(json!({"version": a["version"]}))).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{r}");
        assert!(r["why"].as_str().is_some_and(|w| !w.is_empty()));
        assert_eq!(call(&app, "POST", &format!("/sequences/{seq}/pause"), &GTM, None).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "POST", &format!("/touches/{}/hold", ts[0]), &GTM, None).await.0, StatusCode::FORBIDDEN);
    }

    // The window opens when the worker starts the send, for a sequence-approved
    // touch, even one approved per item long before; not for a stranger.
    #[tokio::test]
    async fn the_window_opens_for_a_sequence_approved_linkedin_touch_when_its_worker_starts() {
        let (app, state, seq, ids) = setup(linkedin_steps()).await;
        let ts = enroll(&app, &seq, &ids[..1]).await;
        // Approved per item yesterday, before the sequence approval.
        call(&app, "POST", &format!("/touches/{}/approve", ts[0]), &OWNER, None).await;
        state.store.write_async({ let t = ts[0].clone(); move |c| { c.execute("UPDATE crm_touches SET approved_at=approved_at-86400 WHERE id=?1", [&t])?; Ok(WriteOutcome { applied: true, events: vec![] }) } }).await.unwrap();
        let now = now_secs();
        assert_eq!(super::super::outbound::window_in(&state.store.read().unwrap(), "gtm", "linkedin.com", now), None, "yesterday's approval is closed");
        let (st, r) = call(&app, "POST", &format!("/touches/{}/window", ts[0]), &GTM, None).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_window_not_sequence_approved")), "{r}");
        approve_now(&app, &seq).await;
        let (st, r) = call(&app, "POST", &format!("/touches/{}/window", ts[0]), &[("x-amux-session", "other")], None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{r}");
        let (st, r) = call(&app, "POST", &format!("/touches/{}/window", ts[0]), &GTM, None).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert_eq!(super::super::outbound::window_in(&state.store.read().unwrap(), "gtm", "linkedin.com", now_secs()), Some(format!("touch:{}", ts[0])));
    }

    // The owner holds one touch: it leaves the sequence's automatic approval
    // and waits as a per-item draft; release hands it back.
    #[tokio::test]
    async fn an_owner_hold_makes_one_touch_per_item_again() {
        let (app, state, seq, ids) = setup(linkedin_steps()).await;
        let ts = enroll(&app, &seq, &ids).await;
        approve_now(&app, &seq).await;
        let (st, _) = call(&app, "POST", &format!("/touches/{}/hold", ts[0]), &OWNER, Some(json!({"hold": true}))).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(touch(&state, &ts[0]).0, "drafted", "pulled back from sending");
        assert_eq!(auto_approve(&state, Some(&seq)).await.0, 0, "a held touch is the owner's own decision");
        assert_eq!(sequence_level(&state.store.read().unwrap(), &ts[0]), None);
        assert_eq!(needs_count(&state.store.read().unwrap()), 1, "it is asked per item");
        call(&app, "POST", &format!("/touches/{}/hold", ts[0]), &OWNER, Some(json!({"hold": false}))).await;
        assert_eq!(touch(&state, &ts[0]).0, "approved");
    }

    // The queue lists the sequence once, not its touches; ad-hoc stays per item.
    #[tokio::test]
    async fn the_queue_lists_a_sequence_not_its_touches() {
        let (app, state, seq, ids) = setup(linkedin_steps()).await;
        let ts = enroll(&app, &seq, &ids).await;
        let (_, adhoc) = call(&app, "POST", "/touches", &GTM, Some(json!({"contact_id": ids[0], "channel": "x", "action": "dm", "body": "Hi Ada", "force": true}))).await;
        let conn = state.store.read().unwrap();
        let mut items: Vec<Value> = ts.iter().chain([adhoc["id"].as_str().unwrap().to_string()].iter())
            .map(|t| json!({"kind": "crm", "state": "needs", "id": t, "contact_id": if t == &ts[1] { ids[1].clone() } else { ids[0].clone() }})).collect();
        let (mut tot, mut crm) = (HashMap::from([("needs", 3u64)]), HashMap::from([("needs", 3u64)]));
        fold_feed(&conn, "", &mut items, &mut tot, &mut crm);
        let seq_items: Vec<&Value> = items.iter().filter(|i| i["is_sequence"] == true).collect();
        assert_eq!(seq_items.len(), 1, "{items:?}");
        assert_eq!(seq_items[0]["touches"].as_array().unwrap().len(), 2);
        assert_eq!(seq_items[0]["sequence_approval"]["state"], "unapproved");
        assert!(items.iter().any(|i| i["id"] == adhoc["id"]), "the ad-hoc touch stays");
        assert_eq!(items.len(), 2);
        assert_eq!(tot["needs"], 2, "one sequence and one ad-hoc touch");
        assert_eq!(needs_count(&conn), 2);
    }
}
