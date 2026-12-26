//! The agent side of the CRM (docs/design/crm.md; owner 2026-11-23: "a very
//! agentic-oriented CRM ... fields that allow the agent to take action on ...
//! multi-touch ... LinkedIn, Twitter ... real time ... subscribe to a user ...
//! websites ... career posting ... the event subscription, and then obviously
//! we're using the amux harness for all of this").
//!
//! Channels: where a person or company can be reached and watched.
//!   GET    /api/crm/channels[?owner_kind=&owner_id=&watch=1]
//!   POST   /api/crm/channels            {owner_kind, owner_id, kind, handle?, url?, watch?, check_every_min?, how?}
//!   PATCH  /api/crm/channels/{id}, DELETE (soft)
//!   GET    /api/crm/channels/due        watched channels a worker checks (how=browser), due now
//!   POST   /api/crm/channels/{id}/observed   {items: [{title, url?}]}: what a check saw
//! Touches: one planned action on one channel.
//!   GET    /api/crm/touches[?status=&assignee=&contact_id=&account_id=&channel=&sequence=&open=1&limit=]
//!   POST   /api/crm/touches             {contact_id|account_id, channel, action, body?, due_date?, assignee?, sequence?, step?}
//!   PATCH  /api/crm/touches/{id}        body, due date, assignee, result, status (not approved)
//!   POST   /api/crm/touches/{id}/approve   owner only
//!   POST   /api/crm/touches/{id}/done      {result?, result_url?, failed?}
//!   POST   /api/crm/touches/{id}/accepted  a sent LinkedIn connect was accepted
//!   DELETE /api/crm/touches/{id}/accepted  that accept was recorded by mistake
//!
//! Activity: the CRM events themselves, newest first, as a worker's subscription sees them.
//!   GET    /api/crm/activity[?limit=&type=]
//!
//! Real time is amux's event subscriptions (api/event_subs.rs). The server
//! emits, as source `crm`, so any worker's subscription can match:
//!   crm.channel.changed   a watched channel shows something new (items added)
//!   crm.touch.approved    the owner approved a touch; its assignee does it
//!   crm.touch.done        a touch was done (or failed)
//!   crm.contact.replied   mail or a LinkedIn message from a person in the CRM
//!   crm.touch.due         an open touch's day has come (api/crm_outbound.rs)
//!   crm.signup            an amux Cloud order arrived or changed status (api/crm_signups.rs)
//!
//! Websites and careers pages, RSS or Atom feeds (`feed`) and Google News
//! queries (`news`, api/crm_feeds.rs) are fetched by the server (runtime job crm-watch);
//! a social profile is checked by a worker through a signed-in browser route,
//! which reports through /observed, because those sites need a login and limit
//! automation. Mail and LinkedIn messages are captured into each person's
//! activity by the same job, so nobody types them in.
//!
//! Anything a person outside the company reads waits for the owner's approve
//! (the owner's standing rule: "Draft it and show me. I send it."). A worker can
//! plan, draft and record; only the owner bearer approves.

use super::calendar::query_rows_json;
use super::crm_accounts::{ev, now_secs, source_of};
use super::{internal, AppState};
use crate::db::board_store::next_issue_id;
use crate::db::WriteOutcome;
use amux_core::revision::MutationKind;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::types::Value as SqlValue;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/channels", get(list_channels).post(create_channel))
        .route("/channels/due", get(channels_due))
        .route("/channels/{id}", axum::routing::patch(patch_channel).delete(delete_channel))
        .route("/channels/{id}/observed", post(observed))
        .route("/touches", get(list_touches).post(create_touch))
        .route("/touches/{id}", axum::routing::patch(patch_touch))
        .route("/touches/{id}/approve", post(approve_touch))
        .route("/touches/{id}/done", post(done_touch))
        .route("/touches/{id}/accepted", post(accepted_touch).delete(unaccept_touch))
        .route("/activity", get(activity))
}

// Online and offline touch points (owner 2026-11-24: "it should support multiple
// touch points too offline and online"): a sequence can mix an email, a LinkedIn
// DM, a call, a letter by post and a meeting at an event.
// `feed` is an RSS or Atom URL and `news` a Google News query (api/crm_feeds.rs):
// a company's press and announcements, read beside its pages (row 25).
pub const KINDS: &[&str] = &["linkedin", "x", "instagram", "website", "careers", "feed", "news", "email", "phone", "youtube", "tiktok", "github",
    "sms", "imessage", "whatsapp", "slack", "telegram", "discord", "community", "post", "event", "in_person", "other"];
/// Channels whose approved touches the CRM sends itself (runtime_jobs/crm_sender.rs
/// `send_messages`): iMessage and SMS through Messages on this Mac, WhatsApp
/// through the Business API when it is set up or the owner's WhatsApp app,
/// Slack, Telegram and Discord through the chat bridge's bot.
pub const SERVER_SENT: &[&str] = &["imessage", "sms", "whatsapp", "slack", "telegram", "discord"];
pub const ACTIONS: &[&str] = &["dm", "comment", "connect", "email", "followup", "follow", "like", "call", "note",
    "text", "voicemail", "letter", "gift", "meet", "invite", "intro", "visit", "watch"];
/// Touch points that happen off a screen: the owner or a worker records them done.
pub const OFFLINE: &[&str] = &["post", "event", "in_person"];
const STATUSES: &[&str] = &["planned", "drafted", "approved", "done", "skipped", "failed"];
/// Items kept from a check, to tell the next one what is new.
const KEEP_ITEMS: usize = 400;

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn slot<T>(s: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Who checks a channel by default: the server fetches public pages; a worker
/// checks anything behind a login.
pub fn default_how(kind: &str) -> &'static str {
    match kind {
        "website" | "careers" | "github" | "feed" | "news" => "fetch",
        _ => "browser",
    }
}

// ---- channels ------------------------------------------------------------------

async fn list_channels(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let store = state.store.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> {
        let conn = store.read()?;
        let mut sql = String::from(
            "SELECT ch.*, COALESCE(c.name, a.name, '') AS owner_name FROM crm_channels ch \
             LEFT JOIN crm_contacts c ON ch.owner_kind='contact' AND c.id=ch.owner_id \
             LEFT JOIN crm_accounts a ON ch.owner_kind='account' AND a.id=ch.owner_id \
             WHERE ch.deleted IS NULL",
        );
        let mut args: Vec<String> = Vec::new();
        for (k, col) in [("owner_kind", "ch.owner_kind"), ("owner_id", "ch.owner_id"), ("kind", "ch.kind")] {
            if let Some(v) = q.get(k).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                args.push(v.to_string());
                sql.push_str(&format!(" AND {col}=?{}", args.len()));
            }
        }
        if q.get("watch").map(String::as_str) == Some("1") {
            sql.push_str(" AND ch.watch=1");
        }
        sql.push_str(" ORDER BY ch.owner_id, ch.kind");
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a as &dyn rusqlite::ToSql).collect();
        let mut rows = query_rows_json(&conn, &sql, &refs)?;
        for r in rows.iter_mut() {
            if let Some(o) = r.as_object_mut() {
                o.remove("last_items");
            }
        }
        Ok(rows)
    })
    .await;
    match joined {
        Ok(Ok(rows)) => Json(Value::Array(rows)).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e),
    }
}

async fn create_channel(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let s = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (owner_kind, owner_id, kind) = (s("owner_kind"), s("owner_id"), s("kind").to_lowercase());
    if !matches!(owner_kind.as_str(), "contact" | "account") || owner_id.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "send owner_kind (contact or account) and owner_id" }));
    }
    if !KINDS.contains(&kind.as_str()) {
        return err(StatusCode::BAD_REQUEST, json!({ "error": format!("kind must be one of {}", KINDS.join(", ")) }));
    }
    let (mut handle, mut url) = (s("handle"), s("url"));
    // A Google News channel is its query; the server builds the RSS search URL.
    if kind == "news" {
        if handle.is_empty() {
            handle = s("query");
        }
        if url.is_empty() && !handle.is_empty() {
            url = super::crm_feeds::google_news_url(&handle);
        }
    }
    if handle.is_empty() && url.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "send a handle or a url" }));
    }
    let watch = body.get("watch").and_then(Value::as_bool).unwrap_or(false);
    if watch && url.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "a watched channel needs a url to check" }));
    }
    let how = match s("how").as_str() {
        "" => default_how(&kind).to_string(),
        h @ ("fetch" | "browser") => h.to_string(),
        _ => return err(StatusCode::BAD_REQUEST, json!({ "error": "how is fetch or browser" })),
    };
    let every = body.get("check_every_min").and_then(Value::as_i64).unwrap_or(360).clamp(15, 10_080);
    let how_stored = how.clone();
    let out: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let id = next_issue_id(conn, "CH")?;
            let now = now_secs();
            conn.execute(
                "INSERT INTO crm_channels (id,owner_kind,owner_id,kind,handle,url,watch,check_every_min,how,created,updated) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)",
                rusqlite::params![&id, &owner_kind, &owner_id, &kind, &handle, &url, watch as i64, every, &how, now],
            )?;
            *slot(&w) = Some(id.clone());
            Ok(WriteOutcome { applied: true, events: vec![ev(if owner_kind == "account" { "crm_account" } else { "crm_contact" }, &owner_id, MutationKind::Updated)] })
        })
        .await;
    match res {
        Ok(_) => (StatusCode::CREATED, Json(json!({ "id": slot(&out).take(), "ok": true, "how": how_stored }))).into_response(),
        Err(e) => internal(e),
    }
}

async fn patch_channel(State(state): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let mut sets: Vec<(&'static str, SqlValue)> = Vec::new();
    for f in ["handle", "url"] {
        if let Some(v) = body.get(f).and_then(Value::as_str) {
            sets.push((f, SqlValue::Text(v.trim().to_string())));
        }
    }
    if let Some(b) = body.get("watch").and_then(Value::as_bool) {
        sets.push(("watch", SqlValue::Integer(b as i64)));
    }
    if let Some(n) = body.get("check_every_min").and_then(Value::as_i64) {
        sets.push(("check_every_min", SqlValue::Integer(n.clamp(15, 10_080))));
    }
    if let Some(h) = body.get("how").and_then(Value::as_str) {
        if !matches!(h, "fetch" | "browser") {
            return err(StatusCode::BAD_REQUEST, json!({ "error": "how is fetch or browser" }));
        }
        sets.push(("how", SqlValue::Text(h.into())));
    }
    if sets.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "nothing to change" }));
    }
    let res = state
        .store
        .write_async(move |conn| {
            let mut params: Vec<SqlValue> = sets.iter().map(|(_, v)| v.clone()).collect();
            let set_sql: Vec<String> = sets.iter().enumerate().map(|(i, (f, _))| format!("{f}=?{}", i + 1)).collect();
            params.push(SqlValue::Integer(now_secs()));
            params.push(SqlValue::Text(id.clone()));
            let n = conn.execute(
                &format!("UPDATE crm_channels SET {}, updated=?{} WHERE id=?{} AND deleted IS NULL", set_sql.join(", "), params.len() - 1, params.len()),
                rusqlite::params_from_iter(params.iter()),
            )?;
            Ok(WriteOutcome { applied: n > 0, events: if n > 0 { vec![ev("crm_channel", &id, MutationKind::Updated)] } else { vec![] } })
        })
        .await;
    match res {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}

async fn delete_channel(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let res = state
        .store
        .write_async(move |conn| {
            let n = conn.execute("UPDATE crm_channels SET deleted=?1 WHERE id=?2 AND deleted IS NULL", rusqlite::params![now_secs(), &id])?;
            Ok(WriteOutcome { applied: n > 0, events: if n > 0 { vec![ev("crm_channel", &id, MutationKind::Deleted)] } else { vec![] } })
        })
        .await;
    match res {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}

/// Watched channels whose check is due, for the checker `how` (fetch or browser).
pub(crate) fn due_channels(conn: &rusqlite::Connection, how: &str, now: i64) -> rusqlite::Result<Vec<Value>> {
    query_rows_json(
        conn,
        "SELECT ch.id, ch.owner_kind, ch.owner_id, ch.kind, ch.handle, ch.url, ch.check_every_min, ch.last_checked_at, \
                COALESCE(c.name, a.name, '') AS owner_name FROM crm_channels ch \
         LEFT JOIN crm_contacts c ON ch.owner_kind='contact' AND c.id=ch.owner_id \
         LEFT JOIN crm_accounts a ON ch.owner_kind='account' AND a.id=ch.owner_id \
         WHERE ch.deleted IS NULL AND ch.watch=1 AND ch.url<>'' AND ch.how=?1 \
           AND (ch.last_checked_at IS NULL OR ch.last_checked_at + ch.check_every_min*60 <= ?2) \
         ORDER BY COALESCE(ch.last_checked_at, 0) LIMIT 50",
        &[&how as &dyn rusqlite::ToSql, &now],
    )
}

async fn channels_due(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let how = q.get("how").cloned().unwrap_or_else(|| "browser".into());
    let store = state.store.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> { Ok(due_channels(&*store.read()?, &how, now_secs())?) }).await;
    match joined {
        Ok(Ok(rows)) => Json(json!({ "due": rows, "measured": true, "n_considered": rows.len(),
            "next": "check each url, then POST /api/crm/channels/<id>/observed {items:[{title,url}]}" })).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e),
    }
}

/// One check of a channel: what it showed. Returns the event to emit when
/// something is new (never on the first check, which only records).
pub(crate) fn record_observation(conn: &rusqlite::Connection, id: &str, items: &[Value], error: &str, now: i64) -> rusqlite::Result<Option<Value>> {
    let row: Option<(String, String, String, String, String, String)> = conn
        .query_row(
            "SELECT ch.owner_kind, ch.owner_id, ch.kind, ch.url, ch.last_items, COALESCE(c.name, a.name, '') FROM crm_channels ch \
             LEFT JOIN crm_contacts c ON ch.owner_kind='contact' AND c.id=ch.owner_id \
             LEFT JOIN crm_accounts a ON ch.owner_kind='account' AND a.id=ch.owner_id \
             WHERE ch.id=?1 AND ch.deleted IS NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .ok();
    let Some((owner_kind, owner_id, kind, url, last, owner_name)) = row else { return Ok(None) };
    if !error.is_empty() {
        conn.execute("UPDATE crm_channels SET last_checked_at=?1, last_error=?2 WHERE id=?3", rusqlite::params![now, error, id])?;
        return Ok(None);
    }
    // An item is the same item by its guid (a feed's), else its link, else its text.
    let key = |v: &Value| -> String {
        v.get("guid").and_then(Value::as_str).filter(|g| !g.trim().is_empty())
            .or_else(|| v.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()))
            .or_else(|| v.get("title").and_then(Value::as_str))
            .unwrap_or("").trim().to_string()
    };
    let items: Vec<Value> = items.iter().filter(|v| !key(v).is_empty()).take(KEEP_ITEMS).cloned().collect();
    let prev: Vec<Value> = serde_json::from_str(&last).unwrap_or_default();
    let first = conn.query_row("SELECT last_checked_at IS NULL FROM crm_channels WHERE id=?1", [id], |r| r.get::<_, bool>(0))?;
    let seen: HashSet<String> = prev.iter().map(key).collect();
    let added: Vec<Value> = items.iter().filter(|v| !seen.contains(&key(v))).cloned().collect();
    let hash = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(Value::Array(items.clone()).to_string().as_bytes()))
    };
    conn.execute(
        "UPDATE crm_channels SET last_checked_at=?1, last_error='', last_hash=?2, last_items=?3, \
         last_changed_at=CASE WHEN ?4 THEN ?1 ELSE last_changed_at END WHERE id=?5",
        rusqlite::params![now, hash, Value::Array(items.clone()).to_string(), !first && !added.is_empty(), id],
    )?;
    if first || added.is_empty() {
        return Ok(None);
    }
    let summary: Vec<String> = added.iter().take(5).map(|v| v.get("title").and_then(Value::as_str).unwrap_or_else(|| v.get("url").and_then(Value::as_str).unwrap_or("")).chars().take(160).collect()).collect();
    // The person's (or company's) timeline shows it too.
    if owner_kind == "account" {
        conn.execute(
            "INSERT OR IGNORE INTO crm_account_activity (id,account_id,date,type,direction,subject,notes,message_id,source,created) VALUES (?1,?2,?3,'signal','in',?4,?5,?6,'crm-watch',?7)",
            rusqlite::params![ulid::Ulid::new().to_string(), &owner_id, chrono::Local::now().format("%Y-%m-%d").to_string(),
                format!("{kind}: {} new", added.len()), summary.join("\n"), format!("signal:{id}:{hash}"), now],
        )?;
    }
    if owner_kind == "contact" {
        conn.execute(
            "INSERT OR IGNORE INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction,subject,message_id) VALUES (?1,?2,?3,'signal',?4,?5,?5,'in',?6,?7)",
            rusqlite::params![ulid::Ulid::new().to_string(), &owner_id, chrono::Local::now().format("%Y-%m-%d").to_string(),
                summary.join("\n"), now, format!("{kind}: {} new", added.len()), format!("signal:{id}:{hash}")],
        )?;
    }
    Ok(Some(json!({
        "channel_id": id, "kind": kind, "owner_kind": owner_kind, "owner_id": owner_id, "owner_name": owner_name,
        "url": url, "added": added.iter().take(20).collect::<Vec<_>>(), "n_added": added.len(), "summary": summary.join(" | "),
    })))
}

async fn observed(State(state): State<AppState>, Path(id): Path<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let items: Vec<Value> = body.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    let error = body.get("error").and_then(Value::as_str).unwrap_or("").to_string();
    let by = source_of(&json!({}), &headers);
    let out: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let id2 = id.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let ev_data = record_observation(conn, &id2, &items, &error, now_secs())?;
            let changed = ev_data.is_some();
            *slot(&w) = ev_data;
            Ok(WriteOutcome { applied: true, events: if changed { vec![ev("crm_channel", &id2, MutationKind::Updated)] } else { vec![] } })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let ev_data = slot(&out).take();
    if let Some(mut d) = ev_data.clone() {
        d["checked_by"] = json!(by);
        emit(&state, "crm.channel.changed", d).await;
    }
    Json(json!({ "ok": true, "changed": ev_data.is_some(), "n_added": ev_data.as_ref().and_then(|d| d.get("n_added")).cloned().unwrap_or(json!(0)) })).into_response()
}

/// A crm.* event, emitted by the server as source `crm` so any worker's
/// subscription can match it.
pub(crate) async fn emit(state: &AppState, etype: &str, data: Value) {
    let idem = format!("{etype}:{}", ulid::Ulid::new());
    crate::api::session_verbs::emit_event_store(&state.store, "crm", etype, Some(data), Some(idem), "crm").await;
    tracing::info!(target: "amux::crm", etype, measured = true, n_considered = 1, verdict = "crm_event_emitted", "a CRM event was emitted");
}

// ---- touches -------------------------------------------------------------------------

async fn list_touches(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let store = state.store.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> {
        let conn = store.read()?;
        let mut sql = String::from(
            "SELECT t.*, COALESCE(c.name,'') AS contact_name, COALESCE(a.name, ca.name, c.company, '') AS account_name, \
             COALESCE(c.icp_grade, a.icp_grade, '') AS icp_grade, COALESCE(c.email,'') AS contact_email, \
             c.unsubscribed_at AS contact_unsubscribed_at, c.bounced_at AS contact_bounced_at, COALESCE(c.status,'') AS contact_status, COALESCE(c.email_check,'') AS contact_email_check FROM crm_touches t \
             LEFT JOIN crm_contacts c ON c.id=t.contact_id LEFT JOIN crm_accounts a ON a.id=t.account_id \
             LEFT JOIN crm_accounts ca ON ca.id=c.account_id WHERE t.deleted IS NULL",
        );
        let mut args: Vec<String> = Vec::new();
        for (k, col) in [("status", "t.status"), ("assignee", "t.assignee"), ("contact_id", "t.contact_id"), ("account_id", "t.account_id"), ("channel", "t.channel"), ("sequence", "t.sequence")] {
            if let Some(v) = q.get(k).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                args.push(v.to_string());
                sql.push_str(&format!(" AND {col}=?{}", args.len()));
            }
        }
        if q.get("open").map(String::as_str) == Some("1") {
            sql.push_str(" AND t.status IN ('planned','drafted','approved')");
        }
        sql.push_str(" ORDER BY CASE t.status WHEN 'drafted' THEN 0 WHEN 'approved' THEN 1 WHEN 'planned' THEN 2 ELSE 3 END, CASE WHEN t.due_date='' THEN '9999' ELSE t.due_date END, t.created");
        // A cap only when asked: the person and company views want every touch.
        if let Some(n) = q.get("limit").and_then(|v| v.parse::<i64>().ok()).filter(|n| *n > 0) {
            sql.push_str(&format!(" LIMIT {}", n.min(2000)));
        }
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a as &dyn rusqlite::ToSql).collect();
        let mut rows = query_rows_json(&conn, &sql, &refs)?;
        // A touch planned from a person's own copy shows the later steps an
        // approval of it approves with it (crm_outbound::approve_copy), so the
        // owner reads every email before one click sends the sequence.
        for t in rows.iter_mut().filter(|t| matches!(t["status"].as_str(), Some("planned" | "drafted"))) {
            let (seq, contact, step) = (t["sequence"].as_str().unwrap_or(""), t["contact_id"].as_str().unwrap_or(""), t["step"].as_i64().unwrap_or(0));
            let (seq, contact) = (seq.to_string(), contact.to_string());
            if let Some(later) = later_copy(&conn, &seq, &contact, step) {
                t["later_copy"] = later;
            }
            let (id, due) = (t["id"].as_str().unwrap_or("").to_string(), t["due_date"].as_str().unwrap_or("").to_string());
            match super::crm_seq_approval::coverage(&conn, &id, &seq, &contact, &due) {
                Some(Ok(c)) => t["covered_by"] = c,
                Some(Err(why)) => t["awaiting"] = json!(why),
                None => {}
            }
        }
        Ok(rows)
    })
    .await;
    match joined {
        Ok(Ok(rows)) => Json(Value::Array(rows)).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e),
    }
}

async fn create_touch(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let s = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (contact, account, channel, action) = (s("contact_id"), s("account_id"), s("channel").to_lowercase(), s("action").to_lowercase());
    if contact.is_empty() && account.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "send contact_id or account_id" }));
    }
    if !KINDS.contains(&channel.as_str()) || !ACTIONS.contains(&action.as_str()) {
        return err(StatusCode::BAD_REQUEST, json!({ "error": format!("channel is one of {}; action one of {}", KINDS.join(", "), ACTIONS.join(", ")) }));
    }
    let source = source_of(&body, &headers);
    // A worker that makes a touch is its assignee unless it names another.
    let assignee = { let a = s("assignee"); if a.is_empty() { source.strip_prefix("worker:").unwrap_or("").to_string() } else { a } };
    let (text, target, due, sequence) = (s("body"), s("target_url"), s("due_date"), s("sequence"));
    let step = body.get("step").and_then(Value::as_i64).unwrap_or(0);
    let status = if text.is_empty() { "planned" } else { "drafted" };
    let force = body.get("force").and_then(Value::as_bool) == Some(true);
    // The voice (api/crm_voice.rs): a text is checked when it is written.
    let voice_check = if text.is_empty() { None } else {
        let mut c = super::crm_voice::check_touch(&state, &s("voice"), &channel, &action, step.max(1), &text).await;
        c["slop"] = json!(body.get("slop").and_then(Value::as_bool) == Some(true));
        if let Some(r) = super::crm_voice::refusal(&mut c, super::standing_approvals::is_owner_request(&headers), &s("voice_override"), "new") {
            return r;
        }
        Some(c.to_string())
    };
    let out: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let refused: Arc<Mutex<Option<super::crm_outbound::Refusal>>> = Arc::new(Mutex::new(None));
    let wr = refused.clone();
    let res = state
        .store
        .write_async(move |conn| {
            // Effective and safe outbound (api/crm_outbound.rs): nobody who
            // opted out, no second open touch on a channel, no pile-up.
            if let Some(g) = super::crm_outbound::guard(conn, &contact, &channel, &action, &sequence, force) {
                *slot(&wr) = Some(g);
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            // A comment with no post named comments on the newest one a check
            // recorded on that channel (row 12), and is refused when there is none.
            let target = if action == "comment" && target.is_empty() {
                let (kind, owner) = if contact.is_empty() { ("account", &account) } else { ("contact", &contact) };
                match super::crm_outbound::comment_target(conn, kind, owner, &channel) {
                    Some(u) => u,
                    None => {
                        *slot(&wr) = Some(super::crm_outbound::no_comment_target(&channel));
                        return Ok(WriteOutcome { applied: false, events: vec![] });
                    }
                }
            } else {
                target.clone()
            };
            let id = next_issue_id(conn, "TCH")?;
            let text = super::analytics::links::tag_touch(conn, &text, &id, &contact, (&channel, &action), &sequence, step);
            let now = now_secs();
            conn.execute(
                "INSERT INTO crm_touches (id,contact_id,account_id,channel,action,body,target_url,due_date,assignee,status,sequence,step,source,created,updated,voice_check) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?14,?15)",
                rusqlite::params![&id, &contact, &account, &channel, &action, &text, &target, &due, &assignee, status,
                    &sequence, step, &source, now, &voice_check],
            )?;
            *slot(&w) = Some(id.clone());
            let owner = if contact.is_empty() { ("crm_account", account.clone()) } else { ("crm_contact", contact.clone()) };
            Ok(WriteOutcome { applied: true, events: vec![ev("crm_touch", &id, MutationKind::Created), ev(owner.0, &owner.1, MutationKind::Updated)] })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    if let Some((verdict, why, existing)) = slot(&refused).take() {
        tracing::info!(target: "amux::crm", existing = %existing, measured = true, n_considered = 1, verdict, "an outward touch was refused: {why}");
        return err(StatusCode::CONFLICT, json!({ "error": why, "code": verdict, "existing": existing }));
    }
    (StatusCode::CREATED, Json(json!({ "id": slot(&out).take(), "ok": true, "status": status }))).into_response()
}

/// The touch as a JSON row with the person's and company's names.
pub(crate) fn touch_row(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    Ok(query_rows_json(conn,
        "SELECT t.*, COALESCE(c.name,'') AS contact_name, COALESCE(a.name,'') AS account_name FROM crm_touches t \
         LEFT JOIN crm_contacts c ON c.id=t.contact_id LEFT JOIN crm_accounts a ON a.id=t.account_id WHERE t.id=?1 AND t.deleted IS NULL",
        &[&id as &dyn rusqlite::ToSql])?.into_iter().next())
}

async fn patch_touch(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    patch_touch_impl(state, headers, id, body, true).await
}

/// `sync` false: a batch decision (crm_approvals::decide) syncs its card once,
/// itself, so the card is closed as the owner's decision rather than as the
/// CRM tab's by the last draft's own sync (land review F1, 2026-12-01).
async fn patch_touch_impl(state: AppState, headers: HeaderMap, id: String, body: Value, sync: bool) -> Response {
    let mut sets: Vec<(&'static str, SqlValue)> = Vec::new();
    let owner = super::standing_approvals::is_owner_request(&headers);
    // OWNER FEEDBACK NEEDS PROOF (gtm-engine, 12-10, TCH-1074): a worker's curl
    // with no X-Amux-Session passes is_owner_request on a loopback server in
    // report mode, so its own rewrite was sent back to it as "the owner edited
    // your touch" and kept as an owner_edit voice example. An edit teaches as
    // the owner's only when it carries the owner's credential or proof.
    let owner_proven = owner
        && (super::auth::has_owner_token(&state, &headers, &axum::http::Uri::from_static("/"))
            || matches!(super::human_proof::proven(&headers), Some(super::human_proof::Proven::Owner)));
    // A signed-in teammate's edit is told to the worker too; only the owner's
    // is kept as an example of the owner's voice.
    let person_proven = owner_proven || matches!(super::human_proof::proven(&headers), Some(super::human_proof::Proven::Member(_)));
    if owner && !person_proven && body.get("body").is_some() {
        tracing::warn!(target: "amux::crm", touch = %id, measured = true, n_considered = 1, verdict = "crm_owner_edit_unproven_not_learned",
            "a touch edit with no worker header and no owner proof is saved but not taken as the owner's feedback or voice example");
    }
    // A new text is checked against the voice before it is stored; the
    // owner's edit of a draft is kept as an example of the voice.
    let new_text = body.get("body").and_then(Value::as_str).filter(|b| !b.trim().is_empty()).map(str::to_string);
    let mut voice_id = String::new();
    if let Some(text) = &new_text {
        let store = state.store.clone();
        let tid = id.clone();
        let cur = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(String, String, i64, String)>> {
            Ok(store.read()?.query_row(
                "SELECT channel, action, step, COALESCE(json_extract(voice_check,'$.voice'),'') FROM crm_touches WHERE id=?1 AND deleted IS NULL",
                [&tid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).ok())
        }).await;
        if let Ok(Ok(Some((ch, ac, step, vid)))) = cur {
            let hint = body.get("voice").and_then(Value::as_str).unwrap_or(&vid).to_string();
            let mut c = super::crm_voice::check_touch(&state, &hint, &ch, &ac, step.max(1), text).await;
            c["slop"] = json!(body.get("slop").and_then(Value::as_bool) == Some(true));
            let why = body.get("voice_override").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if let Some(r) = super::crm_voice::refusal(&mut c, owner, &why, &id) {
                return r;
            }
            voice_id = c["voice"].as_str().unwrap_or("").to_string();
            c["by"] = json!(if owner { "owner" } else { "worker" });
            sets.push(("voice_check", SqlValue::Text(c.to_string())));
        }
    }
    // `result` carries why the owner declined a draft (Skip with a note), which its worker reads.
    for f in ["body", "due_date", "assignee", "target_url", "sequence", "result"] {
        if let Some(v) = body.get(f).and_then(Value::as_str) {
            sets.push((f, SqlValue::Text(v.to_string())));
        }
    }
    if let Some(st) = body.get("status").and_then(Value::as_str) {
        // Approval has its own route, owner only; done has its own too.
        if !matches!(st, "planned" | "drafted" | "skipped") || !STATUSES.contains(&st) {
            return err(StatusCode::BAD_REQUEST, json!({ "error": "status here is planned, drafted or skipped; approve and done have their own routes" }));
        }
        sets.push(("status", SqlValue::Text(st.into())));
    } else if body.get("body").and_then(Value::as_str).is_some_and(|b| !b.trim().is_empty()) {
        // A draft written to a planned touch makes it a draft; an approved one
        // whose text changes goes back for approval.
        sets.push(("status", SqlValue::Text("drafted".into())));
    }
    if sets.is_empty() {
        // Name what a touch takes (gtm-engine, 12-09, TCH-1074): it sent
        // "text" and "subject", got "nothing to change" twice, and had to guess
        // that the words go in "body" with an email's Subject on its first line.
        let sent: Vec<&str> = body.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
        tracing::info!(target: "amux::crm", touch = %id, sent = ?sent, measured = true, n_considered = 1,
            verdict = "crm_touch_patch_no_known_field", "a touch PATCH named no field it accepts");
        return err(StatusCode::BAD_REQUEST, json!({
            "error": "nothing to change",
            "code": "crm_touch_patch_no_known_field",
            "accepted": ["body", "due_date", "assignee", "target_url", "sequence", "result", "status"],
            "hint": "the words go in \"body\"; an email's first line is \"Subject: ...\"",
            "sent": sent,
        }));
    }
    let skipping = body.get("status").and_then(Value::as_str) == Some("skipped");
    let why = body.get("result").and_then(Value::as_str).map(str::to_string);
    let by = super::email::hdr_worker(&headers).unwrap_or_else(|| super::attribution::decider(&headers));
    let (who, trace) = (super::attribution::current(), super::trace::current());
    let res = state
        .store
        .write_async(move |conn| {
            if let (true, Some(after)) = (person_proven, &new_text) {
                let prev: Option<(String, String, String, i64, String)> = conn
                    .query_row("SELECT body, status, channel, action, step, assignee FROM crm_touches WHERE id=?1 AND deleted IS NULL", [&id],
                        |r| Ok((r.get(0)?, r.get(1)?, format!("{}/{}", r.get::<_, String>(2)?, r.get::<_, String>(3)?), r.get(4)?, r.get(5)?))).ok();
                if let Some((before, _, key, step, assignee)) = prev.filter(|p| matches!(p.1.as_str(), "drafted" | "approved") && !p.0.trim().is_empty()) {
                    let (ch, ac) = key.split_once('/').unwrap_or((&key, ""));
                    if owner_proven {
                        super::crm_voice::keep_example(conn, &voice_id, &super::crm_voice::key_of(ch, ac, step.max(1)), "owner_edit", &before, after, &id)?;
                    }
                    // The worker that drafted it hears the change too, not only the voice's examples.
                    super::edit_feedback::note(&assignee, &format!("CRM touch ({ch} {ac})"), &id, &before, after);
                }
            }
            let was: Option<String> = conn.query_row("SELECT body FROM crm_touches WHERE id=?1", [&id], |r| r.get(0)).ok();
            // New words get tracked links as they are saved, so an approval reads what goes out.
            let mut sets = sets;
            if let Some((_, SqlValue::Text(b))) = sets.iter_mut().find(|(f, _)| *f == "body") {
                let of = conn.query_row("SELECT contact_id, channel, action, sequence, step FROM crm_touches WHERE id=?1", [&id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?)));
                if let Ok((contact, ch, ac, seq, step)) = of {
                    *b = super::analytics::links::tag_touch(conn, b, &id, &contact, (&ch, &ac), &seq, step);
                }
            }
            let mut params: Vec<SqlValue> = sets.iter().map(|(_, v)| v.clone()).collect();
            let set_sql: Vec<String> = sets.iter().enumerate().map(|(i, (f, _))| format!("{f}=?{}", i + 1)).collect();
            params.push(SqlValue::Integer(now_secs()));
            params.push(SqlValue::Text(id.clone()));
            let n = conn.execute(
                &format!("UPDATE crm_touches SET {}, updated=?{} WHERE id=?{} AND deleted IS NULL AND status NOT IN ('done','failed')",
                    set_sql.join(", "), params.len() - 1, params.len()),
                rusqlite::params_from_iter(params.iter()),
            )?;
            // A first draft is the request itself; only a change to one is an edit.
            let edited = new_text.as_ref().zip(was.as_ref()).is_some_and(|(a, b)| !b.trim().is_empty() && a.trim() != b.trim());
            if n > 0 && edited {
                super::attribution::note_in(conn, who.as_ref(), trace.as_ref(), "crm", &id, "edited", &by, None);
            }
            if n > 0 && skipping {
                super::attribution::note_in(conn, who.as_ref(), trace.as_ref(), "crm", &id, "rejected", &by, why.as_deref());
            }
            // A skipped sequence touch whose person cannot be reached frees them
            // to be enrolled again (amux-gtm, 2026-11-28).
            if n > 0 && skipping {
                super::crm_outbound::skip_touch(conn, &id)?;
            }
            Ok(WriteOutcome { applied: n > 0, events: if n > 0 { vec![ev("crm_touch", &id, MutationKind::Updated)] } else { vec![] } })
        })
        .await;
    match res {
        Ok(_) => {
            if sync {
                super::crm_approvals::sync(&state).await;
            }
            super::edit_feedback::deliver(&state).await;
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => internal(e),
    }
}

/// Approve one touch as the approve route does (crm_approvals.rs, a batch card).
pub(crate) async fn approve_one(state: &AppState, headers: &HeaderMap, id: &str) -> Result<(), String> {
    let uri: axum::http::Uri = format!("/api/crm/touches/{id}/approve").parse().map_err(|e| format!("{e}"))?;
    answer(approve_touch_impl(state.clone(), uri, headers.clone(), id.to_string(), false, None).await).await
}

/// Decline one draft with a note its worker reads, as Skip with a note does.
pub(crate) async fn decline_one(state: &AppState, headers: &HeaderMap, id: &str, note: &str) -> Result<(), String> {
    answer(patch_touch_impl(state.clone(), headers.clone(), id.to_string(), json!({ "status": "skipped", "result": note }), false).await).await
}

async fn answer(r: Response) -> Result<(), String> {
    if r.status().is_success() {
        return Ok(());
    }
    let code = r.status();
    let b = axum::body::to_bytes(r.into_body(), 64 * 1024).await.unwrap_or_default();
    let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
    Err(v["error"].as_str().map(String::from).unwrap_or_else(|| code.to_string()))
}

/// Approve one planned or drafted touch: its campaign is not paused, a cold
/// email gets its inbox from the pool (and has a subject or a thread), and
/// the person may still be reached. Ok(rows changed) or the refusal. Shared by
/// the owner's approve and a step planned from copy the owner already approved.
pub(crate) fn approve_in(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Result<usize, super::crm_outbound::Refusal>> {
    approve_in_as(conn, id, "owner")
}

/// [`approve_in`] recorded as approved by `by`: "owner", or
/// "sequence:<SEQ-id>@<version>" when the owner's approval of the sequence
/// covers it (api/crm_seq_approval.rs). The same checks either way.
pub(crate) fn approve_in_as(conn: &rusqlite::Connection, id: &str, by: &str) -> rusqlite::Result<Result<usize, super::crm_outbound::Refusal>> {
    // A paused or finished campaign holds its touches until it is active again.
    if let Some(why) = super::crm_campaigns::hold_refusal(conn, id) {
        return Ok(Err(("crm_campaign_paused", why, String::new())));
    }
    // So does a paused sequence (the owner's kill switch).
    if let Some(why) = super::crm_seq_approval::paused_hold(conn, id) {
        return Ok(Err(("crm_sequence_paused", why, String::new())));
    }
    // A cold email in a campaign with mailboxes goes out from the
    // ready inbox with the fewest sends today (crm_mailboxes.rs).
    match super::crm_mailboxes::pick(conn, id) {
        Ok(Some(m)) => {
            // The CRM sends this one itself (runtime_jobs/crm_sender.rs),
            // exactly as approved, so its subject has to be in it: a
            // first email starts with a `Subject:` line; a follow-up
            // without one goes in the same thread as "Re:".
            conn.execute("UPDATE crm_touches SET mailbox=?2 WHERE id=?1", rusqlite::params![id, &m])?;
            if let Some(why) = super::crm_mailboxes::subject_refusal(conn, id) {
                conn.execute("UPDATE crm_touches SET mailbox='' WHERE id=?1", [id])?;
                return Ok(Err(("crm_email_no_subject", why, String::new())));
            }
        }
        Ok(None) => {}
        Err(why) => {
            return Ok(Err(("crm_mailbox_cap", why, String::new())));
        }
    }
    // The person may have opted out since the draft was written.
    let who: Option<(String, String, String)> = conn
        .query_row("SELECT contact_id, channel, action FROM crm_touches WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok();
    if let Some((c, ch, ac)) = who {
        if let Some(g) = super::crm_outbound::guard(conn, &c, &ch, &ac, "", true) {
            return Ok(Err(g));
        }
        // A LinkedIn connect or DM needs the person's profile (AF-1701,
        // gtm-engine 12-08): TCH-845 was approved and dispatched with no
        // target and no LinkedIn on the contact, and guessing by name risks an
        // irreversible connect to the wrong person. Fill the target from the
        // contact; with none anywhere, refuse so the assignee never gets it.
        if ch == "linkedin" && matches!(ac.as_str(), "connect" | "dm") {
            let target: String = conn.query_row("SELECT COALESCE(target_url,'') FROM crm_touches WHERE id=?1", [id], |r| r.get(0)).unwrap_or_default();
            if target.trim().is_empty() {
                match super::crm_outbound::linkedin_url(conn, &c) {
                    Some(u) => {
                        conn.execute("UPDATE crm_touches SET target_url=?2 WHERE id=?1", rusqlite::params![id, &u])?;
                    }
                    None => {
                        tracing::info!(target: "amux::crm", touch = %id, contact = %c, measured = true, n_considered = 1,
                            verdict = "crm_touch_no_target", "a LinkedIn touch with no profile URL was not approved");
                        return Ok(Err(("crm_touch_no_target",
                            "this LinkedIn touch has no profile to go to: add the person's LinkedIn URL to their record, then approve".into(),
                            String::new())));
                    }
                }
            }
        }
    }
    let n = conn.execute(
        "UPDATE crm_touches SET status='approved', approved_by=?3, approved_at=?1, updated=?1 WHERE id=?2 AND deleted IS NULL AND status IN ('planned','drafted')",
        rusqlite::params![now_secs(), id, by],
    )?;
    // A message on a chat channel is the CRM's to send, not its worker's.
    if n > 0 {
        conn.execute(
            &format!("UPDATE crm_touches SET send_via=channel WHERE id=?1 AND channel IN ({})", SERVER_SENT.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(",")),
            [id],
        )?;
    }
    Ok(Ok(n))
}

async fn approve_touch(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap, Path(id): Path<String>, body: axum::body::Bytes) -> Response {
    // `from`: the address the owner picked for a one-off email.
    let from = serde_json::from_slice::<Value>(&body).ok()
        .and_then(|b| b["from"].as_str().map(|f| f.trim().to_lowercase())).filter(|f| !f.is_empty());
    approve_touch_impl(state, uri, headers, id, true, from).await
}

async fn approve_touch_impl(state: AppState, uri: axum::http::Uri, headers: HeaderMap, id: String, sync: bool, from: Option<String>) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "crm_touch_approve_refused", "approve an outreach touch") {
        return *r;
    }
    // An email that would go to an unchecked address is checked first (plan
    // section 15); the guard below refuses it when the check failed.
    let unchecked: Option<String> = {
        let store = state.store.clone();
        let tid = id.clone();
        tokio::task::spawn_blocking(move || -> Option<String> {
            store.read().ok()?.query_row(
                "SELECT t.contact_id FROM crm_touches t JOIN crm_contacts c ON c.id=t.contact_id WHERE t.id=?1 AND t.channel='email' AND c.email_check=''",
                [&tid], |r| r.get(0)).ok()
        }).await.ok().flatten()
    };
    if let Some(c) = unchecked {
        super::crm_close::check_and_store(&state, &c).await;
    }
    let by = super::attribution::decider(&headers);
    let (who, trace) = (super::attribution::current(), super::trace::current());
    let out: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let refused: Arc<Mutex<Option<super::crm_outbound::Refusal>>> = Arc::new(Mutex::new(None));
    let wr = refused.clone();
    let res = state
        .store
        .write_async(move |conn| {
            if let Some(f) = &from {
                if let Err((code, why)) = super::crm_mailboxes::choose_one_off(conn, &id, f)? {
                    *slot(&wr) = Some((code, why, String::new()));
                    return Ok(WriteOutcome { applied: false, events: vec![] });
                }
            }
            let n = match approve_in_as(conn, &id, &by)? {
                Ok(n) => n,
                Err(r) => {
                    if from.is_some() {
                        conn.execute("UPDATE crm_touches SET mailbox='' WHERE id=?1 AND status IN ('planned','drafted')", [&id])?;
                    }
                    *slot(&wr) = Some(r);
                    return Ok(WriteOutcome { applied: false, events: vec![] });
                }
            };
            // The rest of this person's own copy is approved with it, as written
            // (an Instantly campaign's one activation; crm_outbound::plan_step_due).
            let later = if n > 0 { super::crm_outbound::approve_copy(conn, &id)? } else { 0 };
            if n > 0 {
                super::attribution::note_in(conn, who.as_ref(), trace.as_ref(), "crm", &id, "approved", &by, None);
            }
            *slot(&w) = if n > 0 { touch_row(conn, &id)?.map(|mut t| { t["later_steps_approved"] = json!(later); t }) } else { None };
            // What the owner approves is the voice too.
            if let Some(t) = slot(&w).as_ref() {
                let s = |k: &str| t[k].as_str().unwrap_or("").to_string();
                let vid = serde_json::from_str::<Value>(&s("voice_check")).ok()
                    .and_then(|v| v["voice"].as_str().map(String::from))
                    .or_else(|| super::crm_voice::voice_for(conn, "").map(|v| v.0)).unwrap_or_default();
                let key = super::crm_voice::key_of(&s("channel"), &s("action"), t["step"].as_i64().unwrap_or(1).max(1));
                super::crm_voice::keep_example(conn, &vid, &key, "approved", "", &s("body"), &id)?;
            }
            Ok(WriteOutcome { applied: n > 0, events: if n > 0 { vec![ev("crm_touch", &id, MutationKind::Updated)] } else { vec![] } })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    if let Some((verdict, why, _)) = slot(&refused).take() {
        tracing::info!(target: "amux::crm", measured = true, n_considered = 1, verdict, "an approval was refused: {why}");
        return err(StatusCode::CONFLICT, json!({ "error": why, "code": verdict }));
    }
    let row = slot(&out).take();
    match row {
        Some(t) => {
            emit(&state, "crm.touch.approved", t.clone()).await;
            if sync {
                super::crm_approvals::sync(&state).await;
            }
            Json(json!({ "ok": true, "touch": t })).into_response()
        }
        None => err(StatusCode::CONFLICT, json!({ "error": "no planned or drafted touch with that id", "code": "not_approvable" })),
    }
}

/// A LinkedIn connection request was accepted (plan: the accept rate is the
/// first check of a list; "under 1 in 5 accepting ur request means the list is
/// wrong"). The worker that checks the profile records it; a LinkedIn message
/// from the person records it too (see [`mark_accepted`]). Emits crm.touch.accepted.
/// The touch after an accept, whether this call was the first to record it,
/// and the sequence step it planned (a step that waited for the accept); or why not.
type AcceptOutcome = Result<(Value, bool, Option<String>), &'static str>;

async fn accepted_touch(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let out: Arc<Mutex<Option<AcceptOutcome>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let row: Option<(String, String)> = conn.query_row("SELECT action, status FROM crm_touches WHERE id=?1 AND deleted IS NULL", [&id], |r| Ok((r.get(0)?, r.get(1)?))).ok();
            match row {
                None => { *slot(&w) = Some(Err("not_found")); return Ok(WriteOutcome { applied: false, events: vec![] }); }
                Some((a, st)) if a != "connect" || st != "done" => { *slot(&w) = Some(Err("not_a_sent_connect")); return Ok(WriteOutcome { applied: false, events: vec![] }); }
                _ => {}
            }
            let n = conn.execute("UPDATE crm_touches SET accepted_at=?2, updated=?2 WHERE id=?1 AND accepted_at IS NULL", rusqlite::params![&id, now_secs()])?;
            let planned = if n > 0 { super::crm_outbound::on_accepted(conn, &id)? } else { None };
            let mut events = if n > 0 { vec![ev("crm_touch", &id, MutationKind::Updated)] } else { vec![] };
            if let Some(p) = &planned {
                events.push(ev("crm_touch", p, MutationKind::Created));
            }
            // Only the first record is news: a repeat reads back the same touch and emits nothing.
            *slot(&w) = Some(Ok((touch_row(conn, &id)?.unwrap_or(Value::Null), n > 0, planned)));
            Ok(WriteOutcome { applied: n > 0, events })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let taken = slot(&out).take();
    match taken {
        Some(Ok((t, false, _))) => Json(json!({ "ok": true, "already": true, "touch": t })).into_response(),
        Some(Ok((t, true, planned))) => {
            emit(&state, "crm.touch.accepted", json!({ "id": t["id"], "contact_id": t["contact_id"], "contact_name": t["contact_name"], "channel": t["channel"], "by": "worker", "planned": planned })).await;
            super::crm_close::emit_funnel_changed(&state, "accepted", t["contact_id"].as_str().unwrap_or("")).await;
            Json(json!({ "ok": true, "touch": t, "planned": planned })).into_response()
        }
        Some(Err("not_found")) => err(StatusCode::NOT_FOUND, json!({ "error": "no touch with that id", "code": "not_found" })),
        _ => err(StatusCode::CONFLICT, json!({ "error": "only a sent LinkedIn connect can be accepted: record the connect done first", "code": "crm_touch_not_a_sent_connect" })),
    }
}

/// DELETE /touches/{id}/accepted: the accept was recorded by mistake. It is
/// cleared, and the unsent step it planned is removed, so a real accept plans
/// it again. Recording an accept approves a DM, and there was no way back: on
/// 2026-12-16 a hidden "1st" on a profile was read as an accept, and the DM
/// thanking her for connecting was approved and due (TCH-1012).
async fn unaccept_touch(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let by = headers.get("x-amux-session").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    type Undone = Result<(Value, Vec<String>), &'static str>;
    let out: Arc<Mutex<Option<Undone>>> = Arc::new(Mutex::new(None));
    let (w, touch) = (out.clone(), id.clone());
    let res = state
        .store
        .write_async(move |conn| {
            let (done, events) = match super::crm_outbound::undo_accept(conn, &id)? {
                Err(why) => (Err(why), vec![]),
                Ok(removed) => {
                    let mut events = vec![ev("crm_touch", &id, MutationKind::Updated)];
                    events.extend(removed.iter().map(|t| ev("crm_touch", t, MutationKind::Deleted)));
                    (Ok((touch_row(conn, &id)?.unwrap_or(Value::Null), removed)), events)
                }
            };
            let applied = done.is_ok();
            *slot(&w) = Some(done);
            Ok(WriteOutcome { applied, events })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let taken = slot(&out).take();
    match taken {
        Some(Ok((t, removed))) => {
            tracing::warn!(target: "amux::crm", touch = %touch, by = %by, removed = ?removed, measured = true, n_considered = 1,
                verdict = "crm_accept_undone", "an accept recorded by mistake was cleared; the unsent step it planned is removed");
            super::crm_approvals::sync(&state).await;
            super::crm_close::emit_funnel_changed(&state, "accepted", t["contact_id"].as_str().unwrap_or("")).await;
            Json(json!({ "ok": true, "touch": t, "removed": removed })).into_response()
        }
        Some(Err("not_found")) => err(StatusCode::NOT_FOUND, json!({ "error": "no touch with that id", "code": "not_found" })),
        Some(Err("step_sent")) => err(StatusCode::CONFLICT, json!({ "error": "the message planned by this accept was already sent, so the accept stays on record", "code": "crm_accept_step_sent" })),
        _ => err(StatusCode::CONFLICT, json!({ "error": "no accept is recorded on this touch", "code": "crm_touch_not_accepted" })),
    }
}

/// A message from the person means they are connected: their sent connects
/// read accepted, and a sequence step waiting for one is planned (the reply
/// may then stop that sequence, as any reply does). Returns the touches it
/// planned, so the caller can announce them.
pub(crate) fn mark_accepted(conn: &rusqlite::Connection, contact: &str) -> rusqlite::Result<Vec<String>> {
    let ids: Vec<String> = conn
        .prepare("SELECT id FROM crm_touches WHERE contact_id=?1 AND action='connect' AND status='done' AND accepted_at IS NULL AND deleted IS NULL")?
        .query_map([contact], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    conn.execute(
        "UPDATE crm_touches SET accepted_at=?2 WHERE contact_id=?1 AND action='connect' AND status='done' AND accepted_at IS NULL AND deleted IS NULL",
        rusqlite::params![contact, now_secs()],
    )?;
    let mut planned = vec![];
    for id in &ids {
        planned.extend(super::crm_outbound::on_accepted(conn, id)?);
    }
    Ok(planned)
}

/// Mark a touch done (or failed): its activity line, and its sequence's next
/// step planned. Err("not_found") or Err("not_approved") (an outward touch the
/// owner has not approved). Shared by `/done` and the CRM's own sender
/// (runtime_jobs/crm_sender.rs), so a send the server makes reads exactly like
/// one a worker reports.
pub(crate) fn record_done(conn: &rusqlite::Connection, id: &str, failed: bool, result: &str, url: &str) -> rusqlite::Result<Result<Value, &'static str>> {
    let cur: Option<(String, String, String, String, String)> = conn.query_row(
        "SELECT status, action, channel, contact_id, body FROM crm_touches WHERE id=?1 AND deleted IS NULL", [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).ok();
    let Some((status, action, channel, contact, text)) = cur else { return Ok(Err("not_found")) };
    // Reaching someone outside needs the owner's approval first; a note
    // or a follow is the worker's own business.
    if !failed && super::crm_outbound::outward(&action) && status != "approved" {
        return Ok(Err("not_approved"));
    }
    let now = now_secs();
    conn.execute(
        "UPDATE crm_touches SET status=?1, done_at=?2, result=?3, result_url=?4, updated=?2 WHERE id=?5",
        rusqlite::params![if failed { "failed" } else { "done" }, now, result, url, id],
    )?;
    if !failed && !contact.is_empty() {
        conn.execute(
            "INSERT OR IGNORE INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction,subject,message_id) VALUES (?1,?2,?3,?4,?5,?6,?6,'out',?7,?8)",
            rusqlite::params![ulid::Ulid::new().to_string(), &contact, chrono::Local::now().format("%Y-%m-%d").to_string(),
                if channel == "email" { "email" } else { "dm" }, if result.is_empty() { text.clone() } else { format!("{text}\n\n{result}") },
                now, format!("{channel} {action}"), format!("touch:{id}")],
        )?;
    }
    // Its sequence's next step is planned now, due its days later.
    let next = if failed { None } else { super::crm_outbound::advance(conn, id)? };
    let mut row = touch_row(conn, id)?.unwrap_or(json!({ "id": id }));
    row["next_touch"] = json!(next);
    Ok(Ok(row))
}

async fn done_touch(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let failed = body.get("failed").and_then(Value::as_bool).unwrap_or(false);
    let result = body.get("result").and_then(Value::as_str).unwrap_or("").to_string();
    let url = body.get("result_url").and_then(Value::as_str).unwrap_or("").to_string();
    let by = source_of(&json!({}), &headers);
    let out: Arc<Mutex<Option<Result<Value, &'static str>>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let r = record_done(conn, &id, failed, &result, &url)?;
            let applied = r.is_ok();
            let events = match &r {
                Ok(t) => {
                    let (contact, account) = (t["contact_id"].as_str().unwrap_or("").to_string(), t["account_id"].as_str().unwrap_or("").to_string());
                    // The touch's owner refreshes: the person, or the company for a company touch.
                    let owner = if contact.is_empty() { ev("crm_account", &account, MutationKind::Updated) } else { ev("crm_contact", &contact, MutationKind::Updated) };
                    vec![ev("crm_touch", &id, MutationKind::Updated), owner]
                }
                Err(_) => vec![],
            };
            *slot(&w) = Some(r);
            Ok(WriteOutcome { applied, events })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let taken = slot(&out).take();
    match taken {
        Some(Ok(mut t)) => {
            t["done_by"] = json!(by);
            emit(&state, "crm.touch.done", t.clone()).await;
            Json(json!({ "ok": true, "touch": t })).into_response()
        }
        Some(Err("not_approved")) => {
            tracing::warn!(target: "amux::crm", measured = true, n_considered = 1, verdict = "crm_touch_done_unapproved", "a worker marked an outward touch done before the owner approved it");
            err(StatusCode::CONFLICT, json!({ "error": "this touch reaches someone outside and the owner has not approved it", "code": "not_approved",
                "next": "draft it (PATCH body), the owner approves it in the CRM tab, then do it; a crm.touch.approved event says when" }))
        }
        _ => err(StatusCode::NOT_FOUND, json!({ "error": "not found" })),
    }
}

// ---- watch and capture (runtime job crm-watch) ---------------------------------------------

/// The visible text of an HTML page, one meaningful line per item.
pub(crate) fn page_items(html: &str) -> Vec<Value> {
    let mut s = String::with_capacity(html.len());
    // ASCII lowering keeps every byte offset, so `lower[i..]` and `html[i..]`
    // stay aligned on any text (Unicode lowering changes lengths: 'İ' is 2
    // bytes, its lowercase 3).
    let lower = html.to_ascii_lowercase();
    let mut i = 0;
    let bytes = html.as_bytes();
    while i < bytes.len() {
        if lower[i..].starts_with("<script") || lower[i..].starts_with("<style") || lower[i..].starts_with("<noscript") {
            let close = if lower[i..].starts_with("<script") { "</script>" } else if lower[i..].starts_with("<style") { "</style>" } else { "</noscript>" };
            i = lower[i..].find(close).map(|j| i + j + close.len()).unwrap_or(bytes.len());
            continue;
        }
        if bytes[i] == b'<' {
            let end = html[i..].find('>').map(|j| i + j + 1).unwrap_or(bytes.len());
            let tag = &lower[i..end];
            if ["<br", "<p", "</p", "<div", "</div", "<li", "<h1", "<h2", "<h3", "<h4", "<tr", "<a ", "</a", "<td", "<section", "<article"].iter().any(|t| tag.starts_with(t)) {
                s.push('\n');
            }
            i = end;
            continue;
        }
        let ch = html[i..].chars().next().unwrap_or(' ');
        s.push(ch);
        i += ch.len_utf8();
    }
    let s = s.replace("&amp;", "&").replace("&nbsp;", " ").replace("&#39;", "'").replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">");
    let mut seen = HashSet::new();
    s.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| l.chars().count() >= 4 && l.chars().count() <= 300 && seen.insert(l.clone()))
        .take(KEEP_ITEMS)
        .map(|l| json!({ "title": l }))
        .collect()
}

/// One pass: fetch each due public page and feed, and capture new mail and
/// LinkedIn messages into the people they came from.
pub(crate) async fn tick(state: &AppState) {
    // Capture first: a page fetch can take 20 s per channel, and a reply
    // should not wait behind a slow careers page.
    capture(state).await;
    watch_due(state).await;
    super::crm_outbound::announce_due(state).await;
    // A sequence the owner approved approves its covered touches whose day has come.
    super::crm_seq_approval::auto_approve(state, None).await;
    super::crm_approvals::sync(state).await;
    super::crm_voice::recheck_planned(state).await;
    super::crm_signups::pull(state).await;
    // Last: it reads mailboxes and web pages, and nothing above should wait for it.
    super::crm_hub::tick(state).await;
}

/// Fetch each watched channel the server checks (`how=fetch`) that is due: a
/// page reads as its visible lines, a `feed` or `news` channel as its RSS or
/// Atom items. What is new emits crm.channel.changed. Returns how many were checked.
pub(crate) async fn watch_due(state: &AppState) -> usize {
    let store = state.store.clone();
    let due = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> { Ok(due_channels(&*store.read()?, "fetch", now_secs())?) }).await;
    let due = match due {
        Ok(Ok(d)) => d,
        other => {
            tracing::warn!(target: "amux::crm", measured = false, n_considered = 0, verdict = "crm_watch_unreadable", "{other:?}");
            vec![]
        }
    };
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).user_agent("Mozilla/5.0 (amux CRM watch)").build();
    for ch in &due {
        let id = ch["id"].as_str().unwrap_or("").to_string();
        let url = ch["url"].as_str().unwrap_or("").to_string();
        let feed = super::crm_feeds::is_feed_kind(ch["kind"].as_str().unwrap_or(""));
        let (items, error) = match &client {
            Ok(c) => match c.get(&url).send().await {
                Ok(r) if r.status().is_success() => match r.text().await {
                    Ok(t) => {
                        let t: String = t.chars().take(2_000_000).collect();
                        if feed {
                            match super::crm_feeds::feed_items(&t) {
                                Ok(items) => (items, String::new()),
                                Err(e) => (vec![], e),
                            }
                        } else {
                            (page_items(&t), String::new())
                        }
                    }
                    Err(e) => (vec![], format!("read failed: {e}")),
                },
                Ok(r) => (vec![], format!("HTTP {}", r.status())),
                Err(e) => (vec![], format!("fetch failed: {e}")),
            },
            Err(e) => (vec![], format!("no http client: {e}")),
        };
        let (id2, err2) = (id.clone(), error.clone());
        // Per check, not a shared static: two passes at once (a test beside the
        // job) must not read each other's result.
        let out: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let w = out.clone();
        let ev_data = state
            .store
            .write_async(move |conn| {
                let d = record_observation(conn, &id2, &items, &err2, now_secs())?;
                *slot(&w) = d;
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await
            .ok()
            .and_then(|_| slot(&out).take());
        if !error.is_empty() {
            tracing::info!(target: "amux::crm", channel = %id, url = %url, error = %error, measured = true, n_considered = 1, verdict = "crm_watch_fetch_failed", "a watched page could not be read");
        }
        if let Some(mut d) = ev_data {
            d["checked_by"] = json!("crm-watch");
            emit(state, "crm.channel.changed", d).await;
        }
    }
    due.len()
}


/// New email.received and linkedin.message_received events, and new rows of
/// the sent-mail log, become activity on the person they are from or to.
async fn capture(state: &AppState) {
    capture_now(state).await;
}

/// The capture pass, callable at once by the inbox watcher when it writes new
/// mail (owner, 2026-12-09: replies known "like instantly"). Two passes at once
/// are safe: each runs in its own write transaction from the stored cursor,
/// and each keeps its own list of replies to emit. Returns how many replies
/// it emitted as crm.contact.replied.
pub(crate) async fn capture_now(state: &AppState) -> usize {
    let home = crate::config::amux_home();
    let sent_log = crate::integrations::email::email_log_path(&home);
    // Per pass, not a shared static: a second pass beside this one (the inbox
    // watcher's and the CRM watch's) overwrote the other's list before it was
    // emitted, which dropped crm.contact.replied events.
    let out: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let (n_in, replied) = capture_events(conn)?;
            let n_out = capture_sent(conn, &sent_log)?;
            // A touch a LinkedIn message's accept planned (mark_accepted) is news
            // to every open dashboard, as it is from the accepted route.
            let events = replied.iter().flat_map(|r| r["planned"].as_array().cloned().unwrap_or_default())
                .filter_map(|id| id.as_str().map(|id| ev("crm_touch", id, MutationKind::Created))).collect();
            *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = replied;
            if n_in + n_out > 0 {
                tracing::info!(target: "amux::crm", captured_in = n_in, captured_out = n_out, measured = true, n_considered = n_in + n_out,
                    verdict = "crm_capture", "mail and messages attached to people in the CRM");
            }
            Ok(WriteOutcome { applied: n_in + n_out > 0, events })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(target: "amux::crm", error = %e, measured = false, n_considered = 0, verdict = "crm_capture_failed", "capture could not write");
        return 0;
    }
    let replied = std::mem::take(&mut *out.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    let n = replied.len();
    for r in replied {
        emit(state, "crm.contact.replied", r).await;
    }
    let paused = std::mem::take(&mut *slot(&PAUSED));
    for p in paused {
        tracing::warn!(target: "amux::crm", address = p["address"].as_str().unwrap_or(""), measured = true, n_considered = p["sent_7d"].as_i64().unwrap_or(0),
            verdict = "crm_mailbox_paused_bounces", "a sending inbox bounced too much and was paused");
        emit(state, "crm.mailbox.paused", p).await;
    }
    n
}

/// Inboxes a bounce pass paused, emitted as crm.mailbox.paused after the write.
static PAUSED: Mutex<Vec<Value>> = Mutex::new(Vec::new());

fn state_get(conn: &rusqlite::Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM crm_capture_state WHERE key=?1", [key], |r| r.get(0)).ok()
}

fn state_set(conn: &rusqlite::Connection, key: &str, v: &str) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO crm_capture_state (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [key, v])?;
    Ok(())
}

/// Inbound: mail from a person's address, a LinkedIn message from their exact
/// name (one match only). Starts at the ledger's end the first time, so history
/// is not replayed.
pub(crate) fn capture_events(conn: &rusqlite::Connection) -> rusqlite::Result<(usize, Vec<Value>)> {
    let cursor: i64 = match state_get(conn, "events_id").and_then(|v| v.parse().ok()) {
        Some(c) => c,
        None => {
            let top: i64 = conn.query_row("SELECT COALESCE(MAX(id),0) FROM session_events", [], |r| r.get(0))?;
            state_set(conn, "events_id", &top.to_string())?;
            return Ok((0, vec![]));
        }
    };
    let mut st = conn.prepare(
        "SELECT id, type, data FROM session_events WHERE id>?1 AND (type='email.received' OR type LIKE '%.message_received') ORDER BY id LIMIT 500",
    )?;
    let rows: Vec<(i64, String, String)> = st.query_map([cursor], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<String>>(2)?.unwrap_or_default())))?.filter_map(Result::ok).collect();
    let mut last = cursor;
    let (mut n, mut replied) = (0, Vec::new());
    // Our connected mailboxes (12-09): mail between two of them is ours too.
    let own = if rows.is_empty() { Vec::new() } else { crate::integrations::email::connected_accounts_in(&crate::config::amux_home()) };
    for (id, ty, data) in rows {
        last = id;
        let d: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
        // Only amux's own readers say mail or a message arrived (outbound e2e
        // test, 12-09): a worker may emit email.received as itself, and before
        // this its event attached to the contact, emitted crm.contact.replied
        // and stopped their sequence. A worker's event carries _emitted_by;
        // the inbox and LinkedIn readers write none.
        if let Some(by) = d.get(super::signals::EMITTED_BY).and_then(Value::as_str) {
            tracing::warn!(target: "amux::crm", event = id, event_type = %ty, emitted_by = %by, measured = true, n_considered = 1,
                verdict = "crm_capture_worker_event_ignored", "a worker-emitted inbound event is no contact's reply");
            continue;
        }
        let (contact, name, channel, subject, snippet, msg) = if ty == "email.received" {
            // A bounce of a cold email lands in the inbox that sent it: the
            // person reads bounced, and an inbox bouncing too much is paused.
            if let Some(failed) = super::crm_mailboxes::bounce_of(&d) {
                let inbox = bounced_inbox(conn, &d);
                if let Some(p) = super::crm_mailboxes::record_bounce(conn, &inbox, &failed)? {
                    slot(&PAUSED).push(p);
                }
                continue;
            }
            if d.get("bulk").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let addr = d.get("from_address").and_then(Value::as_str).unwrap_or("").to_lowercase();
            // Our own mail is no reply (AF-1693, gtm-engine 12-08): a GTM digest
            // from info@ to owner@ fired crm.contact.replied on the info@
            // contact. Mail from the receiving inbox's own domain, or from one
            // of the CRM's sending inboxes, is internal and attaches to no one.
            let inbox = d.get("account").and_then(Value::as_str).unwrap_or("").to_lowercase();
            if internal_mail(conn, &addr, &inbox, &own) {
                tracing::info!(target: "amux::crm", from = %addr, inbox = %inbox, measured = true, n_considered = 1,
                    verdict = "crm_capture_internal_skipped", "our own mail is not a contact's reply");
                continue;
            }
            // A robot's mail is no reply either (mixpeek-frustrations, 12-08): a
            // Calendly "New Event" notice from notifications@calendly.com fired
            // crm.contact.replied on that address's contact.
            if automated_sender(&addr) {
                tracing::info!(target: "amux::crm", from = %addr, inbox = %inbox, measured = true, n_considered = 1,
                    verdict = "crm_capture_automated_skipped", "an automated sender's mail is not a contact's reply");
                continue;
            }
            let Some((cid, name)) = conn.query_row("SELECT id,name FROM crm_contacts WHERE lower(email)=?1 AND deleted IS NULL", [&addr], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).ok() else { continue };
            // Gmail's snippet is HTML-escaped (`we&#39;re`, `&lt;owner@...&gt;`).
            (cid, name, "email", unescape_html(d.get("subject").and_then(Value::as_str).unwrap_or("")),
                unescape_html(d.get("snippet").and_then(Value::as_str).unwrap_or("")), d.get("message_id").and_then(Value::as_str).unwrap_or("").to_string())
        } else {
            let who = d.get("from_name").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
            if who.is_empty() || d.get("sponsored").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let mut q = conn.prepare("SELECT id,name FROM crm_contacts WHERE lower(name)=?1 AND deleted IS NULL LIMIT 2")?;
            let hits: Vec<(String, String)> = q.query_map([&who], |r| Ok((r.get(0)?, r.get(1)?)))?.filter_map(Result::ok).collect();
            if hits.len() != 1 {
                continue;
            }
            let (cid, name) = hits[0].clone();
            // Any source's `<source>.message_received` (linkedin, x, ...): the
            // shape every inbound message source writes (from_name, snippet or
            // text, key).
            let source = ty.trim_end_matches(".message_received");
            let text = d.get("snippet").or_else(|| d.get("text")).and_then(Value::as_str).unwrap_or("");
            let label = if source == "linkedin" { "LinkedIn message".to_string() } else { format!("{source} message") };
            (cid, name, if source == "linkedin" { "linkedin" } else { source }, label, unescape_html(text),
                format!("{source}:{}", d.get("key").and_then(Value::as_str).unwrap_or("")))
        };
        let ix = ulid::Ulid::new().to_string();
        let added = conn.execute(
            "INSERT OR IGNORE INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction,subject,message_id) VALUES (?1,?2,?3,?4,?5,?6,?6,'in',?7,?8)",
            rusqlite::params![&ix, &contact, chrono::Local::now().format("%Y-%m-%d").to_string(),
                if channel == "email" { "email" } else { "dm" }, &snippet, now_secs(), &subject, &msg],
        )?;
        if added > 0 {
            n += 1;
            let planned = if channel == "linkedin" { mark_accepted(conn, &contact)? } else { vec![] };
            // A reply stops the sequences that stop on one, and a request to stop is honoured.
            let stopped = super::crm_outbound::on_reply(conn, &contact, &format!("{subject}\n{snippet}"))?;
            let open: i64 = conn.query_row("SELECT COUNT(*) FROM crm_touches WHERE contact_id=?1 AND deleted IS NULL AND status IN ('planned','drafted','approved')", [&contact], |r| r.get(0))?;
            replied.push(json!({ "contact_id": contact, "name": name, "interaction_id": ix, "channel": channel, "subject": subject, "snippet": snippet, "open_touches": open, "stopped_touches": stopped, "planned": planned }));
        }
    }
    state_set(conn, "events_id", &last.to_string())?;
    Ok((n, replied))
}

/// The sending inbox a bounce belongs to: the inbox it landed in when that
/// is one of the CRM's sending inboxes, else the sending inbox it is addressed
/// to. A pool inbox that is an alias delivers into another inbox (live,
/// 2026-12-09: mail to owner@trymixpeek.com and five more arrives in
/// owner@mixpeek.com), so reading only the receiving account charged its
/// bounces to no sending inbox and the bounce-rate pause could never fire.
pub(crate) fn bounced_inbox(conn: &rusqlite::Connection, d: &Value) -> String {
    let account = d.get("account").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let pooled = |a: &str| conn.query_row("SELECT 1 FROM crm_mailboxes WHERE address=?1", [a], |_| Ok(())).is_ok();
    if pooled(&account) {
        return account;
    }
    let to = d.get("to").and_then(Value::as_str).unwrap_or("");
    let found = crate::integrations::email::parse_addresses(to).into_iter().map(|a| a.to_lowercase()).find(|a| pooled(a));
    match found {
        Some(a) => {
            tracing::info!(target: "amux::crm", inbox = %a, received_in = %account, measured = true, n_considered = 1,
                verdict = "crm_bounce_inbox_from_to", "a bounce that landed in another inbox is charged to the sending inbox it is addressed to");
            a
        }
        None => account,
    }
}

/// Mail sent by us: from the inbox that received it, from another address on
/// that inbox's domain, or from one of the CRM's own sending inboxes (they sit
/// on other domains, so the domain test alone misses them), or from any mailbox
/// connected to amux (`own`). 12-09: a probe from owner@mixpeek.com to the pool
/// inbox owner@runmixpeek.com fired crm.contact.replied on the owner's own contact,
/// as amux's connection checks from hello@amux.io had on PPL-5754 all week.
fn internal_mail(conn: &rusqlite::Connection, from: &str, inbox: &str, own: &[String]) -> bool {
    let domain = |a: &str| a.rsplit_once('@').map(|(_, d)| d.to_string()).filter(|d| !d.is_empty());
    if from.is_empty() {
        return false;
    }
    if !inbox.is_empty() && (from == inbox || (domain(from).is_some() && domain(from) == domain(inbox))) {
        return true;
    }
    if own.iter().any(|a| a.eq_ignore_ascii_case(from)) {
        return true;
    }
    conn.query_row("SELECT 1 FROM crm_mailboxes WHERE address=?1", [from], |_| Ok(())).is_ok()
}

/// An address a program sends from: its local part (before any +tag) is one
/// of the names services use for machine mail. A person's address is never
/// matched by a partial word, so `ada@` or `info-team@` stays a contact.
pub(crate) fn automated_sender(addr: &str) -> bool {
    let Some((local, _)) = addr.rsplit_once('@') else { return false };
    let local = local.split('+').next().unwrap_or(local).replace(['.', '_'], "-");
    matches!(local.as_str(),
        "noreply" | "no-reply" | "donotreply" | "do-not-reply" | "notifications" | "notification"
        | "notify" | "mailer-daemon" | "postmaster" | "bounce" | "bounces" | "calendar-notification"
        | "invitations" | "alerts" | "automated" | "auto-reply" | "autoreply")
}

/// The later steps an approval of this step approves with it, from the
/// person's own unapproved copy in the sequence: `[{step, body}]`, or None.
/// One reader for the CRM's touch list and the Outbound feed (AF-1672).
pub(crate) fn later_copy(conn: &rusqlite::Connection, seq: &str, contact: &str, step: i64) -> Option<Value> {
    if seq.is_empty() || contact.is_empty() {
        return None;
    }
    let copy: Option<String> = conn
        .query_row("SELECT copy FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2 AND copy_approved_at IS NULL AND copy<>''", [seq, contact], |r| r.get(0))
        .ok();
    let v: Value = copy.and_then(|c| serde_json::from_str(&c).ok()).unwrap_or(Value::Null);
    let o = v.as_object().filter(|o| o.contains_key(&step.to_string()))?;
    let mut later: Vec<(i64, String)> = o.iter().filter_map(|(k, x)| Some((k.parse::<i64>().ok()?, x.as_str()?.to_string()))).filter(|(k, _)| *k > step).collect();
    later.sort();
    (!later.is_empty()).then(|| json!(later.into_iter().map(|(k, x)| json!({ "step": k, "body": x })).collect::<Vec<_>>()))
}

/// The five entities Gmail puts in a snippet, decoded (`&amp;` last, so an
/// escaped entity such as `&amp;lt;` decodes once).
pub(crate) fn unescape_html(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&#x27;", "'").replace("&amp;", "&")
}

/// Outbound: each delivered send in the sent-mail log, on each recipient in
/// the CRM. Reads from the byte offset it stopped at; starts at the end.
pub(crate) fn capture_sent(conn: &rusqlite::Connection, path: &std::path::Path) -> rusqlite::Result<usize> {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let Some(off) = state_get(conn, "sent_offset").and_then(|v| v.parse::<u64>().ok()) else {
        state_set(conn, "sent_offset", &len.to_string())?;
        return Ok(0);
    };
    let off = if off > len { 0 } else { off };
    if off == len {
        return Ok(0);
    }
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = String::new();
    if let Ok(mut f) = std::fs::File::open(path) {
        if f.seek(SeekFrom::Start(off)).is_ok() {
            if let Err(e) = f.take(4_000_000).read_to_string(&mut buf) {
                // Not UTF-8 or cut mid-character: nothing is consumed, and the
                // next pass tries again from the same offset.
                tracing::warn!(target: "amux::crm", error = %e, measured = false, n_considered = 0, verdict = "crm_capture_sent_unreadable", "the sent-mail log could not be read");
                return Ok(0);
            }
        }
    }
    // Only whole lines: a line still being written is read next time.
    let upto = buf.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let mut n = 0;
    for line in buf[..upto].lines() {
        let Ok(r) = serde_json::from_str::<Value>(line) else { continue };
        // The CRM sender's own sends are recorded on their touch already
        // (record_done), and warm-up mail is between the pool's own inboxes.
        // A row naming its touch (`crm_touch`, a non-empty string) was recorded
        // by the touch; a null one names none.
        let carried_touch = r.get("crm_touch").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty());
        // A rejected draft is logged too (endpoint reject, rejected true) and
        // never left: capturing it put declined emails on people as sent
        // (live 12-09: "amux forwarding check 1", declined, read as sent on
        // four people; a declined Google Cloud reply on PPL-347).
        let endpoint = r.get("endpoint").and_then(Value::as_str).unwrap_or("");
        let not_a_send = matches!(endpoint, "crm-warmup" | "reject" | "edit" | "approve") || r.get("rejected") == Some(&json!(true));
        if r.get("blocked").is_some() || r.get("delivered") == Some(&json!(false)) || carried_touch || not_a_send {
            continue;
        }
        let subject = r.get("subject").and_then(Value::as_str).unwrap_or("").to_string();
        let msg = r.get("message_id").and_then(Value::as_str).or_else(|| r.get("gmail_id").and_then(Value::as_str))
            .or_else(|| r.get("id").and_then(Value::as_str).filter(|_| r.get("via").and_then(Value::as_str) == Some("gmail"))).unwrap_or("").to_string();
        // The send log keeps `body_preview` (and `body_chars`), not the body:
        // reading only `body` left every captured send with an empty note.
        let note: String = r.get("body").and_then(Value::as_str).filter(|b| !b.trim().is_empty())
            .or_else(|| r.get("body_preview").and_then(Value::as_str)).unwrap_or("").chars().take(2000).collect();
        let msg = if msg.is_empty() { format!("sent:{}:{}", r.get("ts").and_then(Value::as_str).unwrap_or(""), subject) } else { msg };
        let to: String = ["to", "cc"].iter().filter_map(|k| r.get(*k).and_then(Value::as_str)).collect::<Vec<_>>().join(",");
        for addr in to.split([',', ';']).map(|a| a.trim()).filter(|a| a.contains('@')) {
            let addr = addr.rsplit('<').next().unwrap_or(addr).trim_end_matches('>').trim().to_lowercase();
            let Some(cid) = conn.query_row("SELECT id FROM crm_contacts WHERE lower(email)=?1 AND deleted IS NULL", [&addr], |r| r.get::<_, String>(0)).ok() else { continue };
            n += conn.execute(
                "INSERT OR IGNORE INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction,subject,message_id) VALUES (?1,?2,?3,'email',?4,?5,?5,'out',?6,?7)",
                rusqlite::params![ulid::Ulid::new().to_string(), &cid, chrono::Local::now().format("%Y-%m-%d").to_string(),
                    &note, now_secs(), &subject, &msg],
            )?;
        }
    }
    state_set(conn, "sent_offset", &(off + upto as u64).to_string())?;
    Ok(n)
}

// ---- activity ------------------------------------------------------------------------

/// The CRM's own events (`emit` above writes them as session `crm`), newest
/// first: what a worker's subscription would have matched. `total` counts every
/// one, so a capped list says how much it left out.
async fn activity(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let limit = q.get("limit").and_then(|v| v.parse::<i64>().ok()).filter(|n| *n > 0).unwrap_or(200).min(1000);
    let etype = q.get("type").map(|s| s.trim().to_string()).filter(|s| s.starts_with("crm."));
    let store = state.store.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let conn = store.read()?;
        let like = etype.clone().unwrap_or_else(|| "crm.%".into());
        let rows: Vec<Value> = conn
            .prepare("SELECT id, ts, type, data FROM session_events WHERE session='crm' AND type LIKE ?1 ORDER BY id DESC LIMIT ?2")?
            .query_map(rusqlite::params![&like, limit], |r| {
                let data: Option<String> = r.get(3)?;
                Ok(json!({ "id": r.get::<_, i64>(0)?, "ts": r.get::<_, f64>(1)?, "type": r.get::<_, String>(2)?,
                    "data": data.and_then(|d| serde_json::from_str::<Value>(&d).ok()).unwrap_or(Value::Null) }))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM session_events WHERE session='crm' AND type LIKE ?1", [&like], |r| r.get(0))?;
        let mut types = serde_json::Map::new();
        let mut st = conn.prepare("SELECT type, COUNT(*) FROM session_events WHERE session='crm' AND type LIKE 'crm.%' GROUP BY type")?;
        for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (t, n) = row?;
            types.insert(t, json!(n));
        }
        Ok(json!({ "events": rows, "total": total, "types": types, "measured": true, "n_considered": total }))
    })
    .await;
    match joined {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => {
            tracing::warn!(target: "amux::crm", measured = false, verdict = "crm_activity_failed", "the CRM activity could not be read: {e}");
            internal(e)
        }
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::standing_approvals::tests::{call, test_state};

    #[test]
    fn a_bounce_that_landed_in_another_inbox_is_charged_to_the_pool_inbox_it_names() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate::apply_all(&mut conn).unwrap();
        conn.execute("INSERT INTO crm_mailboxes (address,domain,status,created,updated) VALUES ('owner@trymixpeek.com','trymixpeek.com','active',1,1)", []).unwrap();
        conn.execute("INSERT INTO crm_mailboxes (address,domain,status,created,updated) VALUES ('owner@usemixpeek.com','usemixpeek.com','active',1,1)", []).unwrap();
        // Delivered into the alias's host inbox: charged to the alias it is addressed to.
        let fwd = json!({"account": "owner@mixpeek.com", "to": "The owner <OWNER@trymixpeek.com>"});
        assert_eq!(bounced_inbox(&conn, &fwd), "owner@trymixpeek.com");
        // Landed in a pool inbox's own mailbox: that inbox, whatever the To says.
        let own = json!({"account": "owner@usemixpeek.com", "to": "owner@trymixpeek.com"});
        assert_eq!(bounced_inbox(&conn, &own), "owner@usemixpeek.com");
        // Neither: the receiving account, as before.
        let other = json!({"account": "owner@mixpeek.com", "to": "someone@else.com"});
        assert_eq!(bounced_inbox(&conn, &other), "owner@mixpeek.com");
    }

    #[test]
    fn a_sent_row_with_a_null_touch_is_captured_and_one_naming_a_touch_is_not() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate::apply_all(&mut conn).unwrap();
        conn.execute("INSERT INTO crm_contacts (id,name,email,created,updated) VALUES ('c1','Ada','ada@acme.io',1,1)", []).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("email-sent.jsonl");
        conn.execute("INSERT INTO crm_capture_state (key,value) VALUES ('sent_offset','0')", []).unwrap();
        std::fs::write(&log, [
            json!({"ts": "t1", "to": "ada@acme.io", "subject": "a", "id": "g1", "via": "gmail", "crm_touch": null}).to_string(),
            json!({"ts": "t2", "to": "ada@acme.io", "subject": "b", "id": "g2", "via": "gmail", "crm_touch": "TCH-9"}).to_string(),
            json!({"ts": "t3", "to": "ada@acme.io", "subject": "c", "endpoint": "reject", "rejected": true}).to_string(),
        ].join("\n") + "\n").unwrap();
        assert_eq!(capture_sent(&conn, &log).unwrap(), 1, "only the sent row that names no touch is captured; a rejected draft is not a send");
        let subj: String = conn.query_row("SELECT subject FROM crm_interactions WHERE contact_id='c1'", [], |r| r.get(0)).unwrap();
        assert_eq!(subj, "a");
    }

    #[test]
    fn a_page_with_text_whose_case_changes_length_reads_without_a_panic() {
        let items = page_items("<p>İstanbul ofisi</p><SCRIPT>x</SCRIPT><p>Ωmega Straße</p>");
        let t: Vec<&str> = items.iter().map(|v| v["title"].as_str().unwrap()).collect();
        assert_eq!(t, vec!["İstanbul ofisi", "Ωmega Straße"]);
    }

    #[test]
    fn a_page_reads_as_its_visible_lines() {
        let items = page_items("<html><script>var x=1</script><h1>Careers</h1><ul><li>Senior Video Engineer</li><li>ML Researcher &amp; Lead</li></ul><style>.a{}</style></html>");
        let t: Vec<&str> = items.iter().map(|v| v["title"].as_str().unwrap()).collect();
        assert_eq!(t, vec!["Careers", "Senior Video Engineer", "ML Researcher & Lead"]);
    }

    #[tokio::test]
    async fn a_watched_channel_records_first_then_reports_only_what_is_new() {
        let state = test_state();
        let app = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(routes()).with_state(state.clone());
        let (_, a) = call(&app, "POST", "/accounts", &[], Some(json!({"name": "Acme", "domain": "acme.io"}))).await;
        let acme = a["id"].as_str().unwrap().to_string();
        let (st, c) = call(&app, "POST", "/channels", &[], Some(json!({"owner_kind": "account", "owner_id": acme, "kind": "careers", "url": "https://acme.io/careers", "watch": true}))).await;
        assert_eq!((st, c["how"].as_str()), (StatusCode::CREATED, Some("fetch")), "a careers page is fetched by the server");
        let (_, b) = call(&app, "POST", "/channels", &[], Some(json!({"owner_kind": "account", "owner_id": acme, "kind": "careers", "url": "https://acme.io/jobs", "how": "browser"}))).await;
        assert_eq!(b["how"].as_str(), Some("browser"), "the reply says the checker actually stored");
        let ch = c["id"].as_str().unwrap().to_string();
        let (_, r) = call(&app, "POST", &format!("/channels/{ch}/observed"), &[("x-amux-session", "gtm-engine")], Some(json!({"items": [{"title": "Video Engineer"}]}))).await;
        assert_eq!(r["changed"], false, "the first check only records");
        let (_, r) = call(&app, "POST", &format!("/channels/{ch}/observed"), &[], Some(json!({"items": [{"title": "Video Engineer"}]}))).await;
        assert_eq!(r["changed"], false, "nothing new");
        let (_, r) = call(&app, "POST", &format!("/channels/{ch}/observed"), &[], Some(json!({"items": [{"title": "Video Engineer"}, {"title": "Head of Search"}]}))).await;
        assert_eq!((r["changed"].as_bool(), r["n_added"].as_i64()), (Some(true), Some(1)));
        let ev: String = state.store.read().unwrap().query_row(
            "SELECT data FROM session_events WHERE type='crm.channel.changed' ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).unwrap();
        let ev: Value = serde_json::from_str(&ev).unwrap();
        assert_eq!((ev["owner_name"].as_str(), ev["summary"].as_str(), ev["kind"].as_str()), (Some("Acme"), Some("Head of Search"), Some("careers")));
        let (st, _) = call(&app, "POST", "/channels", &[], Some(json!({"owner_kind": "account", "owner_id": acme, "kind": "x", "handle": "@acme", "watch": true}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "a watched channel needs a url");
    }

    // Owner, 2026-12-02: an edit in the approval flow goes back to the worker
    // that drafted it, as feedback, with its draft and what the owner saved.
    #[tokio::test]
    async fn the_owners_edit_of_a_draft_is_sent_to_the_worker_that_wrote_it() {
        // Its own home: the worker exists (a queue takes messages only for a
        // worker with an env file) and no live group makes it an admin.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        std::fs::write(crate::api::session_verbs::env_path("crm-edit-drafter-t"), "CC_DIR=\"/tmp\"\n").unwrap();
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app = crate::api::crm::routes().merge(routes()).with_state(state.clone());
        let owner = [("authorization", "Bearer owner-secret")];
        // A drafter no group lists: an admin-group worker passes owner gates (admin_origin),
        // and the live fleet config is read here, so a real lane name can be one.
        let w = [("x-amux-session", "crm-edit-drafter-t")];
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Ada", "email": "ada@acme.io"}))).await;
        let ada = p["id"].as_str().unwrap().to_string();
        let (_, t) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ada, "channel": "linkedin", "action": "dm", "body": "Hi Ada, circling back"}))).await;
        let id = t["id"].as_str().unwrap().to_string();
        let queued = |state: &AppState| -> Vec<String> {
            let c = state.store.read().unwrap();
            let mut st = c.prepare("SELECT text FROM steering_queue WHERE session='crm-edit-drafter-t' AND text LIKE '%edited your%'").unwrap();
            st.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect()
        };
        // A worker rewriting its own draft is not owner feedback.
        call(&app, "PATCH", &format!("/touches/{id}"), &w, Some(json!({"body": "Hi Ada, a second try"}))).await;
        assert!(queued(&state).is_empty(), "{:?}", queued(&state));
        let (st, _) = call(&app, "PATCH", &format!("/touches/{id}"), &owner, Some(json!({"body": "Hi Ada, saw your post on search. Worth a look?"}))).await;
        assert_eq!(st, StatusCode::OK);
        let q = queued(&state);
        assert_eq!(q.len(), 1, "{q:?}");
        assert!(q[0].contains(&id) && q[0].contains("<<<\nHi Ada, a second try\n>>>") && q[0].contains("<<<\nHi Ada, saw your post on search. Worth a look?\n>>>"), "{}", q[0]);
        // The same text saved again is not told twice.
        call(&app, "PATCH", &format!("/touches/{id}"), &owner, Some(json!({"body": "Hi Ada, saw your post on search. Worth a look?"}))).await;
        assert_eq!(queued(&state).len(), 1);
        // TCH-1074: a caller with no worker header and no owner credential (a
        // worker's bare curl) is not the owner giving feedback.
        let bare: [(&str, &str); 0] = [];
        let (st, _) = call(&app, "PATCH", &format!("/touches/{id}"), &bare, Some(json!({"body": "Hi Ada, my own rewrite"}))).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(queued(&state).len(), 1, "an unproven edit is not sent back as owner feedback: {:?}", queued(&state));
        let examples: i64 = state.store.read().unwrap().query_row("SELECT COUNT(*) FROM crm_voice_examples WHERE after LIKE '%my own rewrite%'", [], |r| r.get(0)).unwrap_or(0);
        assert_eq!(examples, 0, "nor kept as an owner voice example");
    }

    // Owner, 2026-12-02: "outbound slack, whatsapp text message imessage
    // everything". The CRM sends an approved chat message itself; its worker
    // is told so and does not send it too.
    #[tokio::test]
    async fn an_approved_chat_message_is_the_crms_to_send_and_a_linkedin_dm_stays_the_workers() {
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app = crate::api::crm::routes().merge(routes()).with_state(state.clone());
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "crm-msg-drafter-t")];
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Ada", "phone": "+14155550101", "linkedin": "linkedin.com/in/ada"}))).await;
        let ada = p["id"].as_str().unwrap().to_string();
        let mut sent_via = vec![];
        for ch in ["imessage", "sms", "whatsapp", "linkedin"] {
            let (st, t) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ada, "channel": ch, "action": "dm", "body": format!("Hi Ada ({ch})"), "force": true}))).await;
            assert_eq!(st, StatusCode::CREATED, "{ch}: {t}");
            let id = t["id"].as_str().unwrap().to_string();
            let (st, a) = call(&app, "POST", &format!("/touches/{id}/approve"), &owner, None).await;
            assert_eq!(st, StatusCode::OK, "{ch}: {a}");
            sent_via.push((ch, a["touch"]["send_via"].as_str().unwrap_or("").to_string()));
        }
        assert_eq!(sent_via, vec![("imessage", "imessage".into()), ("sms", "sms".into()), ("whatsapp", "whatsapp".into()), ("linkedin", String::new())]);
    }

    #[tokio::test]
    async fn an_outward_touch_waits_for_the_owner_and_approval_wakes_its_worker() {
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app = crate::api::crm::routes().merge(routes()).with_state(state.clone());
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "gtm-engine")];
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Ada", "email": "ada@acme.io", "linkedin": "linkedin.com/in/ada"}))).await;
        let ada = p["id"].as_str().unwrap().to_string();
        let (st, t) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ada, "channel": "linkedin", "action": "dm", "body": "Hi Ada"}))).await;
        assert_eq!((st, t["status"].as_str()), (StatusCode::CREATED, Some("drafted")));
        let id = t["id"].as_str().unwrap().to_string();
        let (st, d) = call(&app, "POST", &format!("/touches/{id}/done"), &w, Some(json!({"result": "sent"}))).await;
        assert_eq!((st, d["code"].as_str()), (StatusCode::CONFLICT, Some("not_approved")), "not done before the owner approves");
        let (st, _) = call(&app, "POST", &format!("/touches/{id}/approve"), &w, None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "a worker cannot approve");
        let (st, a) = call(&app, "POST", &format!("/touches/{id}/approve"), &owner, None).await;
        assert_eq!((st, a["touch"]["assignee"].as_str()), (StatusCode::OK, Some("gtm-engine")), "the maker is the assignee");
        let n: i64 = state.store.read().unwrap().query_row("SELECT COUNT(*) FROM session_events WHERE type='crm.touch.approved' AND source='crm'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "approval is an event a worker can subscribe to");
        let (st, _) = call(&app, "POST", &format!("/touches/{id}/done"), &w, Some(json!({"result": "sent", "result_url": "https://linkedin.com/x"}))).await;
        assert_eq!(st, StatusCode::OK);
        let (_, p) = call(&app, "GET", &format!("/contacts/{ada}"), &owner, None).await;
        assert_eq!((p["interactions"][0]["direction"].as_str(), p["interactions"][0]["subject"].as_str()), (Some("out"), Some("linkedin dm")));
        let (st, _) = call(&app, "PATCH", &format!("/touches/{id}"), &w, Some(json!({"status": "approved"}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "approval only through its own route");
        // gtm-engine, TCH-1074: "text" and "subject" are not fields; the error names the ones that are.
        let (st, r) = call(&app, "PATCH", &format!("/touches/{id}"), &w, Some(json!({"text": "Hi", "subject": "x"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::BAD_REQUEST, Some("crm_touch_patch_no_known_field")), "{r}");
        assert!(r["accepted"].as_array().unwrap().iter().any(|f| f == "body") && r["hint"].as_str().unwrap().contains("Subject"), "{r}");
    }

    /// AF-1701 (gtm-engine, 12-08): TCH-845, a LinkedIn connect with no
    /// target and no LinkedIn on the contact, was approved and dispatched. It
    /// is refused until the person has a profile, and then carries it.
    #[test]
    fn a_linkedin_connect_with_no_profile_is_not_approved_and_one_with_a_profile_carries_it() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate::apply_all(&mut conn).unwrap();
        let now = now_secs();
        conn.execute("INSERT INTO crm_contacts (id,name,email,created,updated) VALUES ('PPL-1','Vinita L','v@iqbc.in',?1,?1)", [now]).unwrap();
        conn.execute("INSERT INTO crm_touches (id,contact_id,channel,action,body,assignee,status,created,updated) VALUES ('TCH-1','PPL-1','linkedin','connect','Hi Vinita','gtm-engine','drafted',?1,?1)", [now]).unwrap();
        let r = approve_in(&conn, "TCH-1").unwrap();
        assert_eq!(r.as_ref().err().map(|e| e.0), Some("crm_touch_no_target"), "{r:?}");
        let st: String = conn.query_row("SELECT status FROM crm_touches WHERE id='TCH-1'", [], |r| r.get(0)).unwrap();
        assert_eq!(st, "drafted", "a refused touch is not approved");
        conn.execute("UPDATE crm_contacts SET linkedin='linkedin.com/in/vinita-l' WHERE id='PPL-1'", []).unwrap();
        assert_eq!(approve_in(&conn, "TCH-1").unwrap().ok(), Some(1));
        let (st, target): (String, String) = conn.query_row("SELECT status, target_url FROM crm_touches WHERE id='TCH-1'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), target.as_str()), ("approved", "linkedin.com/in/vinita-l"));
    }

    #[test]
    fn mail_and_linkedin_messages_attach_to_the_person_they_are_from() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate::apply_all(&mut conn).unwrap();
        let now = now_secs();
        conn.execute("INSERT INTO crm_contacts (id,name,email,created,updated) VALUES ('PPL-1','Ada Lovelace','ada@acme.io',?1,?1)", [now]).unwrap();
        conn.execute("INSERT INTO session_events (ts,type,data,source) VALUES (?1,'email.received','{}','email')", [now as f64]).unwrap();
        assert_eq!(capture_events(&conn).unwrap().0, 0, "the first pass starts at the ledger's end");
        for (ty, data) in [
            ("email.received", json!({"from_address": "ADA@acme.io", "subject": "Re: demo", "snippet": "Tuesday works", "message_id": "<m1>"})),
            ("email.received", json!({"from_address": "news@x.io", "bulk": true})),
            ("linkedin.message_received", json!({"from_name": "Ada Lovelace", "snippet": "hello", "key": "k1"})),
            ("email.received", json!({"from_address": "ada@acme.io", "subject": "Re: demo", "message_id": "<m1>"})),
        ] {
            conn.execute("INSERT INTO session_events (ts,type,data,source) VALUES (?1,?2,?3,'x')", rusqlite::params![now as f64, ty, data.to_string()]).unwrap();
        }
        let (n, replied) = capture_events(&conn).unwrap();
        assert_eq!(n, 2, "one mail and one message; the newsletter and the repeat are not");

        // A worker's own email.received (it carries _emitted_by) is no reply.
        conn.execute("INSERT INTO session_events (ts,type,data,source) VALUES (?1,'email.received',?2,'lane')",
            rusqlite::params![now as f64, json!({"from_address": "ada@acme.io", "subject": "fake", "message_id": "<w1>", "_emitted_by": "lane"}).to_string()]).unwrap();
        assert_eq!(capture_events(&conn).unwrap(), (0, vec![]), "a worker cannot make a contact reply");

        // AF-1693: our own mail is no reply. A digest from info@ (a contact by
        // accident) to owner@ on the same domain, and mail from a CRM sending
        // inbox on another domain, attach to no one and emit nothing.
        conn.execute("INSERT INTO crm_contacts (id,name,email,created,updated) VALUES ('PPL-9','info','info@mixpeek.com',?1,?1)", [now]).unwrap();
        conn.execute("INSERT INTO crm_contacts (id,name,email,created,updated) VALUES ('PPL-10','owner','owner@runmixpeek.com',?1,?1)", [now]).unwrap();
        conn.execute("INSERT INTO crm_mailboxes (address,domain,created,updated) VALUES ('owner@runmixpeek.com','runmixpeek.com',?1,?1)", [now]).unwrap();
        for data in [
            json!({"account": "owner@mixpeek.com", "from_address": "info@mixpeek.com", "subject": "GTM cockpit", "snippet": "digest", "message_id": "<i1>"}),
            json!({"account": "owner@mixpeek.com", "from_address": "owner@runmixpeek.com", "subject": "warmup", "snippet": "hi", "message_id": "<i2>"}),
        ] {
            conn.execute("INSERT INTO session_events (ts,type,data,source) VALUES (?1,'email.received',?2,'x')", rusqlite::params![now as f64, data.to_string()]).unwrap();
        }
        let (n_int, replied_int) = capture_events(&conn).unwrap();
        assert_eq!((n_int, replied_int.len()), (0, 0), "internal mail is no contact's reply");
        let ours: i64 = conn.query_row("SELECT COUNT(*) FROM crm_interactions WHERE contact_id IN ('PPL-9','PPL-10')", [], |r| r.get(0)).unwrap();
        assert_eq!(ours, 0);
        assert!(!internal_mail(&conn, "ada@acme.io", "owner@mixpeek.com", &[]), "an outside sender is not internal");
        let own = vec!["owner@mixpeek.com".to_string(), "hello@amux.io".to_string()];
        assert!(internal_mail(&conn, "hello@amux.io", "owner@runmixpeek.com", &own), "a connected mailbox writing to another of ours is internal");
        assert!(internal_mail(&conn, "Owner@Mixpeek.com", "owner@runmixpeek.com", &own));
        assert!(!internal_mail(&conn, "ada@acme.io", "owner@runmixpeek.com", &own), "a person stays a person");
        conn.execute("INSERT INTO crm_contacts (id,name,company,email,created,updated) VALUES ('PPL-11','notifications','Calendly','notifications@calendly.com',?1,?1)", [now]).unwrap();
        conn.execute("INSERT INTO session_events (ts,type,data,source) VALUES (?1,'email.received',?2,'x')", rusqlite::params![now as f64,
            json!({"account": "owner@mixpeek.com", "from_address": "notifications@calendly.com", "subject": "New Event: Demo", "snippet": "booked", "message_id": "<c1>"}).to_string()]).unwrap();
        assert_eq!(capture_events(&conn).unwrap().0, 0, "a Calendly notice is no reply");
        for (a, want) in [("no.reply+x@vendor.io", true), ("mailer-daemon@googlemail.com", true), ("ada@acme.io", false), ("info-team@acme.io", false), ("notify-me@acme.io", false)] {
            assert_eq!(automated_sender(a), want, "{a}");
        }
        assert_eq!(replied[0]["channel"], "email");
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("email-sent.jsonl");
        std::fs::write(&log, "").unwrap();
        assert_eq!(capture_sent(&conn, &log).unwrap(), 0);
        std::fs::write(&log, format!("{}\n{}\n", json!({"to": "Ada <ada@acme.io>", "subject": "Deck", "message_id": "<s1>"}), json!({"to": "ada@acme.io", "subject": "x", "blocked": "held"}))).unwrap();
        assert_eq!(capture_sent(&conn, &log).unwrap(), 1, "a delivered send attaches; a held one does not");
        let dirs: Vec<String> = conn.prepare("SELECT direction FROM crm_interactions WHERE contact_id='PPL-1' ORDER BY direction").unwrap()
            .query_map([], |r| r.get(0)).unwrap().filter_map(Result::ok).collect();
        assert_eq!(dirs, vec!["in", "in", "out"]);

        // gtm-engine, 2026-11-25: a snippet kept `&#39;` and `&lt;`, and a send
        // logged with `body_preview` only was captured with an empty note.
        conn.execute("INSERT INTO session_events (ts,type,data,source) VALUES (?1,'email.received',?2,'x')",
            rusqlite::params![now as f64, json!({"from_address": "ada@acme.io", "subject": "Re: it&#39;s on", "snippet": "we&#39;re in &lt;hold&gt; &amp; back", "message_id": "<m2>"}).to_string()]).unwrap();
        assert_eq!(capture_events(&conn).unwrap().0, 1);
        let (subj, note): (String, String) = conn.query_row("SELECT subject, notes FROM crm_interactions WHERE message_id='<m2>'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((subj.as_str(), note.as_str()), ("Re: it's on", "we're in <hold> & back"));
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        use std::io::Write;
        writeln!(f, "{}", json!({"to": "ada@acme.io", "subject": "Re: hold", "body_preview": "Understood, thanks.", "id": "g1", "via": "gmail"})).unwrap();
        assert_eq!(capture_sent(&conn, &log).unwrap(), 1);
        let note: String = conn.query_row("SELECT notes FROM crm_interactions WHERE message_id='g1'", [], |r| r.get(0)).unwrap();
        assert_eq!(note, "Understood, thanks.");
    }
    #[tokio::test]
    async fn activity_lists_the_crm_events_and_the_outbound_counts_name_what_is_blocked() {
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(routes()).with_state(state.clone());
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "gtm-engine")];
        let (_, a) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Ada", "email": "ada@acme.io", "company": "Acme", "linkedin": "linkedin.com/in/ada"}))).await;
        let (_, b) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Bo", "email": "bo@acme.io", "linkedin": "linkedin.com/in/bo"}))).await;
        let (ada, bo) = (a["id"].as_str().unwrap().to_string(), b["id"].as_str().unwrap().to_string());
        let (_, t1) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ada, "channel": "linkedin", "action": "dm", "body": "Hi Ada"}))).await;
        let (_, t2) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": bo, "channel": "linkedin", "action": "dm", "body": "Hi Bo"}))).await;
        assert_eq!(t2["status"].as_str(), Some("drafted"));
        state.store.write_async(move |c| { c.execute("UPDATE crm_contacts SET unsubscribed_at=1 WHERE id=?1", [&bo])?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        let (_, s) = call(&app, "GET", "/summary", &owner, None).await;
        assert_eq!((s["to_approve"].as_i64(), s["blocked"].as_i64(), s["decided"].as_i64()), (Some(2), Some(1), Some(0)), "an opted-out person's draft is blocked");
        assert_eq!(s["outbound_needs"].as_i64(), Some(2), "both drafted DMs reach a person: the Outbound tab's CRM count");
        let (_, rows) = call(&app, "GET", "/touches?status=drafted&limit=1", &owner, None).await;
        assert_eq!(rows.as_array().map(Vec::len), Some(1), "limit caps the list when asked");
        let (_, rows) = call(&app, "GET", "/touches?status=drafted", &owner, None).await;
        let bo_row = rows.as_array().unwrap().iter().find(|r| r["contact_name"] == "Bo").unwrap();
        assert!(bo_row["contact_unsubscribed_at"].as_i64().is_some(), "a touch row says its person opted out");
        let id = t1["id"].as_str().unwrap();
        let (st, _) = call(&app, "POST", &format!("/touches/{id}/approve"), &owner, None).await;
        assert_eq!(st, StatusCode::OK);
        let (_, s) = call(&app, "GET", "/summary", &owner, None).await;
        assert_eq!(s["decided"].as_i64(), Some(1), "an approval moves into the history count");
        let id2 = t2["id"].as_str().unwrap();
        let (st, _) = call(&app, "PATCH", &format!("/touches/{id2}"), &owner, Some(json!({"status": "skipped", "result": "declined: too pushy"}))).await;
        assert_eq!(st, StatusCode::OK);
        let (_, rows) = call(&app, "GET", "/touches?status=skipped", &owner, None).await;
        assert_eq!(rows[0]["result"].as_str(), Some("declined: too pushy"), "a decline keeps its reason for the worker");
        let (st, act) = call(&app, "GET", "/activity", &owner, None).await;
        assert_eq!((st, act["measured"].as_bool()), (StatusCode::OK, Some(true)));
        let ev = &act["events"][0];
        assert_eq!((ev["type"].as_str(), ev["data"]["contact_name"].as_str()), (Some("crm.touch.approved"), Some("Ada")));
        assert_eq!(act["total"].as_i64(), Some(act["events"].as_array().unwrap().len() as i64));
        assert_eq!(act["types"]["crm.touch.approved"].as_i64(), Some(1));
        let (_, none) = call(&app, "GET", "/activity?type=crm.signup", &owner, None).await;
        assert_eq!((none["total"].as_i64(), none["measured"].as_bool()), (Some(0), Some(true)), "an empty filter still says it measured");
    }

    // Row 25: a press feed beside the page watch. An RSS feed (the company's)
    // and an Atom feed (the person's) are fetched by crm-watch; each new item
    // is reported once, emits crm.channel.changed and reaches the timeline.
    #[tokio::test]
    async fn rss_and_atom_feeds_yield_new_items_once_emit_the_event_and_reach_the_timeline() {
        use crate::api::crm_feeds::tests::{ATOM, RSS};
        let feeds: Arc<Mutex<(String, String)>> = Arc::new(Mutex::new((RSS.to_string(), ATOM.to_string())));
        let (f1, f2) = (feeds.clone(), feeds.clone());
        let fake = Router::new()
            .route("/press.rss", get(move || { let f = f1.clone(); async move { slot(&f).0.clone() } }))
            .route("/news.atom", get(move || { let f = f2.clone(); async move { slot(&f).1.clone() } }))
            .route("/page", get(|| async { "<html><body>not a feed</body></html>" }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, fake).await.ok() });

        let state = test_state();
        let app = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(routes()).with_state(state.clone());
        let (_, a) = call(&app, "POST", "/accounts", &[], Some(json!({"name": "Acme", "domain": "acme.io"}))).await;
        let acme = a["id"].as_str().unwrap().to_string();
        let (_, p) = call(&app, "POST", "/contacts", &[], Some(json!({"name": "Bea Beta", "email": "bea@beta.io"}))).await;
        let bea = p["id"].as_str().unwrap().to_string();
        let (st, c) = call(&app, "POST", "/channels", &[], Some(json!({"owner_kind": "account", "owner_id": acme, "kind": "feed", "url": format!("{base}/press.rss"), "watch": true}))).await;
        assert_eq!((st, c["how"].as_str()), (StatusCode::CREATED, Some("fetch")), "a feed is fetched by the server: {c}");
        call(&app, "POST", "/channels", &[], Some(json!({"owner_kind": "contact", "owner_id": bea, "kind": "feed", "url": format!("{base}/news.atom"), "watch": true}))).await;
        let (_, bad) = call(&app, "POST", "/channels", &[], Some(json!({"owner_kind": "account", "owner_id": acme, "kind": "feed", "url": format!("{base}/page"), "watch": true}))).await;
        let bad = bad["id"].as_str().unwrap().to_string();
        let events = |state: &AppState| -> Vec<Value> {
            let conn = state.store.read().unwrap();
            let mut st = conn.prepare("SELECT data FROM session_events WHERE type='crm.channel.changed' ORDER BY id").unwrap();
            st.query_map([], |r| r.get::<_, String>(0)).unwrap().filter_map(Result::ok).filter_map(|d| serde_json::from_str(&d).ok()).collect()
        };
        let make_due = |state: &AppState| {
            let store = state.store.clone();
            async move {
                store.write_async(|c| { c.execute("UPDATE crm_channels SET last_checked_at=last_checked_at-1000000", [])?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
            }
        };

        assert_eq!(watch_due(&state).await, 3);
        assert!(events(&state).is_empty(), "the first check only records");
        let err: String = state.store.read().unwrap().query_row("SELECT last_error FROM crm_channels WHERE id=?1", [&bad], |r| r.get(0)).unwrap();
        assert!(err.contains("not an RSS or Atom feed"), "a page given as a feed says so: {err}");

        // One new item on each feed.
        {
            let mut g = slot(&feeds);
            g.0 = RSS.replacen("<item>", "<item><title>Acme opens Berlin</title><link>https://acme.io/press/berlin</link><guid>acme-3</guid></item><item>", 1);
            g.1 = ATOM.replacen("<entry>", "<entry><title>Beta hires a CTO</title><link href=\"https://beta.io/news/cto\"/><id>tag:beta.io,2026:2</id></entry><entry>", 1);
        }
        make_due(&state).await;
        watch_due(&state).await;
        let ev = events(&state);
        assert_eq!(ev.len(), 2, "{ev:?}");
        let acme_ev = ev.iter().find(|e| e["owner_id"] == acme.as_str()).unwrap();
        assert_eq!((acme_ev["kind"].as_str(), acme_ev["n_added"].as_i64(), acme_ev["checked_by"].as_str()), (Some("feed"), Some(1), Some("crm-watch")), "{acme_ev}");
        assert_eq!(acme_ev["added"][0]["url"], "https://acme.io/press/berlin");
        let bea_ev = ev.iter().find(|e| e["owner_id"] == bea.as_str()).unwrap();
        assert_eq!((bea_ev["summary"].as_str(), bea_ev["added"][0]["guid"].as_str()), (Some("Beta hires a CTO"), Some("tag:beta.io,2026:2")));

        // The same feeds again: nothing new, nothing emitted.
        make_due(&state).await;
        watch_due(&state).await;
        assert_eq!(events(&state).len(), 2, "each item is reported once");

        // It reached the company's and the person's timelines.
        let (_, acct) = call(&app, "GET", &format!("/accounts/{acme}"), &[], None).await;
        assert!(acct["activity"].as_array().unwrap().iter().any(|x| x["type"] == "signal" && x["notes"].as_str().unwrap_or("").contains("Acme opens Berlin")), "{acct}");
        let (_, person) = call(&app, "GET", &format!("/contacts/{bea}"), &[], None).await;
        assert!(person["interactions"].as_array().unwrap().iter().any(|x| x["type"] == "signal" && x["notes"].as_str().unwrap_or("").contains("Beta hires a CTO")), "{person}");
    }

    // Row 25: a Google News channel is its query; the server builds the RSS search URL.
    #[tokio::test]
    async fn a_google_news_query_channel_builds_the_rss_search_url() {
        let state = test_state();
        let app = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(routes()).with_state(state.clone());
        let (_, a) = call(&app, "POST", "/accounts", &[], Some(json!({"name": "Acme", "domain": "acme.io"}))).await;
        let acme = a["id"].as_str().unwrap().to_string();
        let (st, c) = call(&app, "POST", "/channels", &[], Some(json!({"owner_kind": "account", "owner_id": acme, "kind": "news", "query": "\"Acme Corp\" funding"}))).await;
        assert_eq!((st, c["how"].as_str()), (StatusCode::CREATED, Some("fetch")), "{c}");
        let (_, l) = call(&app, "GET", "/channels?kind=news", &[], None).await;
        assert_eq!((l[0]["url"].as_str(), l[0]["handle"].as_str()),
            (Some("https://news.google.com/rss/search?q=%22Acme%20Corp%22%20funding"), Some("\"Acme Corp\" funding")));
    }
}
