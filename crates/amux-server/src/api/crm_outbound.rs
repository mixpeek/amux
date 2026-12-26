//! Outbound in the CRM (owner 2026-11-24: "use every crm feature for amux
//! outbound and as u do so any gaps in automatically making the outbound
//! effective personal timely etc should be built into the crm").
//!
//! Sequences: a named list of steps, each a channel, an action and how many days
//! after the previous step it is due, with an optional template. A step with
//! `"after": "accepted"` (only right after a LinkedIn connect step) waits for that
//! connect to be accepted instead of for a day count, then is due `day` days after
//! the accept (owner, 2026-11-30: connect every RB2B visitor with a note, and DM
//! only the ones who accept). An accept is recorded with POST
//! /api/crm/touches/{id}/accepted (`amux crm accepted TCH-N`) or seen from a
//! LinkedIn message the person sends; crm.touch.accepted carries the planned step.
//!   GET  /api/crm/sequences, POST {name, goal?, steps, stop_on_reply?, assignee?}
//!   GET  /api/crm/sequences/{id}       the sequence, its enrollments and per-step results
//!   PATCH /api/crm/sequences/{id}, DELETE (soft)
//!   POST /api/crm/sequences/{id}/enroll  {contact_ids} or {filter: {grade, tag, status, source, limit}}, cohort?, signal?
//!        or {people: [{contact_id | email, first_name?, last_name?, name?, company?, linkedin?, title?, copy?}]}:
//!        a person named by email is matched (by email or LinkedIn) or made, as an
//!        Instantly lead upload; `copy` is the text written for that person for each
//!        step, {"1": "Subject: ...\n\nbody", "2": "...", ...} or a list in step
//!        order (an item may be {subject, body}). A step with copy uses it in place
//!        of its template. When the owner approves the first touch planned from it,
//!        every later step of that person's copy is approved as written: each is
//!        planned approved when its day comes (the guard and the campaign's rules
//!        still hold it), as activating an Instantly campaign approves its sequence
//!        (owner, 2026-12-02: "fully replace instantly"). Verdicts crm_copy_approved,
//!        crm_touch_preapproved, crm_touch_preapproval_refused.
//!        or {from: VIEW-n | LIST-n, limit?}: the people that view or list holds (crm_model.rs)
//!        A/B texts, rules, pauses and results: crm_seq_rules.rs
//!   POST /api/crm/sequences/{id}/stop    {contact_id}
//!   GET  /api/crm/sequences/{id}/preview?step=N&contact=PPL-N   step N's template filled for one person
//!        (the first enrolled one when no contact is named), as the drafter's touch would start
//!   GET  /api/crm/sequences/{id}/progress  each enrolled person by step: what happened (sent, from which
//!        inbox, bounced, replied, connect accepted, DM sent) and per-step totals and rates. Counted as the
//!        mailbox pool counts (crm_mailboxes::pool): sent = touch done; bounced = the person's bounced_at at or
//!        after the send; replied = an inbound interaction from them at or after the send. Opens and clicks are
//!        not tracked, so they read null with "not_tracked", never 0. Verdict crm_sequence_progress_read.
//!   GET  /api/crm/sequences/{id}/people/{contact}  one person step by step: the subject and text each step sent,
//!        will send or would send them, from which inbox, when, and what came back. What happened is the progress
//!        route's; a template field that is empty for them is named in empty_fields. Verdict on a failed read:
//!        crm_sequence_person_unreadable.
//!   GET  /api/crm/contacts/{id}/brief    everything a drafter needs to make a touch personal, and the voice to write it in
//!
//! Timely: enrolling plans step 1; a step done plans the next, due its days later;
//! crm-watch emits crm.touch.due once for each open touch whose day has come, so its
//! assignee wakes. Effective: a reply stops the person's sequences (stop_on_reply),
//! and a reply asking to stop marks them unsubscribed. Safe: no outward touch for a
//! person who unsubscribed, bounced or is do_not_contact, no second open touch on the
//! same channel, and none within AMUX_CRM_TOUCH_COOLDOWN_DAYS (default 2) of another
//! outward touch outside its own sequence. Personal: a template fills {first_name},
//! {name}, {company}, {role}, {signal} (the newest thing a watched channel showed),
//! and from the person's open deal {deal}, {next_step} and {asset_url} (the static
//! app that shows the opportunity), read at fill time; the brief carries the rest.
//! Verdicts: crm_touch_suppressed, crm_touch_duplicate, crm_touch_cooldown,
//! crm_sequence_enrolled, crm_sequence_advanced, crm_sequence_stopped_on_reply, crm_sequence_stopped_by_guard,
//! crm_sequence_waiting_for_accept, crm_sequence_advanced_on_accept,
//! crm_contact_unsubscribed_by_reply, crm_touch_due_emitted, crm_touch_no_channel, crm_deal_from_reply,
//! crm_account_domain_from_email.

use super::calendar::query_rows_json;
use super::crm_accounts::{ev, now_secs, source_of};
use super::{internal, AppState};
use crate::db::board_store::next_issue_id;
use crate::db::WriteOutcome;
use amux_core::revision::MutationKind;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/sequences", get(list_sequences).post(create_sequence))
        .route("/sequences/{id}", get(get_sequence).patch(patch_sequence).delete(delete_sequence))
        .route("/sequences/{id}/enroll", post(enroll))
        .route("/sequences/{id}/preview", get(preview_route))
        .route("/sequences/{id}/progress", get(progress_route))
        .route("/sequences/{id}/people/{contact}", get(person_route))
        .route("/sequences/{id}/stop", post(stop))
        .route("/sequences/{id}/reopen", post(reopen))
        .route("/sequences/{id}/replan", post(replan_route))
        .route("/contacts/{id}/brief", get(brief_route))
}

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn slot<T>(s: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Actions that run without the owner's approve (approval throughput, plan
/// section 13): an internal `note`, plus AMUX_CRM_AUTO_ACTIONS (default
/// like, follow, watch). Each reaches nobody's inbox. Everything else a person
/// outside the company reads waits for the owner.
pub(crate) fn auto_actions() -> Vec<String> {
    let mut v: Vec<String> = crate::config::env_string("AMUX_CRM_AUTO_ACTIONS", "like,follow,watch")
        .split(',').map(|a| a.trim().to_lowercase()).filter(|a| !a.is_empty()).collect();
    v.push("note".into());
    v
}

pub(crate) fn outward(action: &str) -> bool {
    !auto_actions().iter().any(|a| a == action)
}

/// `('like','follow',...)`: the auto actions as an SQL list, for the checks
/// that only count outward touches.
pub(crate) fn auto_sql() -> String {
    auto_actions().iter().map(|a| format!("'{}'", a.replace('\'', ""))).collect::<Vec<_>>().join(",")
}

fn day_plus(days: i64) -> String {
    (chrono::Local::now().date_naive() + chrono::Duration::days(days.max(0))).format("%Y-%m-%d").to_string()
}

/// Why an outward touch may not be planned: (verdict, message, the existing touch).
pub(crate) type Refusal = (&'static str, String, String);

/// Why an outward touch may not be planned for this person now.
pub(crate) fn guard(conn: &rusqlite::Connection, contact: &str, channel: &str, action: &str, sequence: &str, force: bool) -> Option<Refusal> {
    guard_before(conn, contact, channel, action, sequence, i64::MAX, force)
}

/// [`guard`] for step `step` of `sequence`: a touch that same sequence already
/// opened for a LATER step is no duplicate, since that one waits for this step
/// ([`earlier_open`]).
fn guard_before(conn: &rusqlite::Connection, contact: &str, channel: &str, action: &str, sequence: &str, step: i64, force: bool) -> Option<Refusal> {
    if contact.is_empty() || !outward(action) {
        return None;
    }
    let stop: Option<(Option<i64>, Option<i64>, String)> = conn
        .query_row("SELECT unsubscribed_at, bounced_at, status FROM crm_contacts WHERE id=?1 AND deleted IS NULL", [contact], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok();
    if let Some((u, b, st)) = stop {
        let why = if u.is_some() { "unsubscribed" } else if b.is_some() { "bounced" } else if st == "do_not_contact" { "do_not_contact" } else { "" };
        if !why.is_empty() {
            return Some(("crm_touch_suppressed", format!("this person is {why}; nothing outward goes to them"), String::new()));
        }
    }
    // Suppression beyond the person (plan section 14). No `force` gets past these.
    if let Some(r) = suppressed(conn, contact, channel) {
        return Some(r);
    }
    if force {
        return None;
    }
    if let Some(r) = account_cooldown(conn, contact) {
        return Some(r);
    }
    let open: Option<String> = conn
        .query_row(
            &format!("SELECT id FROM crm_touches WHERE contact_id=?1 AND channel=?2 AND deleted IS NULL AND status IN ('planned','drafted','approved') \
             AND action NOT IN ({}) AND NOT (sequence<>'' AND sequence=?3 AND step>?4) LIMIT 1", auto_sql()),
            rusqlite::params![contact, channel, sequence, step],
            |r| r.get(0),
        )
        .ok();
    if let Some(id) = open {
        return Some(("crm_touch_duplicate", format!("{id} is already open for this person on {channel}"), id));
    }
    let days = crate::config::env_i64("AMUX_CRM_TOUCH_COOLDOWN_DAYS", 2);
    if days > 0 {
        let recent: Option<String> = conn
            .query_row(
                &format!("SELECT id FROM crm_touches WHERE contact_id=?1 AND deleted IS NULL AND status='done' AND done_at>=?2 \
                 AND action NOT IN ({}) AND (?3='' OR sequence<>?3) ORDER BY done_at DESC LIMIT 1", auto_sql()),
                rusqlite::params![contact, now_secs() - days * 86_400, sequence],
                |r| r.get(0),
            )
            .ok();
        if let Some(id) = recent {
            return Some(("crm_touch_cooldown", format!("{id} reached this person within {days} day(s); wait, or send force: true"), id));
        }
    }
    None
}

/// The post a `comment` touch comments on (row 12): the newest item a check
/// recorded on the owner's channel of that kind, by crm-watch or a worker's
/// /observed. None when no check of that channel has recorded a linked item.
pub(crate) fn comment_target(conn: &rusqlite::Connection, owner_kind: &str, owner_id: &str, channel: &str) -> Option<String> {
    let mut st = conn
        .prepare("SELECT last_items FROM crm_channels WHERE deleted IS NULL AND owner_kind=?1 AND owner_id=?2 AND kind=?3 \
                  AND last_checked_at IS NOT NULL ORDER BY COALESCE(last_changed_at, last_checked_at) DESC")
        .ok()?;
    let rows: Vec<String> = st.query_map([owner_kind, owner_id, channel], |r| r.get(0)).ok()?.filter_map(Result::ok).collect();
    rows.iter().find_map(|raw| {
        let items: Vec<Value> = serde_json::from_str(raw).unwrap_or_default();
        super::crm_feeds::newest_item(&items).and_then(|v| v.get("url").and_then(Value::as_str)).map(str::to_string)
    })
}

/// Why a `comment` touch cannot be planned: nothing to comment on yet.
pub(crate) fn no_comment_target(channel: &str) -> Refusal {
    ("crm_touch_no_comment_target",
     format!("a comment needs a post to comment on, and no check has recorded one on this person's {channel} channel. \
              Watch that channel (POST /api/crm/channels with watch: true) so crm-watch or a worker's /observed records their posts, or send target_url"),
     String::new())
}

/// A person's address keys: the email lowercased with any `+tag` dropped (and
/// Gmail's dots, which Gmail ignores), and the LinkedIn profile slug.
pub(crate) fn person_keys(email: &str, linkedin: &str) -> (String, String) {
    let e = email.trim().to_lowercase();
    let email = match e.split_once('@') {
        Some((user, domain)) if !user.is_empty() && !domain.is_empty() => {
            let user = user.split('+').next().unwrap_or(user);
            let (user, domain) = if domain == "gmail.com" || domain == "googlemail.com" { (user.replace('.', ""), "gmail.com") } else { (user.to_string(), domain) };
            format!("{user}@{domain}")
        }
        _ => String::new(),
    };
    let l = linkedin.trim().to_lowercase();
    let slug = l.split("/in/").nth(1).map(|r| r.split(['/', '?', '#']).next().unwrap_or("").to_string()).unwrap_or_default();
    (email, slug)
}

/// Every live contact id that is this person, itself first: the same
/// normalised email or the same LinkedIn slug under another id.
pub(crate) fn same_person(conn: &rusqlite::Connection, contact: &str) -> Vec<String> {
    let mut ids = vec![contact.to_string()];
    let Ok((email, linkedin)) = conn.query_row("SELECT COALESCE(email,''), COALESCE(linkedin,'') FROM crm_contacts WHERE id=?1", [contact], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }) else {
        return ids;
    };
    let (e, l) = person_keys(&email, &linkedin);
    let domain = e.split_once('@').map(|(_, d)| d.to_string()).unwrap_or_default();
    let like_e = if domain.is_empty() { String::new() } else if domain == "gmail.com" { "%@g%mail.com".to_string() } else { format!("%@{domain}") };
    let like_l = if l.is_empty() { String::new() } else { format!("%/in/{l}%") };
    if like_e.is_empty() && like_l.is_empty() {
        return ids;
    }
    let rows: Vec<(String, String, String)> = conn
        .prepare("SELECT id, COALESCE(email,''), COALESCE(linkedin,'') FROM crm_contacts WHERE deleted IS NULL AND id<>?1 \
                  AND ((?2<>'' AND lower(email) LIKE ?2) OR (?3<>'' AND lower(linkedin) LIKE ?3))")
        .and_then(|mut st| st.query_map(rusqlite::params![contact, like_e, like_l], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
        .unwrap_or_default();
    for (id, em, li) in rows {
        let (e2, l2) = person_keys(&em, &li);
        if (!e.is_empty() && e2 == e) || (!l.is_empty() && l2 == l) {
            ids.push(id);
        }
    }
    ids
}

/// THE REPEAT RAIL (owner, 12-10: "no person gets the same or overlapping
/// message twice" across sequences, channels, duplicate contact ids and
/// plus-address aliases). A first touch (a sequence's step 1, or a touch with
/// no sequence) is refused when the same person, under any of their contact
/// ids, already had a first touch from ANOTHER sequence within
/// AMUX_CRM_REPEAT_DAYS (default 90), on any channel, or has one open there
/// that was created first. Steps of one sequence (its email, then its connect)
/// never refuse each other. The owner's own connected accounts are seeds and
/// are exempt. Checked where a touch leaves: the CRM sender before each email,
/// and a LinkedIn or X touch's window.
pub(crate) fn repeat_first_touch(conn: &rusqlite::Connection, touch: &str) -> Option<Refusal> {
    let (contact, sequence, step, action, n): (String, String, i64, String, i64) = conn
        .query_row("SELECT contact_id, COALESCE(sequence,''), COALESCE(step,0), action, CAST(substr(id,5) AS INTEGER) FROM crm_touches WHERE id=?1 AND deleted IS NULL",
            [touch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .ok()?;
    if contact.is_empty() || !outward(&action) || (!sequence.is_empty() && step > 1) {
        return None;
    }
    let email: String = conn.query_row("SELECT COALESCE(email,'') FROM crm_contacts WHERE id=?1", [&contact], |r| r.get(0)).unwrap_or_default();
    let (norm, _) = person_keys(&email, "");
    if !email.trim().is_empty() && (crate::api::crm_mailboxes::connected(&email.trim().to_lowercase()) || crate::api::crm_mailboxes::connected(&norm)) {
        return None;
    }
    let ids = same_person(conn, &contact);
    // A sequence that already reached this person owns the conversation: a
    // later sequence's queued touch (which this rail refuses when it leaves)
    // never blocks its own next steps.
    if !sequence.is_empty() {
        let owned = ids.iter().any(|id| {
            conn.query_row("SELECT 1 FROM crm_touches WHERE contact_id=?1 AND sequence=?2 AND status='done' AND deleted IS NULL LIMIT 1",
                [id.as_str(), sequence.as_str()], |_| Ok(())).is_ok()
        });
        if owned {
            return None;
        }
    }
    let since = now_secs() - crate::config::env_i64("AMUX_CRM_REPEAT_DAYS", 90).max(0) * 86_400;
    for id in &ids {
        let prior: Option<(String, String, String)> = conn
            .query_row(
                &format!("SELECT id, COALESCE(sequence,''), status FROM crm_touches WHERE contact_id=?1 AND deleted IS NULL AND id<>?2 \
                 AND action NOT IN ({}) AND (COALESCE(sequence,'')='' OR COALESCE(step,0)<=1) \
                 AND ((?3<>'' AND COALESCE(sequence,'')<>?3) OR (?3='' AND COALESCE(sequence,'')<>'')) \
                 AND ((status='done' AND done_at>=?4) OR (status IN ('planned','drafted','approved') AND CAST(substr(id,5) AS INTEGER)<?5)) \
                 ORDER BY status='done' DESC, done_at DESC LIMIT 1", auto_sql()),
                rusqlite::params![id, touch, &sequence, since, n],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        if let Some((pid, pseq, pstatus)) = prior {
            let alias = if id != &contact { format!(" (the same person as {id})") } else { String::new() };
            let from = if pseq.is_empty() { "an ad-hoc touch".to_string() } else { format!("sequence {pseq}") };
            tracing::info!(target: "amux::crm", touch, prior = %pid, prior_status = %pstatus, contact = %contact, same_as = %id, measured = true,
                n_considered = ids.len(), verdict = "crm_touch_repeat_refused", "a first touch would reach a person another sequence already reached");
            return Some(("crm_touch_repeat", format!("{pid} from {from} already {} this person{alias}", if pstatus == "done" { "reached" } else { "is queued for" }), pid));
        }
    }
    None
}

/// [`guard`], and for a `comment` step the post it comments on.
fn step_guard(conn: &rusqlite::Connection, contact: &str, channel: &str, action: &str, sequence: &str, step: usize) -> Option<Refusal> {
    guard_before(conn, contact, channel, action, sequence, step as i64, false).or_else(|| {
        (action == "comment" && !contact.is_empty() && comment_target(conn, "contact", contact, channel).is_none()).then(|| no_comment_target(channel))
    })
}

/// A customer, a deal the owner runs, a competitor, or an address that failed
/// its check: nothing cold goes to them.
fn suppressed(conn: &rusqlite::Connection, contact: &str, channel: &str) -> Option<Refusal> {
    let (status, account, check): (String, String, String) = conn
        .query_row("SELECT status, account_id, email_check FROM crm_contacts WHERE id=?1", [contact], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok()?;
    let tagged = |tag: &str| -> bool {
        !account.is_empty() && conn.query_row(
            "SELECT 1 FROM crm_accounts a, json_each(CASE WHEN json_valid(a.tags) THEN a.tags ELSE '[]' END) t WHERE a.id=?1 AND lower(t.value)=?2",
            [account.as_str(), tag], |_| Ok(true)).unwrap_or(false)
    };
    let won: bool = conn
        .query_row("SELECT 1 FROM crm_deals WHERE deleted IS NULL AND stage='won' AND (contact_ids LIKE '%\"' || ?1 || '\"%' OR (?2<>'' AND account_id=?2)) LIMIT 1",
            [contact, account.as_str()], |_| Ok(true))
        .unwrap_or(false);
    if status == "customer" || won || tagged("customer") {
        return Some(("crm_touch_customer", "they are a customer: cold outreach does not go to customers".into(), String::new()));
    }
    if tagged("competitor") {
        return Some(("crm_touch_competitor", "their company is tagged competitor".into(), String::new()));
    }
    // The owner's names go into the query, so any open owner deal at the
    // account is found, whichever deal a plain first row would have been.
    let owners = serde_json::to_string(&crate::config::env_string("AMUX_CRM_OWNER_NAMES", "owner").split(',')
        .map(|o| o.trim().to_lowercase()).filter(|o| !o.is_empty()).collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into());
    let owner_deal: Option<String> = conn
        .query_row("SELECT id FROM crm_deals WHERE deleted IS NULL AND stage NOT IN ('won','lost') \
                    AND lower(owner) IN (SELECT value FROM json_each(?3)) \
                    AND (contact_ids LIKE '%\"' || ?1 || '\"%' OR (?2<>'' AND account_id=?2)) ORDER BY created LIMIT 1",
            [contact, account.as_str(), owners.as_str()], |r| r.get::<_, String>(0))
        .ok();
    if let Some(id) = owner_deal {
        return Some(("crm_touch_owner_deal", format!("{id} is the owner's own deal with them; the owner talks to them"), id));
    }
    if channel == "email" {
        if let Ok(v) = serde_json::from_str::<Value>(&check) {
            if v.get("ok").and_then(Value::as_bool) == Some(false) {
                return Some(("crm_touch_address_unverified", format!("their address failed its check: {}", v["why"].as_str().unwrap_or("")), String::new()));
            }
        }
    }
    None
}

/// Two people at one small company the same week reads as a campaign. Under
/// AMUX_CRM_ACCOUNT_COOLDOWN_MAX_PEOPLE (default 200) people, an outward touch
/// done to anyone at the account in AMUX_CRM_ACCOUNT_COOLDOWN_DAYS (default 7)
/// holds the next one to a different person.
fn account_cooldown(conn: &rusqlite::Connection, contact: &str) -> Option<Refusal> {
    let days = crate::config::env_i64("AMUX_CRM_ACCOUNT_COOLDOWN_DAYS", 7);
    if days <= 0 {
        return None;
    }
    let account: String = conn.query_row("SELECT account_id FROM crm_contacts WHERE id=?1", [contact], |r| r.get(0)).ok()?;
    if account.is_empty() {
        return None;
    }
    let people: i64 = conn.query_row("SELECT COUNT(*) FROM crm_contacts WHERE account_id=?1 AND deleted IS NULL", [&account], |r| r.get(0)).unwrap_or(0);
    if people > crate::config::env_i64("AMUX_CRM_ACCOUNT_COOLDOWN_MAX_PEOPLE", 200) {
        return None;
    }
    let recent: Option<(String, String)> = conn
        .query_row(
            &format!("SELECT t.id, c.name FROM crm_touches t JOIN crm_contacts c ON c.id=t.contact_id WHERE c.account_id=?1 AND t.contact_id<>?2 \
             AND t.deleted IS NULL AND t.status='done' AND t.done_at>=?3 AND t.action NOT IN ({}) ORDER BY t.done_at DESC LIMIT 1", auto_sql()),
            rusqlite::params![&account, contact, now_secs() - days * 86_400],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    recent.map(|(id, name)| ("crm_touch_account_cooldown", format!("{name} at the same company was reached within {days} day(s) by {id}; wait, or send force: true"), id))
}

/// The newest thing a watched channel of the person or their company showed in 30 days.
fn signal(conn: &rusqlite::Connection, contact: &str, account: &str) -> String {
    conn.query_row(
        "SELECT json_extract(data,'$.summary') FROM session_events WHERE type='crm.channel.changed' AND ts>=?3 \
         AND (json_extract(data,'$.owner_id')=?1 OR (?2<>'' AND json_extract(data,'$.owner_id')=?2)) ORDER BY id DESC LIMIT 1",
        rusqlite::params![contact, account, (now_secs() - 30 * 86_400) as f64],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// A template with the person's fields filled; an unknown field is left as written.
pub(crate) fn fill(conn: &rusqlite::Connection, template: &str, contact: &str) -> String {
    if template.is_empty() {
        return String::new();
    }
    let row: Option<(String, String, String, String, String)> = conn
        .query_row(
            "SELECT c.name, COALESCE(NULLIF(a.name,''), c.company), c.role, c.account_id, c.id FROM crm_contacts c \
             LEFT JOIN crm_accounts a ON a.id=c.account_id WHERE c.id=?1",
            [contact],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok();
    let Some((name, company, role, account, id)) = row else { return template.to_string() };
    let first = first_name(&name);
    // Conditions, fallbacks and custom attributes first (crm_seq_rules.rs), so
    // nothing a person's own data holds is ever read as template syntax.
    let get = |f: &str| match f {
        "first_name" => first.clone(),
        "name" => name.clone(),
        "company" => company.clone(),
        "role" => role.clone(),
        "signal" => signal(conn, &id, &account),
        "deal" => deal_field(conn, &id, &account, "title"),
        "next_step" | "asset_url" => deal_field(conn, &id, &account, f),
        _ => match f.split_once('.') {
            Some(("person", k)) => super::crm_model::value_text(conn, "person", k, &id),
            Some(("company", k)) => super::crm_model::value_text(conn, "company", k, &account),
            _ => String::new(),
        },
    };
    super::crm_seq_rules::fill_custom(&super::crm_seq_rules::resolve(template, &get), &get)
        .replace("{first_name}", &first)
        .replace("{name}", &name)
        .replace("{company}", &company)
        .replace("{role}", &role)
        .replace("{signal}", &signal(conn, &id, &account))
        .replace("{deal}", &deal_field(conn, &id, &account, "title"))
        .replace("{next_step}", &deal_field(conn, &id, &account, "next_step"))
        .replace("{asset_url}", &deal_field(conn, &id, &account, "asset_url"))
}

/// A field of the person's open deal (theirs, or their company's), read when
/// the template is filled, so a draft carries the opportunity as it is now.
fn deal_field(conn: &rusqlite::Connection, contact: &str, account: &str, field: &str) -> String {
    if !matches!(field, "title" | "next_step" | "asset_url") {
        return String::new();
    }
    conn.query_row(
        &format!("SELECT {field} FROM crm_deals WHERE deleted IS NULL AND stage NOT IN ('won','lost') \
                  AND (contact_ids LIKE '%\"' || ?1 || '\"%' OR (?2<>'' AND account_id=?2)) ORDER BY created LIMIT 1"),
        [contact, account],
        |r| r.get::<_, String>(0),
    )
    .unwrap_or_default()
}

/// The name to greet someone by: the first word of a real name, or "there"
/// when the name is a handle (one word with a digit, or capitals inside it, or
/// all lower case): "Hi K3NOX," and "Hi AWKohler," read as a mail merge
/// (stargazer run, 2026-11-24: 5 of 41 drafts).
pub(crate) fn first_name(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let Some(w) = words.first() else { return "there".into() };
    let handle = words.len() == 1
        && (w.chars().any(|c| c.is_ascii_digit())
            || w.chars().skip(1).any(|c| c.is_uppercase())
            || w.chars().all(|c| !c.is_uppercase())
            || w.contains(['-', '_', '.']));
    if handle { "there".into() } else { w.to_string() }
}

/// Whether a person can be reached on a channel at all: an address on their
/// record for email, X, LinkedIn and phone channels, or a channel row of that
/// kind for the rest. Offline channels (post, event, in_person) always can.
/// A channel a step cannot use without an address on file. LinkedIn and X
/// are not on it: a worker can find the person there by name.
fn needs_address(channel: &str) -> bool {
    matches!(channel, "email" | "phone" | "sms" | "whatsapp" | "imessage")
}

pub(crate) fn reachable(conn: &rusqlite::Connection, contact: &str, channel: &str) -> bool {
    let col = match channel {
        "email" => "email",
        "x" => "twitter",
        "linkedin" => "linkedin",
        "phone" | "sms" | "whatsapp" => "phone",
        // iMessage reaches a phone number or an Apple ID email.
        "imessage" => {
            let (p, e): (String, String) = conn.query_row("SELECT phone, email FROM crm_contacts WHERE id=?1", [contact], |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
            if !p.trim().is_empty() || !e.trim().is_empty() {
                return true;
            }
            ""
        }
        "post" | "event" | "in_person" | "other" => return true,
        _ => "",
    };
    if !col.is_empty() {
        let v: String = conn.query_row(&format!("SELECT {col} FROM crm_contacts WHERE id=?1"), [contact], |r| r.get(0)).unwrap_or_default();
        if !v.trim().is_empty() {
            return true;
        }
    }
    conn.query_row(
        "SELECT 1 FROM crm_channels WHERE deleted IS NULL AND kind=?2 AND ((owner_kind='contact' AND owner_id=?1) OR          (owner_kind='account' AND owner_id=(SELECT account_id FROM crm_contacts WHERE id=?1)))",
        [contact, channel],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

/// The person's LinkedIn profile URL: their record's linkedin field, else a
/// linkedin channel row on them or their company. None when there is none.
pub(crate) fn linkedin_url(conn: &rusqlite::Connection, contact: &str) -> Option<String> {
    let v: String = conn.query_row("SELECT COALESCE(linkedin,'') FROM crm_contacts WHERE id=?1", [contact], |r| r.get(0)).unwrap_or_default();
    if !v.trim().is_empty() {
        return Some(v.trim().to_string());
    }
    conn.query_row(
        "SELECT url FROM crm_channels WHERE deleted IS NULL AND kind='linkedin' AND COALESCE(url,'')<>'' AND owner_kind='contact' AND owner_id=?1 LIMIT 1",
        [contact],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// Channels that need nothing on the person's record (post, event, in person).
fn offline(channel: &str) -> bool {
    matches!(channel, "post" | "event" | "in_person" | "other")
}

/// The step (0-based) a person enters a sequence at: the first one they can be
/// reached on. A later step on an offline channel is never an entry: amux-gtm,
/// 2026-11-28, SEQ-1 started two people with no email at step 3, an
/// office-hours invite on the event channel, with no hello first and no way to
/// deliver it. Step 1 itself may be offline (a letter that opens a sequence).
pub(crate) fn entry_step(conn: &rusqlite::Connection, contact: &str, channels: &[String]) -> Option<usize> {
    channels.iter().enumerate().position(|(i, ch)| (i == 0 || !offline(ch)) && reachable(conn, contact, ch))
}

/// A step that waits for the connect before it to be accepted (`"after": "accepted"`).
fn waits_for_accept(step: &Value) -> bool {
    step.get("after").and_then(Value::as_str) == Some("accepted")
}

/// The channels [`entry_step`] reads. A step that waits for an accept is never
/// an entry: nobody would ever accept a connect that was not sent, so a person
/// started there would wait forever. Its channel reads as none.
fn entry_channels(steps: &[Value]) -> Vec<String> {
    steps.iter().map(|s| if waits_for_accept(s) { String::new() } else { s["channel"].as_str().unwrap_or("").to_string() }).collect()
}

fn steps_of(conn: &rusqlite::Connection, seq: &str) -> Option<(Vec<Value>, String)> {
    conn.query_row("SELECT steps, assignee FROM crm_sequences WHERE id=?1 AND deleted IS NULL", [seq], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .ok()
        .map(|(s, a)| (serde_json::from_str::<Vec<Value>>(&s).unwrap_or_default(), a))
}

/// Plans step `n` (1-based) of a sequence for a person. Returns the touch id.
fn plan_step(conn: &rusqlite::Connection, seq: &str, contact: &str, n: usize, fallback_assignee: &str, source: &str) -> rusqlite::Result<Option<String>> {
    plan_step_due(conn, seq, contact, n, None, fallback_assignee, source)
}

/// [`plan_step`], due `day` days from today instead of the step's own `day`
/// (a person who enters at a later step starts on step 1's day).
fn plan_step_due(conn: &rusqlite::Connection, seq: &str, contact: &str, n: usize, day: Option<i64>, fallback_assignee: &str, source: &str) -> rusqlite::Result<Option<String>> {
    let Some((steps, seq_assignee)) = steps_of(conn, seq) else { return Ok(None) };
    let Some(step) = steps.get(n - 1) else { return Ok(None) };
    let day = day.unwrap_or_else(|| step.get("day").and_then(Value::as_i64).unwrap_or(0));
    let s = |k: &str| step.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mut variant = super::crm_seq_rules::pick(conn, seq, n, step);
    let template = super::crm_seq_rules::template_of(step, &variant);
    let mut body = fill(conn, &super::crm_campaigns::fill_campaign(conn, &template, seq, contact), contact);
    // A custom attribute they have no value for would leave a hole in the
    // sentence: the text is left for the worker to write instead.
    let holes: Vec<String> = empty_fields(conn, &template, seq, contact).into_iter().filter(|f| f.contains('.')).collect();
    if !holes.is_empty() {
        tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, step = n, fields = %holes.join(","), measured = true, n_considered = 1,
            verdict = "crm_template_field_missing", "a template names an attribute this person has no value for; the text is left to be written");
        body = String::new();
        variant = String::new();
    }
    // A draft carried on the person (an RB2B ledger row: crm_rb2b.rs) is used
    // once, by the step it fits: the first email, the connect note, the DM.
    if let Some(d) = take_carried_draft(conn, contact, seq, &s("channel"), &s("action"))? {
        body = d;
        variant = String::new();
    }
    // The person's own copy for this step (an Instantly lead's email1..3) wins.
    let (own, approved) = copy_for(conn, seq, contact, n);
    let from_copy = own.is_some();
    if let Some(text) = own {
        body = text;
        variant = String::new();
    }
    let assignee = [s("assignee"), seq_assignee, fallback_assignee.to_string()].into_iter().find(|a| !a.is_empty()).unwrap_or_default();
    // A comment step comments on the newest post a check recorded (row 12);
    // with none there is nothing to comment on, so no touch is made.
    let target = if s("action") == "comment" {
        match comment_target(conn, "contact", contact, &s("channel")) {
            Some(u) => u,
            None => {
                let (verdict, why, _) = no_comment_target(&s("channel"));
                tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, step = n, measured = true, n_considered = 1, verdict, "a comment step was not planned: {why}");
                return Ok(None);
            }
        }
    } else if s("channel") == "linkedin" && matches!(s("action").as_str(), "connect" | "dm") {
        // The profile it goes to, so the assignee is never handed a LinkedIn
        // touch with nowhere to send it (AF-1701). Empty when unknown; the
        // approve refuses it then.
        linkedin_url(conn, contact).unwrap_or_default()
    } else {
        String::new()
    };
    let id = next_issue_id(conn, "TCH")?;
    // Links to our own sites say which step brought the visit (analytics/links.rs).
    let body = super::analytics::links::tag_touch(conn, &body, &id, contact, (&s("channel"), &s("action")), seq, n as i64);
    let now = now_secs();
    conn.execute(
        "INSERT INTO crm_touches (id,contact_id,channel,action,body,due_date,assignee,status,sequence,step,source,created,updated,voice_check,target_url,variant) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?12,?13,?14,?15)",
        rusqlite::params![&id, contact, s("channel"), s("action"), &body, day_plus(day),
            &assignee, if body.is_empty() { "planned" } else { "drafted" }, seq, n as i64, source, now,
            super::crm_voice::plan_check(conn, &s("channel"), &s("action"), n as i64, &body), &target, &variant],
    )?;
    conn.execute("UPDATE crm_enrollments SET step=?3, updated=?4 WHERE sequence_id=?1 AND contact_id=?2", rusqlite::params![seq, contact, n as i64, now])?;
    // Copy the owner already approved with an earlier step goes out as written,
    // through the same checks as the owner's approve.
    if from_copy && approved {
        // It goes from the inbox its earlier step went from; the sender checks
        // that inbox's cap and readiness on the day it is due, not today.
        if s("channel") == "email" {
            conn.execute(
                "UPDATE crm_touches SET mailbox=COALESCE((SELECT p.mailbox FROM crm_touches p WHERE p.sequence=?2 AND p.contact_id=?3 AND p.channel='email' \
                 AND p.mailbox<>'' AND p.id<>?1 AND p.deleted IS NULL ORDER BY p.step DESC LIMIT 1),'') WHERE id=?1",
                rusqlite::params![&id, seq, contact],
            )?;
        }
        match super::crm_agent::approve_in(conn, &id)? {
            Ok(_) => tracing::info!(target: "amux::crm", touch = %id, sequence = %seq, contact = %contact, step = n, measured = true, n_considered = 1,
                verdict = "crm_touch_preapproved", "a step planned from copy the owner approved is approved as written"),
            Err((v, why, _)) => tracing::info!(target: "amux::crm", touch = %id, sequence = %seq, contact = %contact, step = n, refusal = v, measured = true, n_considered = 1,
                verdict = "crm_touch_preapproval_refused", "a step from approved copy waits for the owner: {why}"),
        }
    }
    Ok(Some(id))
}

/// Step `n` of the person's own copy in this sequence, and whether the owner
/// approved that copy.
fn copy_for(conn: &rusqlite::Connection, seq: &str, contact: &str, n: usize) -> (Option<String>, bool) {
    let row: Option<(String, Option<i64>)> = conn
        .query_row("SELECT copy, copy_approved_at FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [seq, contact], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok();
    let Some((copy, at)) = row else { return (None, false) };
    let v: Value = serde_json::from_str(&copy).unwrap_or(Value::Null);
    let text = v.get(n.to_string()).and_then(Value::as_str).map(str::to_string).filter(|t| !t.trim().is_empty());
    (text, at.is_some())
}

/// The owner approved `touch`: when it was planned from the person's own copy
/// and that copy has later steps, approve them as written. Returns how many
/// later steps that covers (0 when none, or already approved).
pub(crate) fn approve_copy(conn: &rusqlite::Connection, touch: &str) -> rusqlite::Result<usize> {
    let row: Option<(String, String, i64)> = conn
        .query_row("SELECT sequence, contact_id, step FROM crm_touches WHERE id=?1", [touch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok();
    let Some((seq, contact, step)) = row.filter(|r| !r.0.is_empty()) else { return Ok(0) };
    let row: Option<(String, Option<i64>)> = conn
        .query_row("SELECT copy, copy_approved_at FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [&seq, &contact], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok();
    let Some((copy, None)) = row else { return Ok(0) };
    let v: Value = serde_json::from_str(&copy).unwrap_or(Value::Null);
    let Some(o) = v.as_object() else { return Ok(0) };
    if !o.contains_key(&step.to_string()) {
        return Ok(0);
    }
    let later = o.keys().filter_map(|k| k.parse::<i64>().ok()).filter(|k| *k > step).count();
    if later == 0 {
        return Ok(0);
    }
    conn.execute("UPDATE crm_enrollments SET copy_approved_at=?3 WHERE sequence_id=?1 AND contact_id=?2", rusqlite::params![&seq, &contact, now_secs()])?;
    // A later step already planned (drafted, waiting) is approved now.
    let waiting: Vec<String> = conn
        .prepare("SELECT id FROM crm_touches WHERE sequence=?1 AND contact_id=?2 AND step>?3 AND status IN ('planned','drafted') AND deleted IS NULL")?
        .query_map(rusqlite::params![&seq, &contact, step], |r| r.get(0))?
        .filter_map(Result::ok)
        .collect();
    for t in waiting {
        let n: i64 = conn.query_row("SELECT step FROM crm_touches WHERE id=?1", [&t], |r| r.get(0)).unwrap_or(0);
        if copy_for(conn, &seq, &contact, n as usize).0.is_some() {
            if let Err((v, why, _)) = super::crm_agent::approve_in(conn, &t)? {
                tracing::info!(target: "amux::crm", touch = %t, refusal = v, measured = true, n_considered = 1,
                    verdict = "crm_touch_preapproval_refused", "a planned step from approved copy waits for the owner: {why}");
            }
        }
    }
    tracing::info!(target: "amux::crm", touch = %touch, sequence = %seq, contact = %contact, later, measured = true, n_considered = 1,
        verdict = "crm_copy_approved", "the owner approved a person's copy: its later steps go out as written");
    Ok(later)
}

/// A person's copy from a request: an object keyed by step number or a list in
/// step order, each a text (a first line `Subject: ...` is the subject) or
/// {subject, body}. Stored as {"1": text, ...}; '' when there is none.
pub(crate) fn copy_of(v: Option<&Value>) -> Result<String, String> {
    let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(String::new()) };
    let items: Vec<(String, &Value)> = match v {
        Value::Array(a) => a.iter().enumerate().map(|(i, x)| ((i + 1).to_string(), x)).collect(),
        Value::Object(o) => o.iter().map(|(k, x)| (k.clone(), x)).collect(),
        _ => return Err("copy is {\"1\": text, ...} or a list of texts in step order".into()),
    };
    let mut out = serde_json::Map::new();
    for (k, x) in items {
        let step = k.trim().parse::<usize>().ok().filter(|n| *n >= 1).ok_or_else(|| format!("copy key {k} is not a step number"))?;
        let text = match x {
            Value::String(t) => t.trim().to_string(),
            Value::Object(o) => {
                let g = |f: &str| o.get(f).and_then(Value::as_str).unwrap_or("").trim().to_string();
                let (subject, body) = (g("subject"), g("body"));
                if subject.is_empty() { body } else { format!("Subject: {subject}\n\n{body}") }
            }
            Value::Null => String::new(),
            _ => return Err(format!("copy for step {step} is a text or {{subject, body}}")),
        };
        if !text.is_empty() {
            out.insert(step.to_string(), json!(text));
        }
    }
    Ok(if out.is_empty() { String::new() } else { Value::Object(out).to_string() })
}

/// The person a `people` row names: `contact_id`, or matched by email or
/// LinkedIn, or made from the row. (id, made).
fn person_of(conn: &rusqlite::Connection, row: &Value, by: &str) -> rusqlite::Result<Result<(String, bool), String>> {
    let g = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    if !g("contact_id").is_empty() {
        return Ok(Ok((g("contact_id"), false)));
    }
    let email = g("email").to_lowercase();
    let li_raw = g("linkedin");
    let li = super::crm_rb2b::linkedin_key(&li_raw);
    if email.is_empty() && li.is_empty() {
        return Ok(Err("a person needs contact_id, email or linkedin".into()));
    }
    if !email.is_empty() && (!email.contains('@') || !super::crm_close::safe_address(&email)) {
        return Ok(Err(format!("{email} is not an email address")));
    }
    if let Some(id) = super::crm_rb2b::find(conn, &email, &li) {
        return Ok(Ok((id, false)));
    }
    let name = Some(g("name"))
        .filter(|n| !n.is_empty())
        .or_else(|| Some(format!("{} {}", g("first_name"), g("last_name")).trim().to_string()).filter(|n| !n.is_empty()))
        .unwrap_or_else(|| email.clone());
    let company = Some(g("company")).filter(|c| !c.is_empty()).unwrap_or_else(|| g("company_name"));
    let id = next_issue_id(conn, "PPL")?;
    let now = now_secs();
    let source = Some(g("source")).filter(|s| !s.is_empty()).unwrap_or_else(|| by.to_string());
    conn.execute(
        "INSERT INTO crm_contacts (id,name,company,email,linkedin,role,created,updated,source,external) VALUES (?1,?2,?3,?4,?5,?6,?7,?7,?8,'{}')",
        rusqlite::params![&id, &name, &company, &email, &li_raw, &g("title"), now, &source],
    )?;
    Ok(Ok((id, true)))
}

/// The person's carried draft for this step, removed once taken. `email` only
/// for their first email in the sequence; `connect` and `dm` for LinkedIn.
fn take_carried_draft(conn: &rusqlite::Connection, contact: &str, seq: &str, channel: &str, action: &str) -> rusqlite::Result<Option<String>> {
    let Some((key, text, mut v)) = carried_draft(conn, contact, seq, channel, action) else { return Ok(None) };
    if let Some(d) = v.get_mut("drafts").and_then(Value::as_object_mut) {
        d.remove(key);
    }
    conn.execute("UPDATE crm_contacts SET external=?2 WHERE id=?1", rusqlite::params![contact, v.to_string()])?;
    tracing::info!(target: "amux::crm", contact = %contact, sequence = %seq, step = key, measured = true, n_considered = 1,
        verdict = "crm_carried_draft_used", "a draft carried on the person was used for this step");
    Ok(Some(text))
}

/// The draft [`take_carried_draft`] would use, left in place: its key, its
/// text, and the person's `external` record it sits in.
fn carried_draft(conn: &rusqlite::Connection, contact: &str, seq: &str, channel: &str, action: &str) -> Option<(&'static str, String, Value)> {
    let key = match (channel, action) {
        ("email", _) => {
            let earlier: bool = conn
                .query_row("SELECT 1 FROM crm_touches WHERE contact_id=?1 AND sequence=?2 AND channel='email' AND deleted IS NULL LIMIT 1", [contact, seq], |_| Ok(true))
                .unwrap_or(false);
            if earlier { return None }
            "email"
        }
        ("linkedin", "connect") => "connect",
        ("linkedin", "dm") => "dm",
        _ => return None,
    };
    let ext: String = conn.query_row("SELECT external FROM crm_contacts WHERE id=?1", [contact], |r| r.get(0)).unwrap_or_else(|_| "{}".into());
    let v: Value = serde_json::from_str(&ext).unwrap_or_else(|_| json!({}));
    let text = v["drafts"][key].as_str().map(str::to_string).filter(|t| !t.trim().is_empty())?;
    Some((key, text, v))
}

/// A skipped touch's result that says its channel cannot reach the person.
fn marked_unreachable(result: &str) -> bool {
    result.trim_start().get(..12).is_some_and(|p| p.eq_ignore_ascii_case("unreachable:"))
}

/// After the assignee skips a sequence touch: when the person has no step they
/// could enter at (entry_step), the enrollment reads `unreachable`, so they can
/// be enrolled again once an address is found. Otherwise it stays as it is.
///
/// A skip whose result begins `unreachable:` says the step's channel cannot
/// reach the person, so their next step is planned. Any other skip (discarded,
/// stopped, replied, blank) plans nothing. gtm-campaigns, 2026-12-13: a skip
/// that moves everyone on would send the next step to people a worker meant
/// to stop.
pub(crate) fn skip_touch(conn: &rusqlite::Connection, touch: &str) -> rusqlite::Result<bool> {
    let row: Option<(String, String, String)> = conn
        .query_row("SELECT sequence, contact_id, result FROM crm_touches WHERE id=?1", [touch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok();
    let Some((seq, contact, result)) = row.filter(|(s, c, _)| !s.is_empty() && !c.is_empty()) else { return Ok(false) };
    if marked_unreachable(&result) {
        let next = advance(conn, touch)?;
        tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, touch = %touch, planned = next.is_some(), measured = true, n_considered = 1,
            verdict = "crm_skip_unreachable_advanced", "a step skipped as unreachable moves the person on to their next step");
        if next.is_some() {
            return Ok(false);
        }
    }
    let Some((steps, _)) = steps_of(conn, &seq) else { return Ok(false) };
    let channels = entry_channels(&steps);
    if entry_step(conn, &contact, &channels).is_some() {
        return Ok(false);
    }
    let n = conn.execute("UPDATE crm_enrollments SET status='unreachable', updated=?3 WHERE sequence_id=?1 AND contact_id=?2 AND status='active'",
        rusqlite::params![&seq, &contact, now_secs()])?;
    if n > 0 {
        tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, touch = %touch, measured = true, n_considered = 1,
            verdict = "crm_enrollment_unreachable", "a skipped touch's person has no step they could start at; enroll them again once one is found");
    }
    Ok(n > 0)
}

/// After a touch is done: plan its sequence's next step, or finish the enrollment.
/// A step that waits for an accept the connect before it has not had is held
/// back alone: it is planned when the accept is recorded ([`on_accepted`]), and
/// the steps after it go on, due by their own `day` from this touch.
/// gtm-campaigns, 2026-12-12: holding everything after it meant nobody who had
/// not accepted ever got the sequence's emails (SEQ-29, SEQ-34: 1 accept of 28
/// connects). A step already planned (a DM planned on an accept) is passed over,
/// so it is never planned twice. When only held steps are left, the enrollment
/// stays active for the accept.
pub(crate) fn advance(conn: &rusqlite::Connection, touch: &str) -> rusqlite::Result<Option<String>> {
    let row: Option<(String, String, i64, String)> = conn
        .query_row("SELECT sequence, contact_id, step, assignee FROM crm_touches WHERE id=?1", [touch],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .ok();
    let Some((seq, contact, step, assignee)) = row else { return Ok(None) };
    if seq.is_empty() || contact.is_empty() || !enrolled(conn, &seq, &contact) {
        return Ok(None);
    }
    let steps = steps_of(conn, &seq).map(|(s, _)| s).unwrap_or_default();
    let mut n = step as usize + 1;
    let mut held: Option<usize> = None;
    while n <= steps.len() {
        if planned_step(conn, &seq, &contact, n) {
            n += 1;
        } else if waits_on_connection(conn, &steps, &seq, &contact, n) {
            held.get_or_insert(n);
            n += 1;
        } else if needs_address(steps[n - 1]["channel"].as_str().unwrap_or("")) && !reachable(conn, &contact, steps[n - 1]["channel"].as_str().unwrap_or("")) {
            // A step on a channel the person has no address for could never go
            // out (12-13: replan planned 15 SEQ-34 emails for people with no
            // email). It is passed over, like a held DM, and named in the log.
            // LinkedIn and X are left alone: the person can be found by name.
            tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, step = n, measured = true, n_considered = 1,
                verdict = "crm_sequence_step_unreachable", "step {n} is on a channel this person cannot be reached on; it is passed over");
            n += 1;
        } else {
            break;
        }
    }
    if let Some(h) = held {
        let past = n <= steps.len();
        tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, touch = %touch, step = h, next = n, measured = true, n_considered = 1,
            verdict = "crm_sequence_waiting_for_accept",
            "step {h} waits for its connect to be accepted and is planned when the accept is recorded; {}",
            if past { "the steps after it go on" } else { "no other step is left, so the enrollment stays active for the accept" });
        if !past {
            return Ok(None);
        }
    }
    let next = plan_next(conn, &seq, &contact, n, &assignee)?;
    if let Some(id) = &next {
        tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, touch = %id, step = n, measured = true, n_considered = 1,
            verdict = "crm_sequence_advanced", "the next step of a sequence is planned");
    }
    Ok(next)
}

/// A sent connect was accepted: plan the step after it when that step waits
/// for the accept, due its `day` days from now. Returns the planned touch, or
/// None when there is nothing waiting (not a sequence touch, the enrollment
/// ended, the next step does not wait, or it is already planned).
pub(crate) fn on_accepted(conn: &rusqlite::Connection, touch: &str) -> rusqlite::Result<Option<String>> {
    let row: Option<(String, String, i64, String, String)> = conn
        .query_row("SELECT sequence, contact_id, step, assignee, status FROM crm_touches WHERE id=?1 AND deleted IS NULL", [touch],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .ok();
    let Some((seq, contact, step, assignee, status)) = row else { return Ok(None) };
    // A finished enrollment still takes its held DM: the steps after it went on
    // without it (advance) and may all be done before the person accepts.
    if seq.is_empty() || contact.is_empty() || status != "done" || !(enrolled(conn, &seq, &contact) || finished(conn, &seq, &contact)) {
        return Ok(None);
    }
    let n = step as usize + 1;
    if !steps_of(conn, &seq).and_then(|(s, _)| s.get(n - 1).cloned()).is_some_and(|s| waits_for_accept(&s)) {
        return Ok(None);
    }
    if planned_step(conn, &seq, &contact, n) {
        return Ok(None);
    }
    let next = plan_next(conn, &seq, &contact, n, &assignee)?;
    if let Some(id) = &next {
        tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, touch = %id, accepted = %touch, step = n, measured = true, n_considered = 1,
            verdict = "crm_sequence_advanced_on_accept", "a connect was accepted and the step waiting for it is planned");
    }
    Ok(next)
}

fn finished(conn: &rusqlite::Connection, seq: &str, contact: &str) -> bool {
    conn.query_row("SELECT status='finished' FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [seq, contact], |r| r.get(0))
        .unwrap_or(false)
}

/// Step `n` (1-based) already has a touch for this person.
fn planned_step(conn: &rusqlite::Connection, seq: &str, contact: &str, n: usize) -> bool {
    conn.query_row("SELECT 1 FROM crm_touches WHERE sequence=?1 AND contact_id=?2 AND step=?3 AND deleted IS NULL",
        rusqlite::params![seq, contact, n as i64], |_| Ok(true))
        .unwrap_or(false)
}

/// Step `n` (1-based) cannot go out until a connect is accepted: it says so, or
/// it is a LinkedIn DM after a step that does. LinkedIn takes a DM only from a
/// connection, and a DM planned ahead of the accept stopped the sequence when
/// the accept came (SEQ-54, 2026-12-18).
fn waits_on_connection(conn: &rusqlite::Connection, steps: &[Value], seq: &str, contact: &str, n: usize) -> bool {
    let dm = steps[n - 1]["channel"] == "linkedin" && steps[n - 1]["action"] == "dm";
    (2..=n).any(|k| (k == n || dm) && waits_for_accept(&steps[k - 1]) && !connect_accepted(conn, seq, contact, k - 1))
}

/// The connect at step `n` (1-based) was accepted.
fn connect_accepted(conn: &rusqlite::Connection, seq: &str, contact: &str, n: usize) -> bool {
    conn.query_row("SELECT 1 FROM crm_touches WHERE sequence=?1 AND contact_id=?2 AND step=?3 AND deleted IS NULL AND accepted_at IS NOT NULL",
        rusqlite::params![seq, contact, n as i64], |_| Ok(true))
        .unwrap_or(false)
}

fn enrolled(conn: &rusqlite::Connection, seq: &str, contact: &str) -> bool {
    conn.query_row("SELECT status='active' FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [seq, contact], |r| r.get(0))
        .unwrap_or(false)
}

/// Clear an accept recorded by mistake and remove the unsent step it planned.
/// Returns the removed touches, or why nothing was changed: "not_found",
/// "not_accepted", or "step_sent" (that step already went out).
pub(crate) fn undo_accept(conn: &rusqlite::Connection, touch: &str) -> rusqlite::Result<Result<Vec<String>, &'static str>> {
    let row: Option<(String, String, i64, Option<i64>)> = conn
        .query_row("SELECT sequence, contact_id, step, accepted_at FROM crm_touches WHERE id=?1 AND deleted IS NULL", [touch],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .ok();
    let Some((seq, contact, step, accepted)) = row else { return Ok(Err("not_found")) };
    if accepted.is_none() {
        return Ok(Err("not_accepted"));
    }
    let n = step + 1;
    let waited = !seq.is_empty() && steps_of(conn, &seq).and_then(|(s, _)| s.get(step as usize).cloned()).is_some_and(|s| waits_for_accept(&s));
    let mut removed = vec![];
    if waited {
        let rows: Vec<(String, String)> = conn
            .prepare("SELECT id, status FROM crm_touches WHERE sequence=?1 AND contact_id=?2 AND step=?3 AND deleted IS NULL")?
            .query_map(rusqlite::params![seq, contact, n], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if rows.iter().any(|(_, s)| s == "done") {
            return Ok(Err("step_sent"));
        }
        for (id, _) in rows.into_iter().filter(|(_, s)| matches!(s.as_str(), "planned" | "drafted" | "approved")) {
            conn.execute("UPDATE crm_touches SET deleted=?2, updated=?2 WHERE id=?1", rusqlite::params![&id, now_secs()])?;
            removed.push(id);
        }
    }
    conn.execute("UPDATE crm_touches SET accepted_at=NULL, updated=?2 WHERE id=?1", rusqlite::params![touch, now_secs()])?;
    Ok(Ok(removed))
}

/// Plan step `n` (1-based) for a person, after the same checks as any touch
/// (the person may have opted out since, or another lane may have a touch open
/// on that channel). A refused step stops the sequence for them; no step left
/// finishes the enrollment.
fn plan_next(conn: &rusqlite::Connection, seq: &str, contact: &str, n: usize, assignee: &str) -> rusqlite::Result<Option<String>> {
    let mut n = n;
    loop {
        if let Some(open) = earlier_open(conn, seq, contact, n)? {
            tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, step = n, waits_for = %open, measured = true, n_considered = 1,
                verdict = "crm_sequence_step_waits_for_previous", "the next step is not planned: an earlier outward touch of this sequence is not done yet");
            return Ok(None);
        }
        let Some(next) = steps_of(conn, seq).and_then(|(s, _)| s.get(n - 1).cloned()) else { break };
        let (ch, ac) = (next["channel"].as_str().unwrap_or(""), next["action"].as_str().unwrap_or(""));
        let Some((verdict, why, existing)) = step_guard(conn, contact, ch, ac, seq, n) else { break };
        // A comment with no post to comment on is that step's problem, not the
        // person's: pass it over and go on. Stopping here stopped every SEQ-33
        // and SEQ-34 enrollment waiting on a connect (12-13: 8 at 06:16, 15 at
        // 11:06), and a stopped enrollment never gets the DM its accept plans.
        if verdict == "crm_touch_no_comment_target" {
            tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, step = n, measured = true, n_considered = 1,
                verdict = "crm_sequence_step_no_target_passed", "step {n} is a comment with no post to comment on; it is passed over");
            n += 1;
            continue;
        }
        conn.execute("UPDATE crm_enrollments SET status='stopped', updated=?3 WHERE sequence_id=?1 AND contact_id=?2", rusqlite::params![seq, contact, now_secs()])?;
        tracing::info!(target: "amux::crm", sequence = %seq, contact = %contact, step = n, refused_by = verdict, existing = %existing, measured = true, n_considered = 1,
            verdict = "crm_sequence_stopped_by_guard", "the next step was not planned and the sequence stopped for this person: {why}");
        return Ok(None);
    }
    let next = plan_step(conn, seq, contact, n, assignee, &format!("sequence:{seq}"))?;
    if next.is_none() {
        conn.execute("UPDATE crm_enrollments SET status='finished', updated=?3 WHERE sequence_id=?1 AND contact_id=?2", rusqlite::params![seq, contact, now_secs()])?;
    }
    Ok(next)
}

/// An earlier outward step of this person's sequence that is still open
/// (planned, drafted or approved, not yet done): step `n` waits for it, to be
/// planned and to be announced (gtm-engine, 2026-11-30: a follow-up must not
/// come due before the email it follows went out).
pub(crate) fn earlier_open(conn: &rusqlite::Connection, seq: &str, contact: &str, n: usize) -> rusqlite::Result<Option<String>> {
    if seq.is_empty() || contact.is_empty() || n <= 1 {
        return Ok(None);
    }
    let mut st = conn.prepare(
        "SELECT id, action FROM crm_touches WHERE sequence=?1 AND contact_id=?2 AND step<?3 AND deleted IS NULL \
         AND status IN ('planned','drafted','approved') ORDER BY step")?;
    let rows: Vec<(String, String)> = st
        .query_map(rusqlite::params![seq, contact, n as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows.into_iter().find(|(_, a)| outward(a)).map(|(id, _)| id))
}

/// A person wrote back: stop the sequences that stop on a reply, and honour a
/// request to stop. Returns how many open touches were skipped.
pub(crate) fn on_reply(conn: &rusqlite::Connection, contact: &str, text: &str) -> rusqlite::Result<usize> {
    let now = now_secs();
    let t = text.to_lowercase();
    if ["unsubscribe", "remove me", "stop emailing", "stop contacting", "take me off", "do not contact", "don't contact"].iter().any(|k| t.contains(k)) {
        let n = conn.execute("UPDATE crm_contacts SET unsubscribed_at=?2, updated=?2 WHERE id=?1 AND unsubscribed_at IS NULL", rusqlite::params![contact, now])?;
        if n > 0 {
            tracing::info!(target: "amux::crm", contact = %contact, measured = true, n_considered = 1, verdict = "crm_contact_unsubscribed_by_reply",
                "a reply asked to stop; the person is unsubscribed and nothing outward goes to them");
        }
    } else if autoreply_away(&t) {
        // An out-of-office autoreply is not the person writing back: their sequences go
        // on (SEQ-33, 12-16). Only after the opt-out check: a request to stop always counts.
        tracing::info!(target: "amux::crm", contact = %contact, measured = true, n_considered = 1, verdict = "crm_reply_autoreply_ignored",
            "an out-of-office autoreply is not a reply; the person's sequences go on");
        // Until they are back, when it says when.
        super::crm_seq_rules::on_away(conn, contact, text)?;
        return Ok(0);
    }
    let stopped = conn.execute(
        "UPDATE crm_touches SET status='skipped', result='stopped: they replied', updated=?2 WHERE contact_id=?1 AND deleted IS NULL \
         AND status IN ('planned','drafted','approved') AND sequence IN \
         (SELECT e.sequence_id FROM crm_enrollments e JOIN crm_sequences s ON s.id=e.sequence_id WHERE e.contact_id=?1 AND e.status='active' AND s.stop_on_reply=1)",
        rusqlite::params![contact, now],
    )?;
    // Pipeline: a reply to a sequence is a lead worth a deal. One per person
    // and sequence, unless an open deal already covers them.
    let replied_to: Vec<(String, String)> = conn
        .prepare("SELECT e.sequence_id, s.name FROM crm_enrollments e JOIN crm_sequences s ON s.id=e.sequence_id WHERE e.contact_id=?1 AND e.status='active'")?
        .query_map([contact], |r| Ok((r.get(0)?, r.get(1)?)))?
        .filter_map(Result::ok)
        .collect();
    super::crm_seq_rules::on_account_reply(conn, contact, &replied_to.iter().map(|r| r.0.clone()).collect::<Vec<_>>())?;
    for (seq, seq_name) in &replied_to {
        let account: String = conn.query_row("SELECT account_id FROM crm_contacts WHERE id=?1", [contact], |r| r.get(0)).unwrap_or_default();
        let open: bool = conn
            .query_row("SELECT 1 FROM crm_deals WHERE deleted IS NULL AND stage NOT IN ('won','lost') AND (contact_ids LIKE '%\"' || ?1 || '\"%' OR (?2<>'' AND account_id=?2)) LIMIT 1",
                [contact, account.as_str()], |_| Ok(true))
            .unwrap_or(false);
        if !open {
            // At lead until a worker reads the reply: a "no" is a reply too
            // (row 36). Its intent (crm_close.rs) moves the deal on.
            let id = super::crm_close::open_deal(conn, contact, "lead", "read their reply and record its intent", &format!("sequence:{seq}"), &format!("replied to {seq_name}"))?;
            conn.execute("UPDATE crm_deals SET external=?2 WHERE id=?1", rusqlite::params![&id, json!({ "sequence": seq }).to_string()])?;
            tracing::info!(target: "amux::crm", contact = %contact, deal = %id, sequence = %seq, measured = true, n_considered = 1,
                verdict = "crm_deal_from_reply", "a reply to a sequence opened a deal at lead, waiting for its intent");
        }
    }
    let ended = conn.execute(
        "UPDATE crm_enrollments SET status='replied', updated=?2 WHERE contact_id=?1 AND status='active' \
         AND sequence_id IN (SELECT id FROM crm_sequences WHERE stop_on_reply=1)",
        rusqlite::params![contact, now],
    )?;
    if ended > 0 {
        tracing::info!(target: "amux::crm", contact = %contact, sequences = ended, touches_skipped = stopped, measured = true, n_considered = ended,
            verdict = "crm_sequence_stopped_on_reply", "a reply stopped the person's sequences");
    }
    Ok(stopped)
}

/// A temporary out-of-office autoreply, from a lowercased "<subject>\n<body>": the
/// SUBJECT opens with a mail system's autoreply marker ("Automatic reply: ...") and
/// nothing says a long leave or a departure (those stop a sequence). Never judged from
/// the body: a person who writes "I'm on vacation, let's talk Tuesday" has replied.
/// An autoreply with another subject stops the sequence, the safe way to be wrong.
pub(crate) fn autoreply_away(t: &str) -> bool {
    let subject = t.lines().next().unwrap_or("").trim_start();
    let auto = ["automatic reply", "automatic response", "auto-reply", "auto reply", "autoreply", "out of office", "out-of-office", "ooo:"]
        .iter()
        .any(|k| subject.starts_with(k));
    let long = ["parental leave", "maternity", "paternity", "sabbatical", "no longer with", "no longer work", "has left", "left the company",
        "is no longer", "medical leave", "extended leave"]
        .iter()
        .any(|k| t.contains(k));
    auto && !long
}

/// The connect whose accept stopped this person instead of planning the step
/// waiting for it (the planner before 2026-12-18). The stop was written with the
/// accept, so the two times agree; a stop by hand does not carry that time, and
/// stays stopped.
fn stopped_by_accept(conn: &rusqlite::Connection, seq: &str, contact: &str) -> Option<String> {
    let (id, step): (String, i64) = conn
        .query_row("SELECT t.id, t.step FROM crm_enrollments e JOIN crm_touches t ON t.sequence=e.sequence_id AND t.contact_id=e.contact_id \
             WHERE e.sequence_id=?1 AND e.contact_id=?2 AND e.status='stopped' AND t.deleted IS NULL AND t.status='done' AND ABS(e.updated-t.accepted_at)<=1",
            [seq, contact], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok()?;
    let n = step as usize + 1;
    let waits = steps_of(conn, seq).and_then(|(s, _)| s.get(n - 1).cloned()).is_some_and(|s| waits_for_accept(&s));
    (waits && !planned_step(conn, seq, contact, n)).then_some(id)
}

/// Put a person back in a sequence that a reply stopped (a reply that turned out
/// not to need one): the enrollment is active again, the steps the reply skipped
/// are planned again, and a person with nothing open gets their next step
/// ([`replan`]). Also takes a person their own accept stopped
/// ([`stopped_by_accept`]), and plans the step that accept was for. Every send
/// keeps its usual approval.
async fn reopen(State(state): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let cid = body.get("contact_id").and_then(Value::as_str).unwrap_or("").to_string();
    if cid.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "contact_id is required", "code": "contact_id_required" }));
    }
    let out = std::sync::Arc::new(std::sync::Mutex::new((0usize, 0usize, Vec::<String>::new())));
    let slot = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let now = now_secs();
            if let Some(connect) = stopped_by_accept(conn, &id, &cid) {
                conn.execute("UPDATE crm_enrollments SET status='active', updated=?3 WHERE sequence_id=?1 AND contact_id=?2", rusqlite::params![&id, &cid, now])?;
                let planned: Vec<String> = on_accepted(conn, &connect)?.into_iter().collect();
                tracing::info!(target: "amux::crm", sequence = %id, contact = %cid, accepted = %connect, steps_planned = planned.len(),
                    measured = true, n_considered = 1, verdict = "crm_sequence_reopened_after_accept", "a person their accept had stopped is back in the sequence");
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = (1, 0, planned);
                return Ok(WriteOutcome { applied: true, events: vec![ev("crm_sequence", &id, MutationKind::Updated), ev("crm_contact", &cid, MutationKind::Updated)] });
            }
            let n = conn.execute("UPDATE crm_enrollments SET status='active', updated=?3 WHERE sequence_id=?1 AND contact_id=?2 AND status='replied'", rusqlite::params![&id, &cid, now])?;
            if n > 0 {
                let touches = conn.execute("UPDATE crm_touches SET status='planned', result='', updated=?3 WHERE sequence=?1 AND contact_id=?2 AND deleted IS NULL \
                     AND status='skipped' AND result='stopped: they replied'", rusqlite::params![&id, &cid, now])?;
                let planned = replan(conn, &id)?.0;
                tracing::info!(target: "amux::crm", sequence = %id, contact = %cid, touches_replanned = touches, steps_planned = planned.len(),
                    measured = true, n_considered = 1, verdict = "crm_sequence_reopened", "a reply-stopped person is back in the sequence");
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = (n, touches, planned);
            }
            Ok(WriteOutcome {
                applied: n > 0,
                events: if n > 0 { vec![ev("crm_sequence", &id, MutationKind::Updated), ev("crm_contact", &cid, MutationKind::Updated)] } else { vec![] },
            })
        })
        .await;
    let (n, touches, planned) = out.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match res {
        Ok(_) if n == 0 => err(StatusCode::CONFLICT, json!({ "error": "this person is not stopped by a reply, or by their own accept, in this sequence", "code": "crm_reopen_not_replied" })),
        Ok(_) => Json(json!({ "ok": true, "touches_replanned": touches, "steps_planned": planned })).into_response(),
        Err(e) => internal(e),
    }
}

/// A person booked a meeting (a /demo booking, logged as an inbound `meeting`
/// or a `booking` interaction): every active sequence they are in has done its job.
/// Their open sequence touches are skipped and the enrollments read `booked`,
/// whatever the sequence's stop_on_reply says. Returns (sequences, touches).
pub(crate) fn on_booking(conn: &rusqlite::Connection, contact: &str) -> rusqlite::Result<(usize, usize)> {
    let now = now_secs();
    let touches = conn.execute(
        "UPDATE crm_touches SET status='skipped', result='stopped: they booked a meeting', updated=?2 WHERE contact_id=?1 AND deleted IS NULL \
         AND status IN ('planned','drafted','approved') AND sequence IN (SELECT sequence_id FROM crm_enrollments WHERE contact_id=?1 AND status='active')",
        rusqlite::params![contact, now],
    )?;
    let sequences = conn.execute("UPDATE crm_enrollments SET status='booked', updated=?2 WHERE contact_id=?1 AND status='active'", rusqlite::params![contact, now])?;
    if sequences + touches > 0 {
        tracing::info!(target: "amux::crm", contact = %contact, sequences, touches_skipped = touches, measured = true, n_considered = sequences,
            verdict = "crm_sequence_stopped_on_booking", "a booked meeting stopped the person's sequences");
    }
    Ok((sequences, touches))
}

/// Everything a drafter needs to make a touch personal, in one read.
pub(crate) fn brief(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    let Some(person) = query_rows_json(conn, "SELECT * FROM crm_contacts WHERE id=?1 AND deleted IS NULL", &[&id as &dyn rusqlite::ToSql])?.into_iter().next() else {
        return Ok(None);
    };
    let account = person["account_id"].as_str().unwrap_or("").to_string();
    let company = if account.is_empty() { Value::Null } else {
        query_rows_json(conn, "SELECT * FROM crm_accounts WHERE id=?1", &[&account as &dyn rusqlite::ToSql])?.into_iter().next().unwrap_or(Value::Null)
    };
    let p = &[&id as &dyn rusqlite::ToSql, &account as &dyn rusqlite::ToSql];
    let channels = query_rows_json(conn,
        "SELECT id, owner_kind, kind, handle, url, watch, last_checked_at, last_changed_at, substr(last_items,1,1500) AS last_items_head FROM crm_channels \
         WHERE deleted IS NULL AND ((owner_kind='contact' AND owner_id=?1) OR (?2<>'' AND owner_kind='account' AND owner_id=?2))", p)?;
    let signals = query_rows_json(conn,
        "SELECT ts, json_extract(data,'$.kind') AS kind, json_extract(data,'$.summary') AS summary, json_extract(data,'$.url') AS url FROM session_events \
         WHERE type='crm.channel.changed' AND (json_extract(data,'$.owner_id')=?1 OR (?2<>'' AND json_extract(data,'$.owner_id')=?2)) ORDER BY id DESC LIMIT 10", p)?;
    let activity = query_rows_json(conn,
        "SELECT date, type, direction, subject, substr(notes,1,600) AS notes FROM crm_interactions WHERE contact_id=?1 ORDER BY created DESC LIMIT 15", &p[..1])?;
    let touches = query_rows_json(conn,
        "SELECT id, channel, action, status, sequence, step, due_date, substr(body,1,600) AS body, result FROM crm_touches WHERE contact_id=?1 AND deleted IS NULL ORDER BY created DESC LIMIT 15", &p[..1])?;
    let deals = query_rows_json(conn,
        "SELECT id, title, stage, amount, mrr_usd, next_step, asset_url, substr(notes,1,1500) AS notes, lost_reason FROM crm_deals WHERE deleted IS NULL AND (account_id=?2 AND ?2<>'' OR contact_ids LIKE '%\"' || ?1 || '\"%')", p)?;
    let sequences = query_rows_json(conn,
        "SELECT e.sequence_id, s.name, e.status, e.step FROM crm_enrollments e JOIN crm_sequences s ON s.id=e.sequence_id WHERE e.contact_id=?1", &p[..1])?;
    let campaigns = query_rows_json(conn,
        "SELECT DISTINCT c.id, c.name, c.goal, c.use_case, c.icp, c.asset_url, c.status FROM crm_enrollments e JOIN crm_sequences s ON s.id=e.sequence_id \
         JOIN crm_campaigns c ON c.id=s.campaign_id WHERE e.contact_id=?1 AND c.deleted IS NULL", &p[..1])?;
    let lookalikes = if account.is_empty() { vec![] } else { super::crm_accounts::lookalikes_of(conn, "account", &account)? };
    let replied = activity.iter().find(|a| a["direction"] == "in").cloned().unwrap_or(Value::Null);
    let voice = super::crm_voice::brief_voice(conn, &channels, &person)?;
    let can_reach = guard(conn, id, "email", "email", "", true).map(|(v, m, _)| json!({ "ok": false, "verdict": v, "why": m })).unwrap_or(json!({ "ok": true }));
    let held = super::crm::held_emails_for(person["email"].as_str().unwrap_or(""));
    Ok(Some(json!({
        "person": person, "company": company, "channels": channels, "signals": signals, "activity": activity, "last_inbound": replied, "held_emails": held,
        "touches": touches, "deals": deals, "sequences": sequences, "campaigns": campaigns, "lookalikes": lookalikes, "can_reach": can_reach, "voice": voice,
        "measured": true, "n_considered": activity.len() + touches.len() + signals.len(),
    })))
}

async fn brief_route(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> { Ok(brief(&*store.read()?, &id)?) }).await {
        Ok(Ok(Some(b))) => Json(b).into_response(),
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, json!({ "error": "not found" })),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

fn valid_steps(v: &Value) -> Result<String, String> {
    let steps = v.as_array().filter(|a| !a.is_empty()).ok_or("steps is a non-empty list of {day, channel, action, template?, assignee?, after?}")?;
    for (i, s) in steps.iter().enumerate() {
        let ch = s.get("channel").and_then(Value::as_str).unwrap_or("");
        let ac = s.get("action").and_then(Value::as_str).unwrap_or("");
        if !super::crm_agent::KINDS.contains(&ch) || !super::crm_agent::ACTIONS.contains(&ac) {
            return Err(format!("step {}: channel is one of {}; action one of {}", i + 1, super::crm_agent::KINDS.join(", "), super::crm_agent::ACTIONS.join(", ")));
        }
        if s.get("day").is_some_and(|d| d.as_i64().is_none_or(|d| d < 0)) {
            return Err(format!("step {}: day is a whole number of days after the previous step", i + 1));
        }
        if let Some(e) = s.get("template").and_then(Value::as_str).and_then(super::crm_seq_rules::template_error) {
            return Err(format!("step {}: {e}", i + 1));
        }
        super::crm_seq_rules::settle_variants(&mut s.clone(), i + 1, &std::collections::HashSet::new())?;
        if let Some(after) = s.get("after") {
            if after.as_str() != Some("accepted") {
                return Err(format!("step {}: after is \"accepted\" (wait for the LinkedIn connect before it to be accepted), or left out", i + 1));
            }
            let prev = i.checked_sub(1).map(|p| &steps[p]);
            if !prev.is_some_and(|p| p["channel"] == "linkedin" && p["action"] == "connect") {
                return Err(format!("step {}: after accepted needs the step right before it to be a linkedin connect", i + 1));
            }
        }
    }
    Ok(v.to_string())
}

async fn list_sequences(State(state): State<AppState>) -> Response {
    let store = state.store.clone();
    let r = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> {
        Ok(query_rows_json(&*store.read()?,
            "SELECT s.*, COALESCE((SELECT c.name FROM crm_campaigns c WHERE c.id=s.campaign_id AND c.deleted IS NULL),'') AS campaign_name, \
             (SELECT COUNT(*) FROM crm_enrollments e WHERE e.sequence_id=s.id) AS enrolled, \
             (SELECT COUNT(*) FROM crm_enrollments e WHERE e.sequence_id=s.id AND e.status='active') AS active, \
             (SELECT COUNT(*) FROM crm_enrollments e WHERE e.sequence_id=s.id AND e.status='replied') AS replied \
             FROM crm_sequences s WHERE s.deleted IS NULL ORDER BY s.created DESC", &[])?)
    })
    .await;
    match r {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

async fn create_sequence(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let name = body.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "name required" }));
    }
    let steps = match valid_steps(body.get("steps").unwrap_or(&Value::Null)) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
    };
    let source = source_of(&body, &headers);
    let s = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let assignee = { let a = s("assignee"); if a.is_empty() { source.strip_prefix("worker:").unwrap_or("").to_string() } else { a } };
    let goal = s("goal");
    let campaign = s("campaign_id");
    let stop = body.get("stop_on_reply").and_then(Value::as_bool).unwrap_or(true);
    let mailboxes = match super::crm_campaigns::mailboxes_of(body.get("mailboxes")) {
        Ok(m) => m.unwrap_or_else(|| "[]".into()),
        Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
    };
    let rules = match super::crm_seq_rules::rules_of(body.get("rules")) {
        Ok(r) => r.unwrap_or_default(),
        Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
    };
    let out: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            if !campaign.is_empty() && conn.query_row("SELECT 1 FROM crm_campaigns WHERE id=?1 AND deleted IS NULL", [&campaign], |_| Ok(())).is_err() {
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            let id = next_issue_id(conn, "SEQ")?;
            let steps = super::crm_seq_rules::settle_steps(conn, &id, &steps)?.unwrap_or_else(|_| steps.clone());
            super::crm_mailboxes::ensure(conn, &serde_json::from_str::<Vec<String>>(&mailboxes).unwrap_or_default())?;
            conn.execute(
                "INSERT INTO crm_sequences (id,name,goal,steps,stop_on_reply,assignee,source,created,updated,campaign_id,mailboxes,rules) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8,?9,?10,?11)",
                rusqlite::params![&id, &name, &goal, &steps, stop as i64, &assignee, &source, now_secs(), &campaign, &mailboxes, &rules],
            )?;
            *slot(&w) = Some(id.clone());
            Ok(WriteOutcome { applied: true, events: vec![ev("crm_sequence", &id, MutationKind::Created)] })
        })
        .await;
    match res {
        Ok(_) => match slot(&out).take() {
            Some(id) => (StatusCode::CREATED, Json(json!({ "id": id, "ok": true }))).into_response(),
            None => err(StatusCode::BAD_REQUEST, json!({ "error": "no campaign with that campaign_id", "code": "crm_campaign_not_found" })),
        },
        Err(e) => internal(e),
    }
}

/// A sequence with its enrollments and, per step, how its touches went and how
/// many people replied after it.
fn sequence_view(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    let Some(mut seq) = query_rows_json(conn, "SELECT * FROM crm_sequences WHERE id=?1 AND deleted IS NULL", &[&id as &dyn rusqlite::ToSql])?.into_iter().next() else {
        return Ok(None);
    };
    let steps: Vec<Value> = serde_json::from_str(seq["steps"].as_str().unwrap_or("[]")).unwrap_or_default();
    let enrollments = query_rows_json(conn,
        "SELECT e.*, c.name AS contact_name, c.email FROM crm_enrollments e LEFT JOIN crm_contacts c ON c.id=e.contact_id WHERE e.sequence_id=?1 ORDER BY e.created",
        &[&id as &dyn rusqlite::ToSql])?;
    let mut per_step = Vec::new();
    for n in 1..=steps.len() as i64 {
        let count = |st: &str| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM crm_touches WHERE sequence=?1 AND step=?2 AND status=?3 AND deleted IS NULL", rusqlite::params![id, n, st], |r| r.get(0)).unwrap_or(0)
        };
        let replied: i64 = conn
            .query_row("SELECT COUNT(*) FROM crm_enrollments WHERE sequence_id=?1 AND status='replied' AND step=?2", rusqlite::params![id, n], |r| r.get(0))
            .unwrap_or(0);
        let done = count("done");
        per_step.push(json!({ "step": n, "channel": steps[n as usize - 1]["channel"], "action": steps[n as usize - 1]["action"],
            "planned": count("planned"), "drafted": count("drafted"), "approved": count("approved"), "done": done,
            "skipped": count("skipped"), "failed": count("failed"), "replied": replied }));
    }
    let reached: i64 = conn
        .query_row("SELECT COUNT(DISTINCT contact_id) FROM crm_touches WHERE sequence=?1 AND status='done' AND deleted IS NULL", [id], |r| r.get(0))
        .unwrap_or(0);
    let replied = enrollments.iter().filter(|e| e["status"] == "replied").count() as i64;
    seq["steps"] = json!(steps);
    seq["rules"] = super::crm_seq_rules::rules(conn, id);
    seq["mailboxes"] = json!(serde_json::from_str::<Vec<String>>(seq["mailboxes"].as_str().unwrap_or("[]")).unwrap_or_default());
    // The addresses its email steps rotate across: its own, else its campaign's.
    seq["from_pool"] = json!(super::crm_mailboxes::sequence_pool(conn, id));
    let mut fq = std::collections::HashMap::new();
    fq.insert("sequence".to_string(), id.to_string());
    seq["funnel"] = super::crm_close::funnel(conn, &fq)?;
    seq["enrollments"] = json!(enrollments);
    seq["per_step"] = json!(per_step);
    // Reply rate over the people a touch actually reached; null until someone is reached.
    seq["reached"] = json!(reached);
    seq["reply_rate"] = if reached > 0 { json!((replied as f64 / reached as f64 * 1000.0).round() / 1000.0) } else { Value::Null };
    // The one approval that covers it (api/crm_seq_approval.rs).
    seq["approval"] = super::crm_seq_approval::summary(conn, id).unwrap_or(Value::Null);
    seq["measured"] = json!(true);
    seq["n_considered"] = json!(enrollments.len());
    Ok(Some(seq))
}

/// A share rounded to three places; null when nothing was counted under it.
fn share(n: i64, of: i64) -> Value {
    if of > 0 { json!((n as f64 / of as f64 * 1000.0).round() / 1000.0) } else { Value::Null }
}

/// Every person in a sequence by step: what happened to the touch for that
/// step, and per step how many were sent, bounced, replied, accepted.
///
/// Counted exactly as the mailbox pool counts a mailbox (crm_mailboxes::pool),
/// so the two views agree: sent is a touch marked done, bounced is the person's
/// bounced_at at or after that send, replied is an inbound interaction from
/// them at or after it. A reply after step 2 is also "after" step 1, as it is
/// for a mailbox. Opens and clicks have no pixel or redirect behind them, so
/// they are null with "not_tracked" rather than a 0 nobody measured.
fn sequence_progress(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    let Some((name, steps_json)) = conn
        .query_row("SELECT name, steps FROM crm_sequences WHERE id=?1 AND deleted IS NULL", [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .ok()
    else {
        return Ok(None);
    };
    let steps: Vec<Value> = serde_json::from_str(&steps_json).unwrap_or_default();
    // People: everyone enrolled, then anyone with a touch in it who is not.
    let mut people: Vec<(String, Value)> = Vec::new();
    let mut idx: std::collections::HashMap<String, usize> = Default::default();
    for e in query_rows_json(conn,
        "SELECT e.contact_id, e.status, e.step, e.created, e.paused_until, e.paused_why, COALESCE(c.name,'') AS name, COALESCE(c.email,'') AS email, c.bounced_at \
         FROM crm_enrollments e LEFT JOIN crm_contacts c ON c.id=e.contact_id WHERE e.sequence_id=?1 ORDER BY e.created, e.contact_id",
        &[&id as &dyn rusqlite::ToSql])?
    {
        let cid = e["contact_id"].as_str().unwrap_or("").to_string();
        idx.insert(cid.clone(), people.len());
        people.push((cid.clone(), json!({ "contact_id": cid, "name": e["name"], "email": e["email"], "enrollment": e["status"],
            "at_step": e["step"], "enrolled_at": e["created"], "paused_until": super::crm_seq_rules::person_paused(conn, id, &cid).map(|p| p.0), "paused_why": e["paused_why"], "bounced_at": e["bounced_at"], "steps": {} })));
    }
    // One touch per person per step: the one that went out if any did, else the newest.
    let touches = query_rows_json(conn,
        "SELECT t.id, t.contact_id, t.step, t.variant, t.channel, t.action, t.status, t.done_at, t.mailbox, t.sent_subject, t.send_via, t.result, t.accepted_at, t.due_date, \
         COALESCE(c.name,'') AS name, COALESCE(c.email,'') AS email, c.bounced_at, \
         (SELECT MIN(i.created) FROM crm_interactions i WHERE i.contact_id=t.contact_id AND i.direction='in' AND t.done_at IS NOT NULL AND i.created>=t.done_at) AS replied_at \
         FROM crm_touches t LEFT JOIN crm_contacts c ON c.id=t.contact_id WHERE t.sequence=?1 AND t.deleted IS NULL \
         ORDER BY t.contact_id, t.step, (t.status='done') DESC, t.updated DESC, t.id DESC",
        &[&id as &dyn rusqlite::ToSql])?;
    let n_touches = touches.len();
    let mut max_step = steps.len() as i64;
    for t in touches {
        let cid = t["contact_id"].as_str().unwrap_or("").to_string();
        let step = t["step"].as_i64().unwrap_or(0);
        max_step = max_step.max(step);
        let i = *idx.entry(cid.clone()).or_insert_with(|| {
            people.push((cid.clone(), json!({ "contact_id": cid, "name": t["name"], "email": t["email"], "enrollment": Value::Null,
                "at_step": Value::Null, "enrolled_at": Value::Null, "bounced_at": t["bounced_at"], "steps": {} })));
            people.len() - 1
        });
        let key = step.to_string();
        if people[i].1["steps"].get(&key).is_some() {
            continue;
        }
        let status = t["status"].as_str().unwrap_or("");
        let (channel, action) = (t["channel"].as_str().unwrap_or(""), t["action"].as_str().unwrap_or(""));
        let sent = status == "done" && t["done_at"].is_i64();
        let email = channel == "email";
        let bounced = sent && email && matches!((t["bounced_at"].as_i64(), t["done_at"].as_i64()), (Some(b), Some(d)) if b >= d);
        let replied = sent && !t["replied_at"].is_null();
        people[i].1["steps"][key] = json!({
            "touch_id": t["id"], "variant": t["variant"], "channel": channel, "action": action, "status": status, "due_date": t["due_date"], "result": t["result"],
            "sent": sent, "sent_at": if sent { t["done_at"].clone() } else { Value::Null },
            "mailbox": if t["mailbox"].as_str().unwrap_or("").is_empty() { Value::Null } else { t["mailbox"].clone() },
            "subject": t["sent_subject"], "send_via": t["send_via"],
            "delivered": if email && sent { json!(!bounced) } else { Value::Null },
            "bounced": bounced,
            "opened": Value::Null, "opened_reason": "not_tracked",
            "clicked": Value::Null, "clicked_reason": "not_tracked",
            "replied": replied, "replied_at": if replied { t["replied_at"].clone() } else { Value::Null },
            "connect_sent": sent && action == "connect",
            "accepted": action == "connect" && !t["accepted_at"].is_null(),
            "accepted_at": if action == "connect" { t["accepted_at"].clone() } else { Value::Null },
            "dm_sent": sent && action == "dm",
        });
    }
    let enrolled = people.len() as i64;
    let mut per_step = Vec::new();
    for n in 1..=max_step {
        let key = n.to_string();
        let cells: Vec<&Value> = people.iter().filter_map(|(_, p)| p["steps"].get(&key)).collect();
        let c = |f: &dyn Fn(&Value) -> bool| cells.iter().filter(|x| f(x)).count() as i64;
        let flag = |k: &'static str| move |x: &Value| x[k] == json!(true);
        let st = |s: &'static str| move |x: &Value| x["status"] == s;
        let sent = c(&flag("sent"));
        let email_sent = c(&|x: &Value| x["sent"] == json!(true) && x["channel"] == "email");
        let (bounced, replied, connects, accepted) = (c(&flag("bounced")), c(&flag("replied")), c(&flag("connect_sent")), c(&flag("accepted")));
        let def = steps.get(n as usize - 1);
        per_step.push(json!({
            "step": n, "channel": def.map(|s| s["channel"].clone()).unwrap_or(Value::Null), "action": def.map(|s| s["action"].clone()).unwrap_or(Value::Null),
            "enrolled": enrolled, "touched": cells.len(),
            "planned": c(&st("planned")), "drafted": c(&st("drafted")), "approved": c(&st("approved")), "skipped": c(&st("skipped")), "failed": c(&st("failed")),
            "sent": sent, "email_sent": email_sent, "delivered": email_sent - bounced, "bounced": bounced, "replied": replied,
            "connects_sent": connects, "accepted": accepted, "dms_sent": c(&flag("dm_sent")),
            "opened": Value::Null, "clicked": Value::Null,
            "bounce_rate": share(bounced, email_sent), "reply_rate": share(replied, sent), "accept_rate": share(accepted, connects),
        }));
    }
    let replied_people = people.iter().filter(|(_, p)| p["steps"].as_object().is_some_and(|m| m.values().any(|x| x["replied"] == json!(true)))).count() as i64;
    let reached = people.iter().filter(|(_, p)| p["steps"].as_object().is_some_and(|m| m.values().any(|x| x["sent"] == json!(true)))).count() as i64;
    Ok(Some(json!({
        "id": id, "name": name, "steps": steps, "people": people.into_iter().map(|(_, p)| p).collect::<Vec<_>>(), "per_step": per_step,
        "totals": { "enrolled": enrolled, "reached": reached, "replied": replied_people, "reply_rate": share(replied_people, reached) },
        "not_tracked": { "opened": "not_tracked", "clicked": "not_tracked",
            "why": "No open pixel or link redirect is in the email amux sends, so opens and clicks are not measured. They read null, never 0." },
        "definitions": { "sent": "touch marked done", "bounced": "the person's bounce recorded at or after the send (email only)",
            "replied": "an inbound message from the person at or after the send", "accepted": "the LinkedIn connect was accepted" },
        "measured": true, "n_considered": n_touches, "n_people": enrolled,
    })))
}

async fn progress_route(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let store = state.store.clone();
    let sid = id.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> { Ok(sequence_progress(&*store.read()?, &sid)?) }).await {
        Ok(Ok(Some(v))) => {
            tracing::info!(target: "amux::crm", sequence = %id, people = v["n_people"].as_i64().unwrap_or(0), measured = true,
                n_considered = v["n_considered"].as_i64().unwrap_or(0), verdict = "crm_sequence_progress_read", "a sequence's per-person progress was read");
            Json(v).into_response()
        }
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, json!({ "error": "no such sequence", "measured": false, "n_considered": 0, "why_unmeasured": "sequence not found" })),
        Ok(Err(e)) => {
            tracing::warn!(target: "amux::crm", sequence = %id, error = %e, measured = false, n_considered = 0, verdict = "crm_sequence_progress_unreadable", "a sequence's progress could not be read");
            internal(e)
        }
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

/// Step `step`'s template filled for one person: what the planned touch would
/// start as. `contact` empty means the first person enrolled; with nobody
/// enrolled the placeholders stay as written.
fn preview(conn: &rusqlite::Connection, seq: &str, step: usize, contact: &str, variant: &str) -> Option<Value> {
    let (steps, _) = steps_of(conn, seq)?;
    let st = steps.get(step.checked_sub(1)?)?.clone();
    let who: String = if contact.is_empty() {
        conn.query_row("SELECT contact_id FROM crm_enrollments WHERE sequence_id=?1 ORDER BY created LIMIT 1", [seq], |r| r.get(0)).unwrap_or_default()
    } else {
        contact.to_string()
    };
    let template = super::crm_seq_rules::template_of(&st, variant);
    let template = template.as_str();
    let body = if who.is_empty() { template.to_string() } else { fill(conn, &super::crm_campaigns::fill_campaign(conn, template, seq, &who), &who) };
    let name: String = conn.query_row("SELECT name FROM crm_contacts WHERE id=?1", [&who], |r| r.get(0)).unwrap_or_default();
    Some(json!({ "step": step, "channel": st["channel"], "action": st["action"], "contact_id": who, "contact_name": name, "body": body,
        "from_pool": super::crm_mailboxes::sequence_pool(conn, seq), "drafted_by_worker": template.is_empty() }))
}

/// The template fields that are empty for this person, so the text would read
/// with a hole in it ("as  you might like this").
fn empty_fields(conn: &rusqlite::Connection, template: &str, seq: &str, contact: &str) -> Vec<String> {
    // What is left once conditions and fallbacks are worked out is what is sent.
    let template = &without_plain(conn, template, contact);
    let custom = super::crm_seq_rules::custom_fields(template).into_iter().map(|f| format!("{{{f}}}"));
    ["{first_name}", "{name}", "{company}", "{role}", "{signal}", "{campaign}", "{deal}", "{next_step}", "{asset_url}"]
        .into_iter()
        .map(str::to_string)
        .filter(|f| template.contains(f.as_str()))
        .chain(custom)
        .filter(|f| {
            let v = fill(conn, &super::crm_campaigns::fill_campaign(conn, f, seq, contact), contact);
            v.trim().is_empty() || v == **f
        })
        .collect()
}

/// A template with its conditions and fallbacks worked out for a person and its
/// plain fields left as written.
fn without_plain(conn: &rusqlite::Connection, template: &str, contact: &str) -> String {
    super::crm_seq_rules::resolve(template, &|f| {
        let field = format!("{{{f}}}");
        let v = fill(conn, &field, contact);
        if v == field { String::new() } else { v }
    })
}

/// One person in a sequence, step by step: the message each step sent, will
/// send, or would send, as they read it (owner, 2026-12-18: "inspect and see
/// what each contact receives at each stage").
///
/// What happened comes from [`sequence_progress`], so this view and the grid
/// never disagree. The text is the touch's own when one is planned; before that
/// it is what [`plan_step`] would write today, in its order: their own copy,
/// the draft carried on them, the template. `state` is one of `sent`, `failed`,
/// `skipped`, `scheduled` (approved), `needs_approval`, `to_write` (a worker
/// writes it), `upcoming`, `waits_for_accept`, `unreachable`, `not_sent` (the
/// person stopped before it).
fn sequence_person(conn: &rusqlite::Connection, seq: &str, contact: &str) -> rusqlite::Result<Option<Value>> {
    let Some(prog) = sequence_progress(conn, seq)? else { return Ok(None) };
    let Some(person) = prog["people"].as_array().and_then(|p| p.iter().find(|x| x["contact_id"] == contact)).cloned() else { return Ok(None) };
    let steps = prog["steps"].as_array().cloned().unwrap_or_default();
    let n_steps = prog["per_step"].as_array().map_or(0, Vec::len);
    let who = query_rows_json(conn,
        "SELECT c.name, c.email, c.role, COALESCE(NULLIF(a.name,''), c.company) AS company FROM crm_contacts c LEFT JOIN crm_accounts a ON a.id=c.account_id WHERE c.id=?1",
        &[&contact as &dyn rusqlite::ToSql])?.into_iter().next().unwrap_or_else(|| json!({}));
    let pool = super::crm_mailboxes::sequence_pool(conn, seq);
    let live = matches!(person["enrollment"].as_str(), Some("active"));
    let last_planned = person["steps"].as_object().and_then(|m| m.keys().filter_map(|k| k.parse::<usize>().ok()).max()).unwrap_or(0);
    let mut out = Vec::new();
    // The subject a follow-up with none of its own goes under, and the day the
    // next step counts from (None once a date cannot be known).
    let mut thread_subject = String::new();
    let mut base: Option<chrono::NaiveDate> = None;
    let mut last_mailbox = String::new();
    for n in 1..=n_steps {
        let def = steps.get(n - 1).cloned().unwrap_or_else(|| json!({}));
        let cell = person["steps"].get(n.to_string()).cloned();
        let field = |k: &str| cell.as_ref().and_then(|c| c[k].as_str()).filter(|x| !x.is_empty()).or_else(|| def[k].as_str()).unwrap_or("").to_string();
        let (channel, action) = (field("channel"), field("action"));
        let email = channel == "email";
        // The text they were given; before that, every text they may be.
        let given = cell.as_ref().and_then(|c| c["variant"].as_str()).unwrap_or("").to_string();
        let tested: Vec<String> = super::crm_seq_rules::variants(&def).into_iter().map(|v| v.0).collect();
        let template = super::crm_seq_rules::template_of(&def, &given);
        let mut due = String::new();
        let mut estimated = false;
        let mut empty: Vec<String> = vec![];
        let (mut from_sender, mut held) = (false, String::new());
        let (state, source, text);
        if let Some(c) = &cell {
            let tid = c["touch_id"].as_str().unwrap_or("");
            let (body, thread, reason): (String, String, String) = conn
                .query_row("SELECT body, sent_thread, seq_held_reason FROM crm_touches WHERE id=?1", [tid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap_or_default();
            due = c["due_date"].as_str().unwrap_or("").to_string();
            state = match c["status"].as_str().unwrap_or("") {
                "done" => "sent",
                "approved" => "scheduled",
                "drafted" => "needs_approval",
                "skipped" => "skipped",
                "failed" => "failed",
                _ if body.is_empty() && outward(&action) => "to_write",
                _ => "upcoming",
            };
            from_sender = !thread.is_empty();
            held = reason;
            // Still the template's words: name the fields that filled empty.
            if state != "sent" && !template.is_empty() && body == fill(conn, &super::crm_campaigns::fill_campaign(conn, &template, seq, contact), contact) {
                empty = empty_fields(conn, &template, seq, contact);
            }
            source = "message";
            text = body;
            if let Some(m) = c["mailbox"].as_str() {
                last_mailbox = m.to_string();
            }
            base = match c["sent_at"].as_i64().filter(|_| state == "sent") {
                Some(t) => chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&chrono::Local).date_naive()),
                None => due.parse().ok(),
            };
        } else {
            let own = copy_for(conn, seq, contact, n).0;
            let carried = carried_draft(conn, contact, seq, &channel, &action).map(|d| d.1);
            (source, text) = match (own, carried) {
                (Some(t), _) => ("own_copy", t),
                (None, Some(t)) => ("own_draft", t),
                (None, None) => {
                    empty = empty_fields(conn, &template, seq, contact);
                    ("template", fill(conn, &super::crm_campaigns::fill_campaign(conn, &template, seq, contact), contact))
                }
            };
            let waits = waits_for_accept(&def) && !(n > 1 && connect_accepted(conn, seq, contact, n - 1));
            state = if needs_address(&channel) && !reachable(conn, contact, &channel) {
                "unreachable"
            } else if waits && person["enrollment"].as_str().is_some_and(|e| matches!(e, "active" | "finished")) {
                "waits_for_accept"
            } else if !live || n < last_planned {
                "not_sent"
            } else if text.is_empty() && outward(&action) {
                "to_write"
            } else {
                "upcoming"
            };
            // Each step is planned `day` days after the one before it is done.
            if matches!(state, "upcoming" | "to_write") {
                base = base.and_then(|b| b.checked_add_signed(chrono::Duration::days(def["day"].as_i64().unwrap_or(0))));
                let today = chrono::Local::now().date_naive();
                base = base.map(|b| b.max(today));
                if let Some(b) = base {
                    due = b.format("%Y-%m-%d").to_string();
                    estimated = true;
                }
            }
        }
        let (subject, body) = if email {
            let (own, body) = super::crm_mailboxes::split_subject(&text);
            let sent = cell.as_ref().and_then(|c| c["subject"].as_str()).unwrap_or("").to_string();
            let subject = match own {
                _ if !sent.is_empty() => sent,
                Some(x) => x,
                None if thread_subject.is_empty() || text.is_empty() => String::new(),
                None if thread_subject.to_lowercase().starts_with("re:") => thread_subject.clone(),
                None => format!("Re: {thread_subject}"),
            };
            if !subject.is_empty() && !matches!(state, "skipped" | "failed" | "not_sent" | "unreachable") {
                thread_subject = subject.clone();
            }
            (subject, body)
        } else {
            (String::new(), text.clone())
        };
        // amux's own sender adds the unsubscribe line and the inbox's signature.
        // An email sent some other way is shown with neither.
        let adds = email && !body.trim().is_empty() && (state != "sent" || from_sender);
        let footer = if adds && !body.contains(super::crm_email::UNSUBSCRIBE_FOOTER) { super::crm_email::UNSUBSCRIBE_FOOTER } else { "" };
        let from: Vec<String> = match cell.as_ref().and_then(|c| c["mailbox"].as_str()) {
            _ if !email => vec![],
            Some(m) => vec![m.to_string()],
            None if state == "sent" => vec![],
            None if !last_mailbox.is_empty() => vec![last_mailbox.clone()],
            None => pool.clone(),
        };
        let reply: Option<String> = cell.as_ref().and_then(|c| c["replied_at"].as_i64()).and_then(|t| {
            conn.query_row("SELECT notes FROM crm_interactions WHERE contact_id=?1 AND direction='in' AND created>=?2 ORDER BY created LIMIT 1",
                rusqlite::params![contact, t], |r| r.get::<_, String>(0)).ok()
        });
        let c = cell.unwrap_or_else(|| json!({}));
        out.push(json!({
            "step": n, "channel": channel, "action": action, "state": state, "source": source,
            "subject": subject, "body": body, "footer": footer, "signature": adds, "empty_fields": empty,
            "from": from, "to": if email { who["email"].clone() } else { Value::Null },
            "day": def["day"], "after": def["after"], "due_date": due, "due_estimated": estimated,
            "variant": given, "variants": tested,
            "touch_id": c["touch_id"], "sent_at": c["sent_at"], "result": c["result"], "held": held,
            "bounced": c["bounced"] == json!(true), "accepted_at": c["accepted_at"], "replied_at": c["replied_at"], "reply": reply,
        }));
    }
    Ok(Some(json!({
        "sequence": seq, "sequence_name": prog["name"], "contact_id": contact, "name": who["name"], "email": who["email"], "role": who["role"], "company": who["company"],
        "enrollment": person["enrollment"], "enrolled_at": person["enrolled_at"],
        "paused_until": person["paused_until"], "paused_why": person["paused_why"], "steps": out, "measured": true, "n_considered": n_steps,
    })))
}

async fn person_route(State(state): State<AppState>, Path((id, contact)): Path<(String, String)>) -> Response {
    let store = state.store.clone();
    let (sid, cid) = (id.clone(), contact.clone());
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> { Ok(sequence_person(&*store.read()?, &sid, &cid)?) }).await {
        Ok(Ok(Some(v))) => Json(v).into_response(),
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, json!({ "error": "this person is not in this sequence", "measured": false, "n_considered": 0, "why_unmeasured": "no enrollment and no touch of theirs in it" })),
        Ok(Err(e)) => {
            tracing::warn!(target: "amux::crm", sequence = %id, contact = %contact, error = %e, measured = false, n_considered = 0,
                verdict = "crm_sequence_person_unreadable", "what a person receives from a sequence could not be read");
            internal(e)
        }
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

#[derive(serde::Deserialize, Default)]
struct PreviewQuery {
    #[serde(default)]
    step: Option<usize>,
    #[serde(default)]
    contact: Option<String>,
    #[serde(default)]
    variant: Option<String>,
}

async fn preview_route(State(state): State<AppState>, Path(id): Path<String>, axum::extract::Query(q): axum::extract::Query<PreviewQuery>) -> Response {
    let store = state.store.clone();
    let (step, contact, variant) = (q.step.unwrap_or(1), q.contact.unwrap_or_default(), q.variant.unwrap_or_default());
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> { Ok(preview(&*store.read()?, &id, step, &contact, &variant)) }).await {
        Ok(Ok(Some(v))) => Json(v).into_response(),
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, json!({ "error": "no such sequence or step" })),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

async fn get_sequence(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> { Ok(sequence_view(&*store.read()?, &id)?) }).await {
        Ok(Ok(Some(v))) => Json(v).into_response(),
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, json!({ "error": "not found" })),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

async fn patch_sequence(State(state): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let steps = match body.get("steps") {
        Some(v) => match valid_steps(v) {
            Ok(s) => Some(s),
            Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
        },
        None => None,
    };
    let s = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_string);
    let (name, goal, assignee) = (s("name"), s("goal"), s("assignee"));
    // "" takes the sequence out of its campaign; an id must be a live campaign.
    let campaign = s("campaign_id").map(|c| c.trim().to_string());
    let stop = body.get("stop_on_reply").and_then(Value::as_bool);
    let mailboxes = match super::crm_campaigns::mailboxes_of(body.get("mailboxes")) {
        Ok(m) => m,
        Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
    };
    let rules = match super::crm_seq_rules::rules_of(body.get("rules")) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
    };
    let unsettled: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let uw = unsettled.clone();
    let missing = Arc::new(Mutex::new(false));
    let mw = missing.clone();
    let res = state
        .store
        .write_async(move |conn| {
            if let Some(c) = campaign.as_deref().filter(|c| !c.is_empty()) {
                if conn.query_row("SELECT 1 FROM crm_campaigns WHERE id=?1 AND deleted IS NULL", [c], |_| Ok(())).is_err() {
                    *slot(&mw) = true;
                    return Ok(WriteOutcome { applied: false, events: vec![] });
                }
            }
            if let Some(m) = &mailboxes {
                super::crm_mailboxes::ensure(conn, &serde_json::from_str::<Vec<String>>(m).unwrap_or_default())?;
            }
            let steps = match &steps {
                Some(s) => match super::crm_seq_rules::settle_steps(conn, &id, s)? {
                    Ok(s) => Some(s),
                    Err(e) => {
                        *slot(&uw) = Some(e);
                        return Ok(WriteOutcome { applied: false, events: vec![] });
                    }
                },
                None => None,
            };
            let n = conn.execute(
                "UPDATE crm_sequences SET name=COALESCE(?2,name), goal=COALESCE(?3,goal), steps=COALESCE(?4,steps), assignee=COALESCE(?5,assignee), \
                 stop_on_reply=COALESCE(?6,stop_on_reply), campaign_id=COALESCE(?8,campaign_id), mailboxes=COALESCE(?9,mailboxes), rules=COALESCE(?10,rules), updated=?7 WHERE id=?1 AND deleted IS NULL",
                rusqlite::params![&id, name, goal, steps, &assignee, stop.map(|b| b as i64), now_secs(), campaign, mailboxes, rules],
            )?;
            let mut events = if n > 0 { vec![ev("crm_sequence", &id, MutationKind::Updated)] } else { vec![] };
            // A NEW ASSIGNEE TAKES THE OPEN TOUCHES TOO (gtm-campaigns, 12-10):
            // SEQ-34 was reassigned to amux, and its 10 sequence-approved LinkedIn
            // connects still named gtm-campaigns, which had stopped, so nobody
            // typed them. Done, failed and skipped touches keep who did them.
            if let (true, Some(a)) = (n > 0, assignee.as_deref().filter(|a| !a.trim().is_empty())) {
                let moved = conn.execute(
                    "UPDATE crm_touches SET assignee=?2, updated=?3 WHERE sequence=?1 AND deleted IS NULL \
                     AND status IN ('planned','drafted','approved') AND assignee<>?2",
                    rusqlite::params![&id, a, now_secs()],
                )?;
                if moved > 0 {
                    tracing::info!(target: "amux::crm", sequence = %id, assignee = %a, moved, measured = true, n_considered = moved,
                        verdict = "crm_sequence_assignee_carried", "a sequence's new assignee takes its open touches");
                    events.push(ev("crm_touch", "", MutationKind::Updated));
                }
            }
            if n > 0 && campaign.is_some() {
                events.push(ev("crm_campaign", "", MutationKind::Updated));
            }
            Ok(WriteOutcome { applied: n > 0, events })
        })
        .await;
    if let Some(e) = slot(&unsettled).take() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": e }));
    }
    if *slot(&missing) {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "no campaign with that campaign_id", "code": "crm_campaign_not_found" }));
    }
    match res {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}

async fn delete_sequence(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let res = state
        .store
        .write_async(move |conn| {
            let now = now_secs();
            let n = conn.execute("UPDATE crm_sequences SET deleted=?2, updated=?2 WHERE id=?1 AND deleted IS NULL", rusqlite::params![&id, now])?;
            conn.execute("UPDATE crm_enrollments SET status='stopped', updated=?2 WHERE sequence_id=?1 AND status='active'", rusqlite::params![&id, now])?;
            conn.execute("UPDATE crm_touches SET status='skipped', result='sequence deleted', updated=?2 WHERE sequence=?1 AND status IN ('planned','drafted','approved')", rusqlite::params![&id, now])?;
            Ok(WriteOutcome { applied: n > 0, events: if n > 0 { vec![ev("crm_sequence", &id, MutationKind::Deleted)] } else { vec![] } })
        })
        .await;
    match res {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}


/// Why a person may never be enrolled again (owner, 11-30, MSG-121582: "exhausted,
/// replied, bounced or unsubscribed never enrolled again, including from a later
/// RB2B visit"): a finished (exhausted) or replied enrollment in any sequence,
/// a bounce, or an unsubscribe. (verdict, why)
pub(crate) fn done_with(conn: &rusqlite::Connection, contact: &str) -> Option<(&'static str, String)> {
    let (unsub, bounced): (Option<i64>, Option<i64>) = conn
        .query_row("SELECT unsubscribed_at, bounced_at FROM crm_contacts WHERE id=?1", [contact], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap_or((None, None));
    if unsub.is_some() {
        return Some(("crm_enroll_refused_unsubscribed", "they unsubscribed".into()));
    }
    if bounced.is_some() {
        return Some(("crm_enroll_refused_bounced", "their email bounced".into()));
    }
    let prior: Option<(String, String)> = conn
        .query_row("SELECT status, sequence_id FROM crm_enrollments WHERE contact_id=?1 AND status IN ('replied','finished') ORDER BY CASE status WHEN 'replied' THEN 0 ELSE 1 END LIMIT 1",
            [contact], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok();
    match prior {
        Some((st, s)) if st == "replied" => Some(("crm_enroll_refused_replied", format!("they replied to {s}"))),
        Some((_, s)) => Some(("crm_enroll_refused_exhausted", format!("they finished {s} with no reply (exhausted)"))),
        None => None,
    }
}

/// [`enroll_people`], where `skip` names channels a person does not enter on
/// (an RB2B visitor Instantly already emailed starts at LinkedIn).
pub(crate) fn enroll_people_skipping(conn: &rusqlite::Connection, seq: &str, ids: &[String], by: &str, cohort: &str, signal: &str, skip: &[String]) -> rusqlite::Result<Option<Value>> {
    enroll_people_with(conn, seq, ids, by, cohort, signal, skip, &std::collections::HashMap::new())
}

/// [`enroll_people_skipping`], where `copies` holds each person's own text per
/// step (contact id to the stored `{"1": text, ...}`), kept on the enrollment.
#[allow(clippy::too_many_arguments)]
pub(crate) fn enroll_people_with(conn: &rusqlite::Connection, seq: &str, ids: &[String], by: &str, cohort: &str, signal: &str, skip: &[String],
    copies: &std::collections::HashMap<String, String>) -> rusqlite::Result<Option<Value>> {
    let Some((steps, _)) = steps_of(conn, seq) else { return Ok(None) };
    let first_day = steps.first().and_then(|s| s.get("day")).and_then(Value::as_i64).unwrap_or(0);
    let channels = entry_channels(&steps);
    let (mut enrolled, mut skipped) = (Vec::new(), Vec::new());
    let worker = by.strip_prefix("worker:").unwrap_or("");
    let rules = super::crm_seq_rules::rules(conn, seq);
    for cid in ids {
        let exists: bool = conn.query_row("SELECT 1 FROM crm_contacts WHERE id=?1 AND deleted IS NULL", [cid], |_| Ok(true)).unwrap_or(false);
        if !exists {
            skipped.push(json!({ "contact_id": cid, "verdict": "not_found" }));
            continue;
        }
        let already: Option<String> = conn.query_row("SELECT status FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [seq, cid], |r| r.get(0)).ok();
        // `unreachable` is an enrollment whose touch was skipped because the
        // person could not be reached (skip_touch below): they can come back
        // once an address is found.
        if let Some(st) = already.filter(|st| st != "unreachable") {
            skipped.push(json!({ "contact_id": cid, "verdict": "already_enrolled", "status": st }));
            continue;
        }
        if let Some((verdict, why)) = done_with(conn, cid) {
            tracing::info!(target: "amux::crm", sequence = %seq, contact = %cid, measured = true, n_considered = 1, verdict, "not enrolled: {why}");
            skipped.push(json!({ "contact_id": cid, "verdict": verdict, "why": why }));
            continue;
        }
        if let Some((verdict, why)) = super::crm_seq_rules::enroll_refusal(conn, seq, &rules, cid) {
            tracing::info!(target: "amux::crm", sequence = %seq, contact = %cid, measured = true, n_considered = 1, verdict, "not enrolled: {why}");
            skipped.push(json!({ "contact_id": cid, "verdict": verdict, "why": why }));
            continue;
        }
        // gtm-engine, 2026-11-25: SEQ-5 refused three people with no LinkedIn
        // whose next steps were an email and a letter. A person starts at the
        // first step they can be reached on, due on step 1's day; a later
        // offline step never counts (entry_step).
        let entry: Vec<String> = channels.iter().map(|c| if skip.contains(c) { String::new() } else { c.clone() }).collect();
        let Some(k) = entry_step(conn, cid, &entry) else {
            let mut uniq: Vec<String> = channels.iter().enumerate().filter(|(i, ch)| *i == 0 || !offline(ch)).map(|(_, ch)| ch.clone()).collect();
            uniq.dedup();
            let why = format!("no address or channel for a step they could start at ({}); a later post or event step is never a first contact. Enroll them again once one is found", uniq.join(", "));
            tracing::info!(target: "amux::crm", sequence = %seq, contact = %cid, measured = true, n_considered = 1,
                verdict = "crm_touch_no_channel", "{why}");
            skipped.push(json!({ "contact_id": cid, "verdict": "crm_touch_no_channel", "why": why }));
            continue;
        };
        let (ch, ac) = (steps[k]["channel"].as_str().unwrap_or(""), steps[k]["action"].as_str().unwrap_or(""));
        if let Some((v, why, existing)) = step_guard(conn, cid, ch, ac, seq, k + 1) {
            skipped.push(json!({ "contact_id": cid, "verdict": v, "why": why, "existing": existing }));
            continue;
        }
        let now = now_secs();
        conn.execute("DELETE FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2 AND status='unreachable'", rusqlite::params![seq, cid])?;
        let copy = copies.get(cid).cloned().unwrap_or_default();
        let copy = if copy.is_empty() { copy } else {
            let steps = steps_of(conn, seq).map(|(s, _)| s).unwrap_or_default();
            super::analytics::links::tag_copy(conn, &copy, cid, seq, |n| {
                let g = |k: &str| steps.get(n.wrapping_sub(1)).and_then(|s| s[k].as_str()).unwrap_or("").to_string();
                (g("channel"), g("action"))
            })
        };
        conn.execute("INSERT INTO crm_enrollments (sequence_id,contact_id,enrolled_by,created,updated,cohort,signal,copy) VALUES (?1,?2,?3,?4,?4,?5,?6,?7)",
            rusqlite::params![seq, cid, by, now, cohort, signal, &copy])?;
        let touch = plan_step_due(conn, seq, cid, k + 1, Some(first_day), worker, &format!("sequence:{seq}"))?;
        if k > 0 {
            tracing::info!(target: "amux::crm", sequence = %seq, contact = %cid, step = k + 1, unreachable = %channels[..k].join(","), measured = true, n_considered = 1,
                verdict = "crm_sequence_entered_later", "this person cannot be reached on the first step(s); they start at the first step they can be");
        }
        enrolled.push(json!({ "contact_id": cid, "touch_id": touch, "step": k + 1, "skipped_steps": channels[..k] }));
    }
    tracing::info!(target: "amux::crm", sequence = %seq, enrolled = enrolled.len(), skipped = skipped.len(), measured = true, n_considered = ids.len(),
        verdict = "crm_sequence_enrolled", "people enrolled in a sequence");
    Ok(Some(json!({ "ok": true, "enrolled": enrolled, "skipped": skipped, "n_considered": ids.len() })))
}

async fn enroll(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let by = source_of(&json!({}), &headers);
    let out: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let mut ids: Vec<String> = body.get("contact_ids").and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
            // A paused campaign takes nobody, and makes nobody (land review F1).
            if let Some(why) = super::crm_campaigns::enroll_refusal(conn, &id) {
                tracing::info!(target: "amux::crm", sequence = %id, measured = true, n_considered = 1, verdict = "crm_campaign_not_active", "an enrollment was refused: {why}");
                *slot(&w) = Some(json!({ "error": why, "code": "crm_campaign_not_active" }));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            // PREVIEW (mxp-brand-a-day, 12-08): the owner clicked Enroll on
            // SEQ-30 to test it on himself and a grade filter enrolled 20 outside
            // prospects into a "this is a test" sequence. A preview names who a
            // filter or id list would add and writes nothing; the dashboard asks
            // with that list and then enrolls exactly those ids.
            let preview = body.get("preview").and_then(Value::as_bool) == Some(true);
            if preview && body.get("people").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
                *slot(&w) = Some(json!({ "error": "a preview takes contact_ids or a filter, not people rows (those create contacts)", "code": "preview_people" }));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            // People by email with their own copy, as an Instantly lead upload.
            let mut copies = std::collections::HashMap::new();
            let (mut made, mut invalid) = (0usize, Vec::new());
            for row in body.get("people").and_then(Value::as_array).cloned().unwrap_or_default() {
                let copy = match copy_of(row.get("copy")) {
                    Ok(c) => c,
                    Err(e) => {
                        invalid.push(json!({ "row": row.get("email").or(row.get("contact_id")).cloned().unwrap_or(Value::Null), "verdict": "bad_copy", "why": e }));
                        continue;
                    }
                };
                match person_of(conn, &row, &by)? {
                    Ok((cid, new)) => {
                        made += new as usize;
                        if !copy.is_empty() {
                            copies.insert(cid.clone(), copy);
                        }
                        if !ids.contains(&cid) {
                            ids.push(cid);
                        }
                    }
                    Err(why) => invalid.push(json!({ "row": row.get("email").cloned().unwrap_or(Value::Null), "verdict": "bad_person", "why": why })),
                }
            }
            if let Some(f) = body.get("filter").filter(|f| f.is_object()) {
                let g = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let limit = f.get("limit").and_then(Value::as_i64).unwrap_or(25).clamp(1, 500);
                let mut q = conn.prepare(
                    "SELECT c.id FROM crm_contacts c WHERE c.deleted IS NULL \
                     AND (?1='' OR instr(?1, c.icp_grade) > 0 AND c.icp_grade<>'') AND (?2='' OR c.status=?2) AND (?3='' OR c.source=?3) \
                     AND (?4='' OR EXISTS (SELECT 1 FROM crm_tags t WHERE t.contact_id=c.id AND t.tag=?4)) \
                     AND NOT EXISTS (SELECT 1 FROM crm_enrollments e WHERE e.sequence_id=?5 AND e.contact_id=c.id) \
                     ORDER BY c.icp_grade='' , c.icp_grade, c.updated DESC LIMIT ?6")?;
                let found: Vec<String> = q.query_map(rusqlite::params![g("grade").to_uppercase(), g("status"), g("source"), g("tag"), &id, limit], |r| r.get(0))?
                    .filter_map(Result::ok).collect();
                ids.extend(found);
            }
            // Everyone a saved view or a list holds who is not in it yet, in its order.
            let from = body.get("from").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if !from.is_empty() {
                let limit = body.get("limit").and_then(Value::as_u64).unwrap_or(25).clamp(1, 500) as usize;
                match super::crm_model::people_in(conn, &from)? {
                    Ok(p) => {
                        let fresh: Vec<String> = p.into_iter().filter(|c| !ids.contains(c) && conn.query_row("SELECT 1 FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [&id, c], |_| Ok(())).is_err()).take(limit).collect();
                        ids.extend(fresh);
                    }
                    Err(e) => {
                        *slot(&w) = Some(json!({ "error": e, "code": "bad_from" }));
                        return Ok(WriteOutcome { applied: false, events: vec![] });
                    }
                }
            }
            if ids.is_empty() {
                *slot(&w) = Some(json!({ "error": "send contact_ids or a filter that matches someone", "code": "nobody" }));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            if preview {
                let mut who = Vec::new();
                for cid in &ids {
                    if let Ok((name, company, email)) = conn.query_row(
                        "SELECT COALESCE(name,''), COALESCE(company,''), COALESCE(email,'') FROM crm_contacts WHERE id=?1 AND deleted IS NULL",
                        [cid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
                    {
                        who.push(json!({ "contact_id": cid, "name": name, "company": company, "email": email,
                            "already_enrolled": enrolled(conn, &id, cid) }));
                    }
                }
                tracing::info!(target: "amux::crm", sequence = %id, would_add = who.len(), measured = true, n_considered = ids.len(),
                    verdict = "crm_enroll_previewed", "an enrollment was previewed; nobody was enrolled");
                *slot(&w) = Some(json!({ "ok": true, "preview": true, "sequence": id, "would_enroll": who, "n_considered": ids.len() }));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            // A cohort tags this batch for the funnel (GET /api/crm/funnel?group=cohort).
            let cohort = body.get("cohort").and_then(Value::as_str).unwrap_or("").trim().to_string();
            // The signal that put them on the list (a hire, a funding round, a new
            // location, a missing role): the funnel splits by it (group=signal).
            let signal = body.get("signal").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
            let mut v = enroll_people_with(conn, &id, &ids, &by, &cohort, &signal, &[], &copies)?;
            if let Some(v) = v.as_mut() {
                v["people_made"] = json!(made);
                if let Some(sk) = v["skipped"].as_array_mut() {
                    sk.extend(invalid);
                }
            }
            let applied = v.as_ref().and_then(|v| v["enrolled"].as_array()).is_some_and(|a| !a.is_empty()) || made > 0;
            *slot(&w) = Some(v.unwrap_or(json!({ "error": "not found", "code": "not_found" })));
            Ok(WriteOutcome { applied, events: if applied { vec![ev("crm_sequence", &id, MutationKind::Updated), ev("crm_touch", "", MutationKind::Created)] } else { vec![] } })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let v = slot(&out).take().unwrap_or(Value::Null);
    match v.get("code").and_then(Value::as_str) {
        Some("not_found") => err(StatusCode::NOT_FOUND, v),
        Some(_) => err(StatusCode::BAD_REQUEST, v),
        None => Json(v).into_response(),
    }
}

async fn stop(State(state): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let cid = body.get("contact_id").and_then(Value::as_str).unwrap_or("").to_string();
    let res = state
        .store
        .write_async(move |conn| {
            let now = now_secs();
            let n = conn.execute("UPDATE crm_enrollments SET status='stopped', updated=?3 WHERE sequence_id=?1 AND contact_id=?2 AND status='active'", rusqlite::params![&id, &cid, now])?;
            conn.execute("UPDATE crm_touches SET status='skipped', result='stopped', updated=?3 WHERE sequence=?1 AND contact_id=?2 AND status IN ('planned','drafted','approved')", rusqlite::params![&id, &cid, now])?;
            Ok(WriteOutcome { applied: n > 0, events: if n > 0 { vec![ev("crm_sequence", &id, MutationKind::Updated), ev("crm_contact", &cid, MutationKind::Updated)] } else { vec![] } })
        })
        .await;
    match res {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}

/// Plan the next step for every active person in a sequence who has no open
/// touch, as if their last done touch had just been marked done. Recovery for
/// enrollments the planner left with nothing planned: on 12-12 a DM waiting on
/// an accept held back every later step (5bac5d6cf fixed the planner), and the
/// people already held behind it would never move by themselves, because the
/// planner runs only when a touch is marked done. Plans only; every send keeps
/// its usual approval. Returns what it planned and whom it considered.
/// What [`replan`] planned (touch ids) and how many active people it considered.
type Replanned = (Vec<String>, usize);

pub(crate) fn replan(conn: &rusqlite::Connection, seq: &str) -> rusqlite::Result<Replanned> {
    let people: Vec<String> = conn
        .prepare("SELECT contact_id FROM crm_enrollments WHERE sequence_id=?1 AND status='active' ORDER BY contact_id")?
        .query_map([seq], |r| r.get(0))?
        .filter_map(Result::ok)
        .collect();
    let mut planned = vec![];
    for contact in &people {
        let open: bool = conn
            .query_row("SELECT 1 FROM crm_touches WHERE sequence=?1 AND contact_id=?2 AND deleted IS NULL AND status IN ('planned','drafted','approved') LIMIT 1",
                [seq, contact.as_str()], |_| Ok(true))
            .unwrap_or(false);
        if open {
            continue;
        }
        // The last step that went out, or that was skipped as unreachable
        // (marked_unreachable); any other skip plans nothing.
        let last: Option<String> = conn
            .prepare("SELECT id, status, result FROM crm_touches WHERE sequence=?1 AND contact_id=?2 AND deleted IS NULL AND status IN ('done','skipped') ORDER BY step DESC")?
            .query_map([seq, contact.as_str()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
            .filter_map(Result::ok)
            .find(|(_, st, res)| st == "done" || marked_unreachable(res))
            .map(|(id, _, _)| id);
        if let Some(t) = last {
            planned.extend(advance(conn, &t)?);
        }
    }
    tracing::info!(target: "amux::crm", sequence = %seq, planned = planned.len(), measured = true, n_considered = people.len(),
        verdict = "crm_sequence_replanned", "active people with nothing planned had their next step planned from their last done touch");
    Ok((planned, people.len()))
}

async fn replan_route(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let out: Arc<Mutex<Option<Replanned>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let r = replan(conn, &id)?;
            let applied = !r.0.is_empty();
            *slot(&w) = Some(r);
            Ok(WriteOutcome { applied, events: if applied { vec![ev("crm_sequence", &id, MutationKind::Updated)] } else { vec![] } })
        })
        .await;
    match res {
        Ok(_) => {
            let (planned, n) = slot(&out).take().unwrap_or_default();
            Json(json!({ "ok": true, "planned": planned, "n_considered": n, "measured": true })).into_response()
        }
        Err(e) => internal(e),
    }
}

/// Companies with no domain get the one their people's work email shares, so
/// their website can be watched and lookalikes found (the first cohort's five
/// companies had none, 2026-11-24). Only a domain no other company holds.
pub(crate) fn fill_domains(conn: &rusqlite::Connection) -> rusqlite::Result<usize> {
    let rows: Vec<(String, String)> = conn
        .prepare(
            "SELECT a.id, lower(substr(c.email, instr(c.email,'@')+1)) AS d FROM crm_accounts a JOIN crm_contacts c ON c.account_id=a.id AND c.deleted IS NULL \
             WHERE a.deleted IS NULL AND a.domain='' AND c.email LIKE '%@%.%' GROUP BY a.id, d ORDER BY a.id, COUNT(*) DESC",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .filter_map(Result::ok)
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut n = 0;
    for (acct, d) in rows {
        if !seen.insert(acct.clone()) || super::crm_signups::is_free_mail(&d) {
            continue;
        }
        let taken: bool = conn.query_row("SELECT 1 FROM crm_accounts WHERE lower(domain)=?1 AND deleted IS NULL", [&d], |_| Ok(true)).unwrap_or(false);
        if taken {
            continue;
        }
        n += conn.execute("UPDATE crm_accounts SET domain=?2, website=CASE WHEN website='' THEN 'https://' || ?2 ELSE website END, updated=?3 WHERE id=?1 AND domain=''",
            rusqlite::params![&acct, &d, now_secs()])?;
    }
    if n > 0 {
        tracing::info!(target: "amux::crm", n, measured = true, n_considered = seen.len(), verdict = "crm_account_domain_from_email", "companies got a domain from their people's work email");
    }
    Ok(n)
}

static DUE: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// Open touches whose day has come, each announced once as crm.touch.due.
pub(crate) fn take_due(conn: &rusqlite::Connection, today: &str) -> rusqlite::Result<Vec<Value>> {
    let rows = query_rows_json(conn,
        "SELECT t.id, t.contact_id, COALESCE(c.name,'') AS contact_name, COALESCE(a.name,'') AS account_name, t.channel, t.action, t.status, \
         t.sequence, t.step, t.due_date, t.assignee FROM crm_touches t LEFT JOIN crm_contacts c ON c.id=t.contact_id LEFT JOIN crm_accounts a ON a.id=c.account_id \
         WHERE t.deleted IS NULL AND t.status IN ('planned','drafted','approved') AND t.due_date<>'' AND t.due_date<=?1 AND t.due_announced_at IS NULL \
         AND NOT EXISTS (SELECT 1 FROM crm_sequences s JOIN crm_campaigns cp ON cp.id=s.campaign_id WHERE s.id=t.sequence AND cp.deleted IS NULL AND cp.status IN ('paused','done')) \
         AND NOT EXISTS (SELECT 1 FROM crm_sequences s WHERE s.id=t.sequence AND s.paused_at IS NOT NULL) \
         AND NOT EXISTS (SELECT 1 FROM crm_enrollments e WHERE e.sequence_id=t.sequence AND e.contact_id=t.contact_id AND e.paused_until>?1) \
         ORDER BY t.due_date LIMIT 200",
        &[&today as &dyn rusqlite::ToSql])?;
    let now = now_secs();
    let mut out = Vec::new();
    for mut r in rows {
        let id = r["id"].as_str().unwrap_or("").to_string();
        // Not announced while the step before it has not gone out; it is
        // announced on a later tick, once that one is done.
        let step = r["step"].as_i64().unwrap_or(0).max(0) as usize;
        if let Some(open) = earlier_open(conn, r["sequence"].as_str().unwrap_or(""), r["contact_id"].as_str().unwrap_or(""), step)? {
            tracing::info!(target: "amux::crm", touch = %id, step, waits_for = %open, measured = true, n_considered = 1,
                verdict = "crm_sequence_step_waits_for_previous", "a due step is not announced: an earlier outward touch of its sequence is not done yet");
            continue;
        }
        conn.execute("UPDATE crm_touches SET due_announced_at=?2 WHERE id=?1", rusqlite::params![&id, now])?;
        let cid = r["contact_id"].as_str().unwrap_or("").to_string();
        // An email in a campaign with a sending pool is sent by the CRM itself
        // (runtime_jobs/crm_sender.rs) once approved.
        let pooled = r["channel"].as_str() == Some("email") && conn.query_row(
            "SELECT c.mailboxes FROM crm_sequences s JOIN crm_campaigns c ON c.id=s.campaign_id WHERE s.id=?1",
            [r["sequence"].as_str().unwrap_or("")], |x| x.get::<_, String>(0)).map(|m| m.len() > 2).unwrap_or(false);
        r["next"] = json!(match (r["status"].as_str(), pooled) {
            (Some("planned"), true) => "draft it: read the brief, then amux crm draft <id> --stdin, starting the first email with a line Subject: ...; the owner approves it and the CRM sends it from the pool",
            (Some("planned"), false) => "draft it: read the brief, then amux crm draft <id> --stdin; the owner approves it",
            (Some("drafted"), _) => "waiting for the owner's approval in the CRM tab (To approve), or for its sequence's one approval",
            (_, true) => "approved: the CRM sends it from the pool in the send window; nothing to do",
            _ => "approved: run amux crm window <id> as you start (it opens the browser window for its site), do it, then amux crm done <id>",
        });
        if !cid.is_empty() {
            r["brief_url"] = json!(format!("/api/crm/contacts/{cid}/brief"));
        }
        out.push(r);
    }
    Ok(out)
}

pub(crate) async fn announce_due(state: &AppState) {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let res = state
        .store
        .write_async(move |conn| {
            fill_domains(conn)?;
            let d = take_due(conn, &today)?;
            let applied = !d.is_empty();
            *slot(&DUE) = d;
            Ok(WriteOutcome { applied, events: vec![] })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(target: "amux::crm", error = %e, measured = false, n_considered = 0, verdict = "crm_touch_due_unreadable", "due touches could not be read");
        return;
    }
    let due = std::mem::take(&mut *slot(&DUE));
    if !due.is_empty() {
        tracing::info!(target: "amux::crm", n = due.len(), measured = true, n_considered = due.len(), verdict = "crm_touch_due_emitted", "touches whose day has come");
    }
    for d in due {
        super::crm_agent::emit(state, "crm.touch.due", d).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::standing_approvals::tests::{call, test_state};

    async fn app_with_people() -> (Router, AppState, Vec<String>) {
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(crate::api::crm_agent::routes()).merge(routes()).with_state(state.clone());
        let owner = [("authorization", "Bearer owner-secret")];
        let mut ids = vec![];
        for (n, e, g) in [("Ada Lovelace", "ada@acme.io", "A"), ("Bo Chen", "bo@beta.io", "B"), ("Cy Dee", "cy@gamma.io", "D")] {
            let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": n, "email": e, "company": "Acme", "icp_grade": g, "role": "CTO"}))).await;
            ids.push(p["id"].as_str().unwrap().to_string());
        }
        (app, state, ids)
    }

    // Owner, 12-10: no person gets the same or overlapping first touch from two
    // sequences, under any contact id or a plus-address alias; steps of one
    // sequence do not refuse each other; the owner's connected accounts are seeds.
    #[tokio::test]
    async fn a_first_touch_is_refused_when_another_sequence_already_reached_the_person() {
        let (app, state, _) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let mut ids = vec![];
        for (n, e, l) in [("Dee One", "unconnected.dee@delta.io", ""), ("Dee Alias", "Unconnected.Dee+news@delta.io", ""),
                          ("Lin Kd", "", "https://www.linkedin.com/in/lin-kd/"), ("Lin Again", "", "https://uk.linkedin.com/in/lin-kd?x=1"),
                          ("Seed Owner", "seed@owner.io", "")] {
            let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": n, "email": e, "linkedin": l}))).await;
            ids.push(p["id"].as_str().unwrap().to_string());
        }
        let got: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
        let g = got.clone();
        state.store.write_async(move |conn| {
            let now = now_secs();
            // (id, contact, channel, action, sequence, step, status)
            for (t, who, ch, ac, seq, step, st) in [
                ("TCH-901", 0, "email", "email", "SEQ-A", 1, "done"),
                ("TCH-902", 2, "linkedin", "connect", "SEQ-A", 1, "done"),
                ("TCH-903", 4, "email", "email", "SEQ-A", 1, "done"),
                ("TCH-904", 0, "email", "email", "SEQ-A", 2, "approved"),
                ("TCH-910", 1, "email", "email", "SEQ-B", 1, "approved"),
                ("TCH-911", 4, "email", "email", "SEQ-B", 1, "approved"),
                ("TCH-920", 3, "linkedin", "connect", "SEQ-C", 1, "approved"),
                ("TCH-930", 0, "linkedin", "connect", "SEQ-A", 1, "approved"),
            ] {
                conn.execute("INSERT INTO crm_touches (id, contact_id, channel, action, sequence, step, status, done_at, created, updated) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)",
                    rusqlite::params![t, &ids[who], ch, ac, seq, step, st, if st == "done" { Some(now) } else { None }, now])?;
            }
            let r = |t: &str| repeat_first_touch(conn, t).map(|r| r.0.to_string());
            *g.lock().unwrap() = vec![
                r("TCH-910"), // B to the plus-address alias of a person A emailed: refused
                r("TCH-920"), // C's connect to the same LinkedIn slug under another id and URL form: refused
                r("TCH-911"), // the owner's own connected address is a seed: allowed
                r("TCH-904"), // A's own step 2: a follow-up is not a first touch
                r("TCH-930"), // A's connect to a person A already emailed, though B queued the alias first: A owns the conversation
            ];
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let got = got.lock().unwrap().clone();
        let repeat = Some("crm_touch_repeat".to_string());
        assert_eq!(got, vec![repeat.clone(), repeat, None, None, None], "{got:?}");
        assert_eq!(person_keys("J.Doe+x@GoogleMail.com", "https://www.linkedin.com/in/J-Doe/?a=1"), ("jdoe@gmail.com".to_string(), "j-doe".to_string()));
    }

    // gtm-engine, 2026-11-30: a person's next step is neither planned nor
    // announced (crm.touch.due) while an earlier outward step is not done.
    #[tokio::test]
    async fn a_step_waits_until_the_outward_touch_before_it_is_done() {
        let (app, state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "gtm")];
        let (_, sq) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "two emails", "steps": [
            {"day": 0, "channel": "email", "action": "email"}, {"day": 0, "channel": "email", "action": "email"}]}))).await;
        let seq = sq["id"].as_str().unwrap().to_string();
        let ada = ids[0].clone();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ada]}))).await;
        let first = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let (s2, a2, t2) = (seq.clone(), ada.clone(), today.clone());
        // Step 2 already planned beside an open step 1 (planned by hand, or by
        // an older server): it is not announced, and planning it again is refused.
        type Seen = (Option<String>, Vec<Value>, Option<String>);
        let out: std::sync::Arc<std::sync::Mutex<Seen>> = std::sync::Arc::new(std::sync::Mutex::new((None, vec![], None)));
        let o = out.clone();
        state.store.write_async(move |c| {
            let early = plan_next(c, &s2, &a2, 2, "")?;
            let second = plan_step(c, &s2, &a2, 2, "", "test")?;
            let due = take_due(c, &t2)?;
            *o.lock().unwrap() = (early, due, second);
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let (early, due, second) = std::mem::take(&mut *out.lock().unwrap());
        assert!(early.is_none(), "step 2 is not planned while step 1 is open");
        let second = second.expect("planned by hand for the test");
        let announced: Vec<&str> = due.iter().filter_map(|d| d["id"].as_str()).collect();
        assert_eq!(announced, vec![first.as_str()], "only step 1 is announced: {due:?}");

        // Step 1 goes out: step 2 is announced on the next tick.
        call(&app, "POST", &format!("/touches/{first}/approve"), &owner, None).await;
        let (st, _) = call(&app, "POST", &format!("/touches/{first}/done"), &w, Some(json!({"result": "sent"}))).await;
        assert_eq!(st, StatusCode::OK);
        let o = out.clone();
        state.store.write_async(move |c| {
            let due = take_due(c, &today)?;
            o.lock().unwrap().1 = due;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let due = std::mem::take(&mut out.lock().unwrap().1);
        assert!(due.iter().any(|d| d["id"] == second.as_str()), "step 2 is announced once step 1 is done: {due:?}");
    }

    // Owner, 2026-12-02: "fully replace instantly ... look at how gtm-campaigns
    // uses instantly as success criteria". gtm-campaigns loads each lead with
    // the copy written for that person for every step (subject1, email1..3)
    // and activating the campaign is the owner's one approval for all of it.
    #[tokio::test]
    async fn people_load_by_email_with_their_own_copy_and_one_approval_covers_every_step() {
        let (app, _state, _) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "gtm-campaigns")];
        let (_, sq) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "three emails", "steps": [
            {"day": 0, "channel": "email", "action": "email"}, {"day": 7, "channel": "email", "action": "email"},
            {"day": 7, "channel": "email", "action": "email", "template": "Hi {first_name}, last note."}]}))).await;
        let seq = sq["id"].as_str().unwrap().to_string();
        let (st, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"people": [
            {"email": "Max@Hollywood.io", "first_name": "Max", "last_name": "Ray", "company_name": "Hollywood", "title": "VP",
             "copy": [{"subject": "assets", "body": "Max, the metadata for all 96 files is below."}, "Max, Thursday at 2 works?"]},
            {"email": "ada@acme.io", "copy": {"1": "Subject: hi\n\nAda, a note."}},
            {"email": "not an address", "copy": ["x"]},
            {"email": "zed@z.io", "copy": {"one": "x"}}]}))).await;
        assert_eq!(st, StatusCode::OK, "{e}");
        assert_eq!(e["people_made"], 1, "Max is new; Ada is matched by email: {e}");
        assert_eq!(e["enrolled"].as_array().unwrap().len(), 2, "{e}");
        let verdicts: Vec<&str> = e["skipped"].as_array().unwrap().iter().filter_map(|k| k["verdict"].as_str()).collect();
        assert_eq!(verdicts, vec!["bad_person", "bad_copy"], "{e}");
        let max_touch = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        let max = e["enrolled"][0]["contact_id"].as_str().unwrap().to_string();
        let (_, p) = call(&app, "GET", &format!("/contacts/{max}"), &w, None).await;
        assert_eq!((p["name"].as_str(), p["company"].as_str(), p["email"].as_str(), p["role"].as_str()), (Some("Max Ray"), Some("Hollywood"), Some("max@hollywood.io"), Some("VP")), "{p}");
        let (_, all) = call(&app, "GET", &format!("/touches?contact_id={max}"), &w, None).await;
        let t = all.as_array().unwrap().iter().find(|x| x["id"] == max_touch.as_str()).cloned().expect("step 1 touch");
        assert_eq!((t["status"].as_str(), t["body"].as_str()), (Some("drafted"), Some("Subject: assets\n\nMax, the metadata for all 96 files is below.")), "{t}");

        // One approval: step 1, and step 2 as written.
        let (st, a) = call(&app, "POST", &format!("/touches/{max_touch}/approve"), &owner, None).await;
        assert_eq!(st, StatusCode::OK, "{a}");
        assert_eq!(a["touch"]["later_steps_approved"], 1, "{a}");
        // A worker cannot approve, so a worker's copy is never approved by itself.
        let (st, _) = call(&app, "POST", &format!("/touches/{max_touch}/approve"), &w, None).await;
        assert_ne!(st, StatusCode::OK);
        let (st, _) = call(&app, "POST", &format!("/touches/{max_touch}/done"), &w, Some(json!({"result": "sent"}))).await;
        assert_eq!(st, StatusCode::OK);
        let (_, all) = call(&app, "GET", &format!("/touches?contact_id={max}"), &w, None).await;
        let step2 = all.as_array().unwrap().iter().find(|x| x["step"] == 2).cloned().expect("step 2 planned");
        assert_eq!((step2["status"].as_str(), step2["body"].as_str()), (Some("approved"), Some("Max, Thursday at 2 works?")), "{step2}");
        let in7 = (chrono::Local::now().date_naive() + chrono::Duration::days(7)).format("%Y-%m-%d").to_string();
        assert_eq!(step2["due_date"].as_str(), Some(in7.as_str()), "it still waits its 7 days");
        // Step 3 has no copy of Max's: the template is drafted for the owner to approve.
        let s2 = step2["id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{s2}/done"), &w, Some(json!({"result": "sent"}))).await;
        let (_, all) = call(&app, "GET", &format!("/touches?contact_id={max}"), &w, None).await;
        let step3 = all.as_array().unwrap().iter().find(|x| x["step"] == 3).cloned().expect("step 3 planned");
        assert_eq!((step3["status"].as_str(), step3["body"].as_str()), (Some("drafted"), Some("Hi Max, last note.")), "{step3}");

        // Ada's copy has only step 1, so approving it approves nothing later.
        let ada_touch = e["enrolled"][1]["touch_id"].as_str().unwrap().to_string();
        let (_, a) = call(&app, "POST", &format!("/touches/{ada_touch}/approve"), &owner, None).await;
        assert_eq!(a["touch"]["later_steps_approved"], 0, "{a}");
    }

    // Owner, 2026-12-01 (Apollo screenshots): a sequence spans the alternative
    // domains and rotates its email across them, with no campaign needed.
    #[tokio::test]
    async fn a_sequence_rotates_email_across_its_own_from_addresses_and_previews_a_step() {
        let (app, state, ids) = app_with_people().await;
        let w = [("x-amux-session", "amux-gtm")];
        let (st, r) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "bad", "mailboxes": ["not-an-address"], "steps": [{"channel": "email", "action": "email"}]}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{r}");
        let (st, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "Full GTM", "mailboxes": ["alex@trydemo.io", "Alex@PeakDemo.io"], "steps": [
            {"day": 0, "channel": "email", "action": "email", "template": "Subject: hi {company}\n\nHi {first_name}, as {role}..."},
            {"day": 2, "channel": "linkedin", "action": "comment"},
            {"day": 3, "channel": "x", "action": "dm", "template": "Hey {first_name}"}]}))).await;
        assert_eq!(st, StatusCode::CREATED, "{s}");
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, v) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        assert_eq!(v["mailboxes"], json!(["alex@trydemo.io", "alex@peakdemo.io"]), "lowercased: {v}");
        assert_eq!(v["from_pool"], v["mailboxes"], "its own list, no campaign needed");
        assert!(v["funnel"].is_object(), "{v}");

        // Before anyone is enrolled the placeholders stay; after, they fill for that person.
        let (_, p) = call(&app, "GET", &format!("/sequences/{seq}/preview?step=1"), &w, None).await;
        assert_eq!(p["body"], "Subject: hi {company}\n\nHi {first_name}, as {role}...");
        call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ids[0]]}))).await;
        let (_, p) = call(&app, "GET", &format!("/sequences/{seq}/preview?step=1"), &w, None).await;
        assert_eq!((p["body"].as_str(), p["contact_name"].as_str()), (Some("Subject: hi Acme\n\nHi Ada, as CTO..."), Some("Ada Lovelace")));
        let (_, p) = call(&app, "GET", &format!("/sequences/{seq}/preview?step=2"), &w, None).await;
        assert_eq!(p["drafted_by_worker"], true, "a comment step with no template is written by the worker on a post it picks");
        let (st, _) = call(&app, "GET", &format!("/sequences/{seq}/preview?step=9"), &w, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // The email goes out from the sequence's own pool: both new inboxes are
        // warming, so the pick names them and sends from neither.
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &w, None).await;
        let touch = t[0]["id"].as_str().unwrap().to_string();
        type Picked = Option<Result<Option<String>, String>>;
        let got: Arc<Mutex<Picked>> = Arc::default();
        let g = got.clone();
        state.store.write_async(move |c| { *g.lock().unwrap() = Some(crate::api::crm_mailboxes::pick(c, &touch)); Ok(WriteOutcome { applied: false, events: vec![] }) }).await.unwrap();
        let why = got.lock().unwrap().take().unwrap().expect_err("no inbox is ready yet");
        assert!(why.contains("alex@trydemo.io") && why.contains("alex@peakdemo.io") && why.contains("sequence's pool"), "{why}");

        // Changing the list changes the pool.
        let (st, _) = call(&app, "PATCH", &format!("/sequences/{seq}"), &w, Some(json!({"mailboxes": ["alex@runmixdemo.io"]}))).await;
        assert_eq!(st, StatusCode::OK);
        let (_, v) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        assert_eq!(v["from_pool"], json!(["alex@runmixdemo.io"]));
    }

    // Owner, 2026-11-30 (via mixpeek-ops-server): connect every RB2B visitor with
    // a note, and DM only the ones who accept. A day count fired the DM either way.
    #[tokio::test]
    async fn a_held_dm_holds_back_only_itself_and_later_steps_go_on() {
        // gtm-campaigns, 2026-12-12: a DM waiting on an accept held back every
        // step after it, so nobody who had not accepted got the emails.
        let (app, _state, _) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "ops")];
        let (st, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "connect then email", "steps": [
            {"day": 0, "channel": "linkedin", "action": "connect", "template": "Hi {first_name}."},
            {"day": 1, "channel": "linkedin", "action": "dm", "after": "accepted", "template": "Thanks for connecting."},
            {"day": 3, "channel": "email", "action": "email", "template": "Subject: hi\n\nHi {first_name}."}]}))).await;
        assert_eq!(st, StatusCode::CREATED, "{s}");
        let seq = s["id"].as_str().unwrap().to_string();
        let person = |name: &str, slug: &str| json!({"name": name, "linkedin": format!("linkedin.com/in/{slug}"), "email": format!("{slug}@example.test")});
        let touches = |c: String| { let app = app.clone(); async move {
            let (_, t) = call(&app, "GET", &format!("/touches?contact_id={c}"), &[("x-amux-session", "ops")], None).await;
            t.as_array().unwrap().clone() } };
        let step_of = |t: &[Value], n: i64| t.iter().find(|x| x["step"].as_i64() == Some(n)).cloned();

        // Not accepted: the DM is held, the email is planned, due 3 days from the connect.
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(person("Ann Held", "ann-held"))).await;
        let ann = p["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ann]}))).await;
        let connect = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{connect}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{connect}/done"), &w, Some(json!({"result": "sent"}))).await;
        let t = touches(ann.clone()).await;
        assert!(step_of(&t, 2).is_none(), "the DM waits for the accept: {t:?}");
        let email = step_of(&t, 3).expect("the email after the held DM is planned");
        let in3 = (chrono::Local::now() + chrono::Duration::days(3)).format("%Y-%m-%d").to_string();
        assert_eq!(email["due_date"].as_str(), Some(in3.as_str()), "{email}");

        // The accept then plans the DM, and finishing the DM plans no second email.
        let (_, a) = call(&app, "POST", &format!("/touches/{connect}/accepted"), &w, None).await;
        let dm = a["planned"].as_str().expect("the held DM is planned on the accept").to_string();
        call(&app, "POST", &format!("/touches/{dm}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{dm}/done"), &w, Some(json!({"result": "sent"}))).await;
        let t = touches(ann.clone()).await;
        assert_eq!(t.iter().filter(|x| x["step"].as_i64() == Some(3)).count(), 1, "one email, never two: {t:?}");

        // An accept after the rest is done still gets the DM.
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(person("Bo Late", "bo-late"))).await;
        let bo = p["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [bo]}))).await;
        let c2 = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{c2}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{c2}/done"), &w, Some(json!({"result": "sent"}))).await;
        let em = step_of(&touches(bo.clone()).await, 3).unwrap()["id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{em}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{em}/done"), &w, Some(json!({"result": "sent"}))).await;
        let (_, a) = call(&app, "POST", &format!("/touches/{c2}/accepted"), &w, None).await;
        assert!(a["planned"].as_str().is_some(), "a late accept plans the held DM: {a}");
    }

    /// mxp-generated-video, 2026-12-18 (SEQ-54): connect, a DM on the accept, a
    /// second DM. The second was planned before the accept, so the accept found
    /// it open, stopped the person, and the first DM never went out.
    #[tokio::test]
    async fn an_accept_plans_its_dm_when_another_dm_follows_and_reopen_takes_who_it_had_stopped() {
        let (app, state, _) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "ops")];
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "two dms", "steps": [
            {"day": 0, "channel": "linkedin", "action": "connect", "template": "Hi {first_name}."},
            {"day": 1, "channel": "linkedin", "action": "dm", "after": "accepted", "template": "Thanks for connecting."},
            {"day": 4, "channel": "linkedin", "action": "dm", "template": "One more thing."}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let sql = |q: String| { let st = state.clone(); async move {
            st.store.write_async(move |c| { c.execute_batch(&q)?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap(); } };
        let open = |c: String| { let app = app.clone(); async move {
            let (_, t) = call(&app, "GET", &format!("/touches?contact_id={c}"), &[("x-amux-session", "ops")], None).await;
            let mut v: Vec<(i64, String)> = t.as_array().unwrap().iter().filter(|x| x["status"] != "done").map(|x| (x["step"].as_i64().unwrap(), x["id"].as_str().unwrap().to_string())).collect();
            v.sort();
            v } };
        let status = |c: String| { let (app, seq) = (app.clone(), seq.clone()); async move {
            let (_, q) = call(&app, "GET", &format!("/sequences/{seq}"), &[("x-amux-session", "ops")], None).await;
            q["enrollments"].as_array().unwrap().iter().find(|e| e["contact_id"] == c.as_str()).unwrap()["status"].as_str().unwrap().to_string() } };
        let mut people = vec![];
        for slug in ["ann-x", "bo-x", "cy-x"] {
            let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": slug, "linkedin": format!("linkedin.com/in/{slug}")}))).await;
            let id = p["id"].as_str().unwrap().to_string();
            let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [id]}))).await;
            let connect = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
            call(&app, "POST", &format!("/touches/{connect}/approve"), &owner, None).await;
            call(&app, "POST", &format!("/touches/{connect}/done"), &w, Some(json!({"result": "sent"}))).await;
            assert!(open(id.clone()).await.is_empty(), "no DM is planned before the accept");
            assert_eq!(status(id.clone()).await, "active");
            people.push((id, connect));
        }

        // Accepted: step 2 is planned, and step 3 only once step 2 is done.
        let (ann, c) = people[0].clone();
        call(&app, "POST", &format!("/touches/{c}/accepted"), &w, None).await;
        let t = open(ann.clone()).await;
        assert_eq!((t.iter().map(|x| x.0).collect::<Vec<_>>(), status(ann.clone()).await.as_str()), (vec![2], "active"));
        call(&app, "POST", &format!("/touches/{}/approve", t[0].1), &owner, None).await;
        call(&app, "POST", &format!("/touches/{}/done", t[0].1), &w, Some(json!({"result": "sent"}))).await;
        assert_eq!(open(ann.clone()).await.iter().map(|x| x.0).collect::<Vec<_>>(), vec![3]);

        // A step 3 the old planner already opened: the accept still plans step 2.
        let (bo, c) = people[1].clone();
        sql(format!("INSERT INTO crm_touches (id,contact_id,channel,action,body,due_date,status,sequence,step,source,created,updated) \
            VALUES ('TCH-9001','{bo}','linkedin','dm','x','2020-01-01','drafted','{seq}',3,'',1,1)")).await;
        call(&app, "POST", &format!("/touches/{c}/accepted"), &w, None).await;
        assert_eq!((open(bo.clone()).await.iter().map(|x| x.0).collect::<Vec<_>>(), status(bo.clone()).await.as_str()), (vec![2, 3], "active"));
        let due = Arc::new(Mutex::new(vec![]));
        let d = due.clone();
        state.store.write_async(move |c| { *d.lock().unwrap() = take_due(c, "2026-12-31")?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        assert!(!due.lock().unwrap().iter().any(|t| t["id"] == "TCH-9001"), "step 3 is not handed out before step 2");

        // Someone the old planner stopped comes back; someone stopped by hand does not.
        let (cy, c) = people[2].clone();
        sql(format!("UPDATE crm_touches SET accepted_at=1000 WHERE id='{c}'; UPDATE crm_enrollments SET status='stopped', updated=500 WHERE contact_id='{cy}'")).await;
        let reopen_path = format!("/sequences/{seq}/reopen");
        let reopen = || call(&app, "POST", &reopen_path, &w, Some(json!({"contact_id": cy})));
        assert_eq!(reopen().await.0, StatusCode::CONFLICT, "stopped by hand before the accept");
        sql(format!("UPDATE crm_enrollments SET updated=1000 WHERE contact_id='{cy}'")).await;
        let (st, r) = reopen().await;
        assert_eq!((st, r["steps_planned"].as_array().map(Vec::len)), (StatusCode::OK, Some(1)), "{r}");
        assert_eq!((open(cy.clone()).await.iter().map(|x| x.0).collect::<Vec<_>>(), status(cy.clone()).await.as_str()), (vec![2], "active"));
        assert_eq!(reopen().await.0, StatusCode::CONFLICT, "once");
    }

    #[tokio::test]
    async fn replan_plans_the_next_step_for_people_left_with_nothing_planned() {
        // People held before 5bac5d6cf had their connect done and nothing
        // planned; replan moves them, and leaves anyone with an open touch alone.
        let (app, state, _) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "ops")];
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "stuck", "steps": [
            {"day": 0, "channel": "linkedin", "action": "connect", "template": "Hi."},
            {"day": 1, "channel": "linkedin", "action": "dm", "after": "accepted", "template": "Thanks."},
            {"day": 3, "channel": "email", "action": "email", "template": "Subject: hi\n\nHi."}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Cal Stuck", "linkedin": "linkedin.com/in/cal-stuck", "email": "cal@example.test"}))).await;
        let cal = p["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [cal]}))).await;
        let connect = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{connect}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{connect}/done"), &w, Some(json!({"result": "sent"}))).await;

        // An open touch: replan plans nothing.
        let (st, r) = call(&app, "POST", &format!("/sequences/{seq}/replan"), &w, None).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert_eq!((r["planned"].as_array().unwrap().len(), r["n_considered"].as_i64()), (0, Some(1)), "{r}");

        // The old planner's state: connect done, nothing planned after it.
        let (seq2, cal2) = (seq.clone(), cal.clone());
        state.store.write_async(move |c| {
            c.execute("UPDATE crm_touches SET deleted=1 WHERE sequence=?1 AND contact_id=?2 AND step>1", [&seq2, &cal2])?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let (_, r) = call(&app, "POST", &format!("/sequences/{seq}/replan"), &w, None).await;
        let planned = r["planned"].as_array().unwrap();
        assert_eq!(planned.len(), 1, "{r}");
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={cal}"), &w, None).await;
        let row = t.as_array().unwrap().iter().find(|x| x["id"] == planned[0]).unwrap().clone();
        assert_eq!((row["step"].as_i64(), row["channel"].as_str()), (Some(3), Some("email")), "the email past the held DM: {row}");
    }

    /// gtm-campaigns, 2026-12-13: only a skip marked `unreachable:` moves the
    /// person on, on the skip itself and in a replan. Discarded, stopped,
    /// replied and blank skips plan nothing.
    #[tokio::test]
    async fn only_a_skip_marked_unreachable_plans_the_next_step() {
        let (app, state, _) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "ops")];
        let steps = json!([
            {"day": 0, "channel": "linkedin", "action": "connect", "template": "Hi."},
            {"day": 3, "channel": "email", "action": "email", "template": "Subject: hi\n\nHi."}]);
        for (n, result, via_replan, plans) in [
            (0, "discarded", false, false), (1, "stopped", false, false), (2, "stopped: they replied", false, false), (3, "", false, false),
            (4, "unreachable: LinkedIn required an email to invite", false, true), (5, "Unreachable: no profile", false, true),
            (6, "", true, false), (7, "discarded", true, false), (8, "unreachable: LinkedIn required an email to invite", true, true)] {
            let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": format!("skip {n}"), "steps": steps}))).await;
            let seq = s["id"].as_str().unwrap().to_string();
            let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": format!("Both {n}"), "email": format!("both{n}@acme.io"), "linkedin": format!("linkedin.com/in/both-{n}")}))).await;
            let pid = p["id"].as_str().unwrap().to_string();
            let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [pid.clone()]}))).await;
            let touch = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
            if via_replan {
                // A skip recorded before this rule: the replan reads it.
                let (t, r) = (touch.clone(), result.to_string());
                state.store.write_async(move |c| {
                    c.execute("UPDATE crm_touches SET status='skipped', result=?2 WHERE id=?1", [&t, &r])?;
                    Ok(WriteOutcome { applied: true, events: vec![] })
                }).await.unwrap();
                let (st, _) = call(&app, "POST", &format!("/sequences/{seq}/replan"), &owner, None).await;
                assert_eq!(st, StatusCode::OK);
            } else {
                let (st, _) = call(&app, "PATCH", &format!("/touches/{touch}"), &w, Some(json!({"status": "skipped", "result": result}))).await;
                assert_eq!(st, StatusCode::OK);
            }
            let (_, t) = call(&app, "GET", &format!("/touches?contact_id={pid}"), &w, None).await;
            let step2 = t.as_array().unwrap().iter().any(|x| x["step"].as_i64() == Some(2) && matches!(x["status"].as_str(), Some("planned" | "drafted" | "approved")));
            assert_eq!(step2, plans, "skip {result:?} (replan: {via_replan}) plans step 2: {plans}; {t}");
        }
    }

    #[tokio::test]
    async fn a_later_step_the_person_cannot_be_reached_on_is_passed_over() {
        // 12-13: replan planned SEQ-34's day-7 email for 15 people with no email address.
        let (app, _state, _) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "ops")];
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "li only", "steps": [
            {"day": 0, "channel": "linkedin", "action": "connect", "template": "Hi."},
            {"day": 3, "channel": "email", "action": "email", "template": "Subject: hi\n\nHi."},
            {"day": 5, "channel": "event", "action": "invite", "template": "Office hours invite."}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Li Only", "linkedin": "linkedin.com/in/li-only"}))).await;
        let li = p["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [li]}))).await;
        let connect = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{connect}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{connect}/done"), &w, Some(json!({"result": "sent"}))).await;
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={li}"), &w, None).await;
        let steps: Vec<i64> = t.as_array().unwrap().iter().filter_map(|x| x["step"].as_i64()).collect();
        assert!(!steps.contains(&2), "no email for a person with no address: {t}");
        assert!(steps.contains(&3), "the step after it, on a channel that reaches them, is planned: {t}");
    }

    #[tokio::test]
    async fn a_dm_step_after_accepted_waits_for_the_connect_to_be_accepted() {
        let (app, state, _) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "ops")];
        for (steps, why) in [
            (json!([{"channel": "linkedin", "action": "dm", "after": "accepted"}]), "a first step has no connect before it"),
            (json!([{"channel": "email", "action": "email"}, {"channel": "linkedin", "action": "dm", "after": "accepted"}]), "the step before is not a connect"),
            (json!([{"channel": "linkedin", "action": "connect"}, {"channel": "linkedin", "action": "dm", "after": "replied"}]), "after is only accepted"),
        ] {
            let (st, r) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "bad", "steps": steps}))).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{why}: {r}");
        }
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Vi Sitor", "linkedin": "linkedin.com/in/vi-sitor"}))).await;
        let vi = p["id"].as_str().unwrap().to_string();
        let (st, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "rb2b visitors", "steps": [
            {"day": 0, "channel": "linkedin", "action": "connect", "template": "Hi {first_name}, thanks for stopping by."},
            {"day": 1, "channel": "linkedin", "action": "dm", "after": "accepted", "template": "Thanks for connecting, {first_name}."}]}))).await;
        assert_eq!(st, StatusCode::CREATED, "{s}");
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [vi]}))).await;
        let connect = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        assert_eq!(e["enrolled"][0]["step"], 1, "everyone starts at the connect: {e}");
        call(&app, "POST", &format!("/touches/{connect}/approve"), &owner, None).await;
        let (st, _) = call(&app, "POST", &format!("/touches/{connect}/done"), &w, Some(json!({"result": "sent"}))).await;
        assert_eq!(st, StatusCode::OK);

        // Sent, not accepted: no DM is planned, and they are still enrolled.
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={vi}"), &w, None).await;
        assert_eq!(t.as_array().unwrap().len(), 1, "only the connect: {t}");
        let (_, sq) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        assert_eq!(sq["enrollments"][0]["status"], "active", "{sq}");

        // Accepted: the DM is planned, due a day later, and the reply names it.
        let (st, a) = call(&app, "POST", &format!("/touches/{connect}/accepted"), &w, None).await;
        assert_eq!(st, StatusCode::OK, "{a}");
        let dm = a["planned"].as_str().expect("the waiting DM is planned").to_string();
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={vi}"), &w, None).await;
        let row = t.as_array().unwrap().iter().find(|x| x["id"] == dm.as_str()).unwrap().clone();
        let tomorrow = (chrono::Local::now() + chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
        assert_eq!((row["action"].as_str(), row["step"].as_i64(), row["due_date"].as_str(), row["body"].as_str()),
            (Some("dm"), Some(2), Some(tomorrow.as_str()), Some("Thanks for connecting, Vi.")));

        // Recorded by mistake: the accept and its unsent DM go, and a real
        // accept plans the DM again (TCH-1012, 2026-12-16).
        let (st, u) = call(&app, "DELETE", &format!("/touches/{connect}/accepted"), &w, None).await;
        assert_eq!((st, &u["removed"]), (StatusCode::OK, &json!([dm])), "{u}");
        assert!(u["touch"]["accepted_at"].is_null(), "{u}");
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={vi}"), &w, None).await;
        assert_eq!(t.as_array().unwrap().len(), 1, "only the connect is left: {t}");
        let (st, u) = call(&app, "DELETE", &format!("/touches/{connect}/accepted"), &w, None).await;
        assert_eq!((st, u["code"].as_str()), (StatusCode::CONFLICT, Some("crm_touch_not_accepted")));
        let (_, a) = call(&app, "POST", &format!("/touches/{connect}/accepted"), &w, None).await;
        assert!(a["planned"].as_str().is_some_and(|p| p != dm), "a real accept plans the DM again, as a new touch: {a}");

        // A second accept plans nothing more.
        let (_, again) = call(&app, "POST", &format!("/touches/{connect}/accepted"), &w, None).await;
        assert_eq!(again["already"], true);
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={vi}"), &w, None).await;
        assert_eq!(t.as_array().unwrap().len(), 2, "{t}");

        // The other way an accept is recorded, a LinkedIn message from the
        // person, plans the waiting DM too and names it for the event.
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Wen Two", "linkedin": "linkedin.com/in/wen-two"}))).await;
        let wen = p["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [wen]}))).await;
        let c2 = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{c2}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{c2}/done"), &w, Some(json!({"result": "sent"}))).await;
        let got: Arc<Mutex<Vec<String>>> = Arc::default();
        let g = got.clone();
        let wen2 = wen.clone();
        state.store.write_async(move |c| { *g.lock().unwrap() = crate::api::crm_agent::mark_accepted(c, &wen2)?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        let planned = got.lock().unwrap().clone();
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={wen}"), &w, None).await;
        let dm2 = t.as_array().unwrap().iter().find(|x| x["action"] == "dm").expect("the DM is planned on a message's accept").clone();
        assert_eq!(planned, vec![dm2["id"].as_str().unwrap().to_string()]);
    }

    /// 12-13: a comment step with no post to comment on stopped the whole
    /// enrollment after the connect, so the accept planned no DM (SEQ-33's
    /// Katie Rowley). The comment is passed over; the person stays enrolled and
    /// the accept plans the DM.
    #[tokio::test]
    async fn a_comment_with_no_post_is_passed_over_and_the_accept_still_plans_the_dm() {
        let (app, _state, _) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "ops")];
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Kay Rowe", "linkedin": "linkedin.com/in/kay-rowe"}))).await;
        let kay = p["id"].as_str().unwrap().to_string();
        let (st, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "connect then dm", "steps": [
            {"day": 0, "channel": "linkedin", "action": "connect", "template": "Hi {first_name}."},
            {"day": 1, "channel": "linkedin", "action": "dm", "after": "accepted", "template": "Thanks for connecting, {first_name}."},
            {"day": 2, "channel": "linkedin", "action": "comment", "template": "Nice post."}]}))).await;
        assert_eq!(st, StatusCode::CREATED, "{s}");
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [kay]}))).await;
        let connect = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{connect}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{connect}/done"), &w, Some(json!({"result": "sent"}))).await;
        let (_, sq) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        assert_ne!(sq["enrollments"][0]["status"], "stopped", "a comment with no post must not stop the person: {sq}");
        let (_, a) = call(&app, "POST", &format!("/touches/{connect}/accepted"), &w, None).await;
        assert!(a["planned"].as_str().is_some(), "the accept plans the DM: {a}");
    }

    #[tokio::test]
    async fn a_sequence_plans_each_step_when_the_last_is_done_and_stops_on_a_reply() {
        let (app, state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let (st, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "amux outbound v1", "steps": [
            {"day": 0, "channel": "email", "action": "email", "template": "Hi {first_name}, as {role} at {company}..."},
            {"day": 3, "channel": "linkedin", "action": "dm"}]}))).await;
        assert_eq!(st, StatusCode::CREATED);
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"filter": {"grade": "AB"}}))).await;
        assert_eq!(e["enrolled"].as_array().unwrap().len(), 2, "A and B, not D: {e}");
        let ada_touch = e["enrolled"].as_array().unwrap().iter().find(|x| x["contact_id"] == ids[0].as_str()).unwrap()["touch_id"].as_str().unwrap().to_string();
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &w, None).await;
        assert_eq!((t[0]["status"].as_str(), t[0]["body"].as_str(), t[0]["assignee"].as_str()), (Some("drafted"), Some("Hi Ada, as CTO at Acme..."), Some("amux-gtm")), "filled from the template");
        // gtm-campaigns, 12-10 (SEQ-34): a new sequence assignee takes the open touches.
        let (st, _) = call(&app, "PATCH", &format!("/sequences/{seq}"), &w, Some(json!({"assignee": "amux"}))).await;
        assert_eq!(st, StatusCode::OK);
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &w, None).await;
        assert_eq!(t[0]["assignee"].as_str(), Some("amux"), "the open touch follows the sequence's assignee: {t}");
        call(&app, "PATCH", &format!("/sequences/{seq}"), &w, Some(json!({"assignee": "amux-gtm"}))).await;

        // Due today: announced once.
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let due = state.store.write_async(move |c| { let d = take_due(c, &today)?; *slot(&DUE) = d; Ok(WriteOutcome { applied: true, events: vec![] }) }).await;
        assert!(due.is_ok());
        let d = std::mem::take(&mut *slot(&DUE));
        assert_eq!(d.len(), 2);
        assert!(d[0]["brief_url"].as_str().unwrap().ends_with("/brief"));
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let again = state.store.write_async(move |c| { let d = take_due(c, &today)?; *slot(&DUE) = d; Ok(WriteOutcome { applied: true, events: vec![] }) }).await;
        assert!(again.is_ok());
        assert!(std::mem::take(&mut *slot(&DUE)).is_empty(), "each due touch is announced once");

        // Approve, do it: step 2 is planned three days out.
        call(&app, "POST", &format!("/touches/{ada_touch}/approve"), &owner, None).await;
        let (st, _) = call(&app, "POST", &format!("/touches/{ada_touch}/done"), &w, Some(json!({"result": "sent"}))).await;
        assert_eq!(st, StatusCode::OK);
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &w, None).await;
        let next = t.as_array().unwrap().iter().find(|x| x["step"] == 2).expect("step 2 planned");
        assert_eq!((next["channel"].as_str(), next["status"].as_str(), next["due_date"].as_str()), (Some("linkedin"), Some("planned"), Some(day_plus(3).as_str())));

        // She replies asking to stop: the sequence ends, step 2 is skipped, she is unsubscribed.
        let ada = ids[0].clone();
        static N: Mutex<usize> = Mutex::new(0);
        state.store.write_async(move |c| { *slot(&N) = on_reply(c, &ada, "please remove me from your list")?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        assert_eq!(*slot(&N), 1, "step 2 is skipped");
        let (_, v) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        let ada = v["enrollments"].as_array().unwrap().iter().find(|x| x["contact_id"] == ids[0].as_str()).unwrap();
        assert_eq!(ada["status"], "replied");
        assert_eq!((v["reached"].as_i64(), v["reply_rate"].as_f64()), (Some(1), Some(1.0)));
        let (st, r) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[0], "channel": "x", "action": "dm", "body": "hi"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_touch_suppressed")), "nothing outward after an unsubscribe");
    }

    #[test]
    fn an_out_of_office_autoreply_is_not_a_reply_and_a_long_leave_still_stops() {
        for t in ["Automatic reply: Re: quick question\nI am out of the office until Monday",
                  "Automatic reply: your 27 videos\nOOO! I am currently out of the elffice today. My response may be delayed.",
                  "Out of Office: Re: hello\nlimited access to email"] {
            assert!(autoreply_away(&t.to_lowercase()), "{t}");
        }
        for t in ["Automatic reply: your 27 videos\nI'm currently on maternity leave. Please email Sam", "Out of office: hello\non parental leave until March",
                  "Auto-reply: hello\nJane is no longer with the company", "Re: hello\nsounds interesting, can we talk Tuesday?",
                  // A person, not a mail system, whatever the words.
                  "Re: hello\nI'm on vacation, let's talk Tuesday", "Re: hello\nSorry, I was out of office. Not interested.", "thanks, not now"] {
            assert!(!autoreply_away(&t.to_lowercase()), "{t}");
        }
    }

    #[tokio::test]
    async fn an_autoreply_that_asks_to_stop_still_unsubscribes() {
        let (app, state, ids) = app_with_people().await;
        let ada = ids[0].clone();
        state.store.write_async(move |c| { on_reply(c, &ada, "Automatic reply: hello\nI am away. Please remove me from your list")?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        let w = [("x-amux-session", "gtm")];
        let (st, r) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[0], "channel": "email", "action": "email", "body": "hi"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_touch_suppressed")), "an opt-out counts even inside an autoreply");
    }

    #[tokio::test]
    async fn an_autoreply_keeps_the_sequence_going_and_a_reply_stopped_person_can_be_reopened() {
        let (app, state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "reopen", "steps": [
            {"day": 0, "channel": "email", "action": "email", "template": "Hi {first_name}"},
            {"day": 3, "channel": "linkedin", "action": "dm"}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"filter": {"grade": "AB"}}))).await;
        let first = e["enrolled"].as_array().unwrap().iter().find(|x| x["contact_id"] == ids[0].as_str()).unwrap()["touch_id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{first}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{first}/done"), &w, Some(json!({"result": "sent"}))).await;
        let status = |v: &Value| v["enrollments"].as_array().unwrap().iter().find(|x| x["contact_id"] == ids[0].as_str()).unwrap()["status"].as_str().unwrap().to_string();
        let open = |t: &Value| t.as_array().unwrap().iter().filter(|x| x["step"] == 2 && x["status"] == "planned").count();

        // An out-of-office autoreply: nothing stops.
        let ada = ids[0].clone();
        state.store.write_async(move |c| { on_reply(c, &ada, "Automatic reply: Out of office until Monday")?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        let (_, v) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        assert_eq!(status(&v), "active", "an autoreply is not a reply");
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &w, None).await;
        assert_eq!(open(&t), 1, "step 2 still planned: {t}");

        // A real reply stops her; reopening puts her back with step 2 planned again.
        let ada = ids[0].clone();
        state.store.write_async(move |c| { on_reply(c, &ada, "thanks, not now")?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        let (_, v) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        assert_eq!(status(&v), "replied");
        let (st, r) = call(&app, "POST", &format!("/sequences/{seq}/reopen"), &w, Some(json!({"contact_id": ids[0]}))).await;
        assert_eq!((st, r["touches_replanned"].as_i64()), (StatusCode::OK, Some(1)), "{r}");
        let (_, v) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        assert_eq!(status(&v), "active");
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &w, None).await;
        assert_eq!(open(&t), 1, "the step the reply skipped is planned again: {t}");
        let (st, r) = call(&app, "POST", &format!("/sequences/{seq}/reopen"), &w, Some(json!({"contact_id": ids[0]}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_reopen_not_replied")), "only a reply-stopped person reopens");
        let (st, _) = call(&app, "POST", &format!("/sequences/{seq}/reopen"), &w, Some(json!({}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    /// The mailto List-Unsubscribe makes a mail whose subject is "unsubscribe"
    /// and whose body is empty; crm.rs logs it as "<subject>\n<notes>".
    #[tokio::test]
    async fn a_subject_only_unsubscribe_mail_unsubscribes_and_suppresses() {
        let (app, state, ids) = app_with_people().await;
        let ada = ids[0].clone();
        state.store.write_async(move |c| { on_reply(c, &ada, "unsubscribe\n")?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        let w = [("x-amux-session", "gtm")];
        let (st, r) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[0], "channel": "email", "action": "email", "body": "hi"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_touch_suppressed")), "nothing outward after a subject-only unsubscribe");
    }

    #[tokio::test]
    async fn no_second_open_touch_on_a_channel_and_a_cooldown_after_an_outward_touch() {
        let (app, _state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let (_, t) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[1], "channel": "email", "action": "email", "body": "one"}))).await;
        let first = t["id"].as_str().unwrap().to_string();
        let (st, r) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[1], "channel": "email", "action": "email", "body": "two"}))).await;
        assert_eq!((st, r["code"].as_str(), r["existing"].as_str()), (StatusCode::CONFLICT, Some("crm_touch_duplicate"), Some(first.as_str())));
        let (st, _) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[1], "channel": "email", "action": "note", "body": "a note is fine"}))).await;
        assert_eq!(st, StatusCode::CREATED);
        call(&app, "POST", &format!("/touches/{first}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{first}/done"), &w, Some(json!({"result": "sent"}))).await;
        let (st, r) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[1], "channel": "linkedin", "action": "dm", "body": "so soon"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_touch_cooldown")));
        let (st, _) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[1], "channel": "linkedin", "action": "dm", "body": "owner says go", "force": true}))).await;
        assert_eq!(st, StatusCode::CREATED, "force passes the cooldown");
    }

    #[tokio::test]
    async fn the_next_step_is_not_planned_for_someone_who_opted_out_and_approval_says_why() {
        let (app, _state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "two", "steps": [
            {"channel": "email", "action": "email", "template": "hi"}, {"day": 1, "channel": "linkedin", "action": "dm", "template": "again"}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ids[0].clone(), ids[1].clone()]}))).await;
        let t0 = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        let t1 = e["enrolled"][1]["touch_id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{t0}/approve"), &owner, None).await;
        call(&app, "PATCH", &format!("/contacts/{}", ids[0]), &owner, Some(json!({"status": "do_not_contact"}))).await;
        let (_, d) = call(&app, "POST", &format!("/touches/{t0}/done"), &w, Some(json!({"result": "sent"}))).await;
        assert!(d["touch"]["next_touch"].is_null(), "no step 2 for someone marked do_not_contact");
        let (_, v) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        assert_eq!(v["enrollments"][0]["status"], "stopped");
        call(&app, "PATCH", &format!("/contacts/{}", ids[1]), &owner, Some(json!({"status": "do_not_contact"}))).await;
        let (st, r) = call(&app, "POST", &format!("/touches/{t1}/approve"), &owner, None).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_touch_suppressed")), "the refusal names the reason");
    }

    #[test]
    fn a_handle_is_greeted_as_there_and_a_real_name_by_its_first_word() {
        for (n, want) in [("Ada Lovelace", "Ada"), ("Ricardo", "Ricardo"), ("K3NOX", "there"), ("AWKohler", "there"), ("twilwa", "there"),
            ("gabbi-dev", "there"), ("", "there"), ("Deepak · LaxDee", "Deepak")] {
            assert_eq!(first_name(n), want, "{n}");
        }
    }

    #[tokio::test]
    async fn enrolling_skips_who_cannot_be_reached_and_a_reply_opens_a_deal_and_companies_get_their_domain() {
        let (app, state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "No Mail", "company": "Nomail"}))).await;
        let nomail = p["id"].as_str().unwrap().to_string();
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "stars", "steps": [{"channel": "email", "action": "email", "template": "hi"}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ids[0].clone(), nomail.clone()]}))).await;
        assert_eq!((e["enrolled"].as_array().unwrap().len(), e["skipped"][0]["verdict"].as_str()), (1, Some("crm_touch_no_channel")));
        let (_, acct) = call(&app, "POST", "/accounts", &owner, Some(json!({"name": "Acme"}))).await;
        call(&app, "PATCH", &format!("/contacts/{}", ids[0]), &owner, Some(json!({"account_id": acct["id"]}))).await;
        let ada = ids[0].clone();
        state.store.write_async(move |c| { on_reply(c, &ada, "sounds interesting")?; fill_domains(c)?; Ok(WriteOutcome { applied: true, events: vec![] }) }).await.unwrap();
        let (_, d) = call(&app, "GET", "/deals", &owner, None).await;
        let deal = d.as_array().unwrap().iter().find(|x| x["source"] == format!("sequence:{seq}").as_str()).expect("a deal from the reply");
        assert_eq!(deal["stage"], "lead", "a reply opens the deal; its intent moves it on");
        let (_, a) = call(&app, "GET", "/accounts?q=Acme", &owner, None).await;
        assert_eq!(a[0]["domain"].as_str(), Some("acme.io"), "the most common work-email domain of its people");
    }

    /// mxp-brand-a-day, 12-08: a grade filter enrolled 20 outside prospects
    /// into a test sequence from one click. A preview names who would be added
    /// and enrolls nobody; the real enroll takes exactly those ids.
    #[tokio::test]
    async fn an_enroll_preview_names_who_it_would_add_and_enrolls_nobody() {
        let (app, state, ids) = app_with_people().await;
        let w = [("x-amux-session", "amux-gtm")];
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "test", "steps": [{"channel": "email", "action": "email", "template": "hi"}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (st, p) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ids[0].clone()], "preview": true}))).await;
        assert_eq!(st, StatusCode::OK, "{p}");
        assert_eq!((p["preview"].as_bool(), p["would_enroll"][0]["contact_id"].as_str()), (Some(true), Some(ids[0].as_str())), "{p}");
        let s2 = seq.clone();
        let n: i64 = state.store.read().unwrap().query_row("SELECT COUNT(*) FROM crm_enrollments WHERE sequence_id=?1", [&s2], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "a preview enrolls nobody");
        let (st, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"people": [{"email": "x@y.io"}], "preview": true}))).await;
        assert_eq!((st, e["code"].as_str()), (StatusCode::BAD_REQUEST, Some("preview_people")), "a preview never creates contacts: {e}");
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ids[0].clone()]}))).await;
        assert_eq!(e["enrolled"].as_array().unwrap().len(), 1, "{e}");
    }

    /// gtm-engine, 2026-11-25: SEQ-5 refused people with no LinkedIn at step
    /// 1 although its next steps were an email and a letter. They start at the
    /// first step they can be reached on; nobody reachable on any step is still
    /// refused, naming the channels.
    #[tokio::test]
    async fn a_person_unreachable_on_step_one_starts_at_the_first_step_they_can_be_reached_on() {
        let (app, _state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "No Mail", "company": "Nomail"}))).await;
        let nomail = p["id"].as_str().unwrap().to_string();
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "mixed", "steps": [
            {"day": 0, "channel": "linkedin", "action": "connect"}, {"day": 3, "channel": "email", "action": "email", "template": "hi"}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ids[0].clone(), nomail.clone()]}))).await;
        assert_eq!(e["enrolled"][0]["step"], json!(2), "{e}");
        assert_eq!(e["enrolled"][0]["skipped_steps"], json!(["linkedin"]));
        assert_eq!(e["skipped"][0]["verdict"].as_str(), Some("crm_touch_no_channel"));
        assert!(e["skipped"][0]["why"].as_str().unwrap().contains("linkedin, email"), "{e}");
        let touch = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &owner, None).await;
        let row = t.as_array().unwrap().iter().find(|x| x["id"] == touch.as_str()).cloned().unwrap();
        assert_eq!((row["channel"].as_str(), row["step"].as_i64(), row["due_date"].as_str()),
            (Some("email"), Some(2), Some(chrono::Local::now().format("%Y-%m-%d").to_string().as_str())), "due on step 1's day: {row}");
    }

    /// amux-gtm, 2026-11-28: SEQ-1 started two people with no email at step 3,
    /// an office-hours invite on the event channel. A later offline step is
    /// never an entry, so they are refused; a skipped touch of someone already
    /// stuck there frees them, and they enroll at step 1 once an email is found.
    #[tokio::test]
    async fn a_later_event_step_is_never_a_first_contact_and_a_skip_lets_them_come_back() {
        let (app, state, _ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Matthieu", "company": "Nomail"}))).await;
        let pid = p["id"].as_str().unwrap().to_string();
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "office hours", "steps": [
            {"day": 0, "channel": "email", "action": "email", "template": "hi"}, {"day": 3, "channel": "linkedin", "action": "dm"},
            {"day": 7, "channel": "event", "action": "invite"}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [pid.clone()]}))).await;
        assert_eq!(e["enrolled"], json!([]), "not started at the event step: {e}");
        assert_eq!(e["skipped"][0]["verdict"].as_str(), Some("crm_touch_no_channel"), "{e}");
        assert!(e["skipped"][0]["why"].as_str().unwrap().contains("(email, linkedin)"), "{e}");

        // Someone the old rule left at the event step: skipping it frees them.
        static TOUCH: Mutex<String> = Mutex::new(String::new());
        let (sq, pd) = (seq.clone(), pid.clone());
        state.store.write_async(move |c| {
            c.execute("INSERT INTO crm_enrollments (sequence_id,contact_id,enrolled_by,created,updated) VALUES (?1,?2,'t',1,1)", rusqlite::params![&sq, &pd])?;
            *slot(&TOUCH) = plan_step(c, &sq, &pd, 3, "", "test")?.unwrap_or_default();
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let touch = slot(&TOUCH).clone();
        let (st, _) = call(&app, "PATCH", &format!("/touches/{touch}"), &w, Some(json!({"status": "skipped", "result": "no email; the event channel cannot deliver it"}))).await;
        assert_eq!(st, StatusCode::OK);
        let status: String = state.store.read().unwrap().query_row("SELECT status FROM crm_enrollments WHERE sequence_id=?1 AND contact_id=?2", [&seq, &pid], |r| r.get(0)).unwrap();
        assert_eq!(status, "unreachable");

        // An email is found: they enroll again, at step 1.
        call(&app, "PATCH", &format!("/contacts/{pid}"), &owner, Some(json!({"email": "m@nomail.example"}))).await;
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [pid.clone()]}))).await;
        assert_eq!(e["enrolled"][0]["step"], json!(1), "{e}");
    }

    /// gtm-engine, 2026-11-25: a /demo booking did not stop a sequence (only a
    /// reply did). A `meeting` interaction stops every active sequence for the
    /// person, skips their open touches and emits crm.contact.booked.
    #[tokio::test]
    async fn a_booked_meeting_stops_the_persons_sequences_and_is_an_event() {
        let (app, state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "no reply stop", "stop_on_reply": false,
            "steps": [{"channel": "email", "action": "email", "template": "hi"}, {"day": 3, "channel": "email", "action": "followup"}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ids[0].clone()]}))).await;
        let (st, _) = call(&app, "POST", &format!("/contacts/{}/interactions", ids[0]), &w,
            Some(json!({"type": "meeting", "notes": "calendly 0f1e2d3c", "direction": "in"}))).await;
        assert_eq!(st, StatusCode::CREATED);
        let (_, v) = call(&app, "GET", &format!("/sequences/{seq}"), &w, None).await;
        assert_eq!(v["enrollments"][0]["status"], "booked", "{v}");
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &owner, None).await;
        assert!(t.as_array().unwrap().iter().filter(|x| x["source"] != "booking").all(|x| x["status"] == "skipped"), "{t}");
        let n: i64 = state.store.read().unwrap().query_row(
            "SELECT COUNT(*) FROM session_events WHERE type='crm.contact.booked' AND json_extract(data,'$.contact_id')=?1", [&ids[0]], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "the booking is an event");
    }

    /// gtm-engine, 2026-12-02: a DEMO PREP note logged as a `meeting` (no
    /// direction) re-fired crm.contact.booked. Only the person booking it,
    /// an inbound meeting, is a booking; a worker's own note about one is not.
    #[tokio::test]
    async fn a_note_about_a_meeting_is_not_a_second_booking() {
        let (app, state, ids) = app_with_people().await;
        let w = [("x-amux-session", "amux-gtm")];
        let booked = |s: &AppState| -> i64 { s.store.read().unwrap().query_row(
            "SELECT COUNT(*) FROM session_events WHERE type='crm.contact.booked' AND json_extract(data,'$.contact_id')=?1", [&ids[0]], |r| r.get(0)).unwrap() };
        call(&app, "POST", &format!("/contacts/{}/interactions", ids[0]), &w,
            Some(json!({"type": "meeting", "notes": "Booked Use Case Deep Dive (calendly 0f1e2d3c)", "direction": "in"}))).await;
        assert_eq!(booked(&state), 1);
        let (st, _) = call(&app, "POST", &format!("/contacts/{}/interactions", ids[0]), &w,
            Some(json!({"type": "meeting", "notes": "DEMO PREP (booked Use Case Deep Dive, Thu 3:30pm ET)"}))).await;
        assert_eq!(st, StatusCode::CREATED, "the note is still logged");
        assert_eq!(booked(&state), 1, "a prep note is not a second booking");
        call(&app, "POST", &format!("/contacts/{}/interactions", ids[0]), &w,
            Some(json!({"type": "booking", "notes": "rebooked"}))).await;
        assert_eq!(booked(&state), 2, "an explicit booking still is one");
    }

    #[tokio::test]
    async fn a_brief_carries_the_person_company_activity_touches_and_whether_they_can_be_reached() {
        let (app, _state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        call(&app, "POST", &format!("/contacts/{}/interactions", ids[2]), &owner, Some(json!({"type": "email", "notes": "liked the demo", "direction": "in"}))).await;
        let (st, b) = call(&app, "GET", &format!("/contacts/{}/brief", ids[2]), &owner, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!((b["person"]["name"].as_str(), b["can_reach"]["ok"].as_bool()), (Some("Cy Dee"), Some(true)));
        assert_eq!(b["last_inbound"]["notes"].as_str(), Some("liked the demo"));
        call(&app, "PATCH", &format!("/contacts/{}", ids[2]), &owner, Some(json!({"status": "do_not_contact"}))).await;
        let (_, b) = call(&app, "GET", &format!("/contacts/{}/brief", ids[2]), &owner, None).await;
        assert_eq!(b["can_reach"]["verdict"].as_str(), Some("crm_touch_suppressed"));
    }

    // Row 12: a comment step comments on the newest post a check recorded on
    // the channel it targets, and is refused (never made with no target) when
    // no check has recorded one.
    #[tokio::test]
    async fn a_comment_step_takes_the_newest_recorded_post_and_is_refused_with_none() {
        let (app, state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let mut chans = vec![];
        for id in &ids {
            let (st, c) = call(&app, "POST", "/channels", &w, Some(json!({"owner_kind": "contact", "owner_id": id, "kind": "linkedin",
                "url": format!("https://www.linkedin.com/in/{id}/recent-activity/"), "watch": true}))).await;
            assert_eq!(st, StatusCode::CREATED, "{c}");
            chans.push(c["id"].as_str().unwrap().to_string());
        }
        // A worker's browser check of Ada's posts: the newer one is the target, whatever the order.
        let (_, r) = call(&app, "POST", &format!("/channels/{}/observed", chans[0]), &w, Some(json!({"items": [
            {"title": "Old post", "url": "https://www.linkedin.com/feed/update/urn:li:activity:1", "date": "2026-11-01T09:00:00Z"},
            {"title": "New post", "url": "https://www.linkedin.com/feed/update/urn:li:activity:2", "date": "2026-12-01T09:00:00Z"}]}))).await;
        assert_eq!(r["ok"], true);

        let (_, sq) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "comment first", "steps": [{"day": 0, "channel": "linkedin", "action": "comment"}]}))).await;
        let seq = sq["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ids[0], ids[1]]}))).await;
        assert_eq!(e["enrolled"].as_array().map(Vec::len), Some(1), "{e}");
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &w, None).await;
        assert_eq!((t[0]["action"].as_str(), t[0]["target_url"].as_str()), (Some("comment"), Some("https://www.linkedin.com/feed/update/urn:li:activity:2")));
        let bo = e["skipped"].as_array().unwrap().iter().find(|k| k["contact_id"] == ids[1].as_str()).cloned().unwrap();
        assert_eq!(bo["verdict"], "crm_touch_no_comment_target", "{bo}");
        assert!(bo["why"].as_str().unwrap().contains("linkedin channel"), "{bo}");
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[1]), &w, None).await;
        assert_eq!(t.as_array().map(Vec::len), Some(0), "no touch with no target: {t}");

        // A comment touch made by hand: the recorded post, else refused, else the one it names.
        let (st, r) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[1], "channel": "linkedin", "action": "comment"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_touch_no_comment_target")), "{r}");
        let (st, _) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": ids[1], "channel": "linkedin", "action": "comment", "target_url": "https://x.io/p/1"}))).await;
        assert_eq!(st, StatusCode::CREATED);

        // A comment as a later step with no post to comment on: passed over at
        // its turn (no touch is made), and with no step left the enrollment
        // finishes rather than stopping (12-14: stopping killed the DMs that
        // wait for an accept; mxp-brand-a-day asked for the pass-over).
        let (_, sq) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "dm then comment", "steps": [
            {"day": 0, "channel": "linkedin", "action": "dm", "template": "Hi {first_name}"}, {"day": 1, "channel": "linkedin", "action": "comment"}]}))).await;
        let seq2 = sq["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq2}/enroll"), &w, Some(json!({"contact_ids": [ids[2]]}))).await;
        let t1 = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        let (st, _) = call(&app, "POST", &format!("/touches/{t1}/approve"), &owner, None).await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) = call(&app, "POST", &format!("/touches/{t1}/done"), &w, Some(json!({"result": "sent"}))).await;
        assert_eq!(st, StatusCode::OK);
        let (cy, s2) = (ids[2].clone(), seq2.clone());
        let (status, n): (String, i64) = state.store.read().unwrap().query_row(
            "SELECT e.status, (SELECT COUNT(*) FROM crm_touches t WHERE t.sequence=e.sequence_id AND t.contact_id=e.contact_id AND t.step=2) \
             FROM crm_enrollments e WHERE e.sequence_id=?1 AND e.contact_id=?2", [&s2, &cy], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((status.as_str(), n), ("finished", 0));
    }

    // Owner, 2026-12-08: per person and step, what happened in a sequence, and
    // per step the totals and rates, counted as the mailbox pool counts.
    // Owner, 2026-12-18: "inspect and see what each contact receives at each
    // stage": the text that went out, the text waiting, and the text a step not
    // planned yet would carry, with the state that explains each.
    #[tokio::test]
    async fn a_person_in_a_sequence_reads_every_step_as_they_receive_it() {
        let (app, state, ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "Inspect", "mailboxes": ["a@try.io"], "steps": [
            {"day": 0, "channel": "email", "action": "email", "template": "Subject: Search {company}\n\nHi {first_name}"},
            {"day": 3, "channel": "email", "action": "followup", "template": "Still {role} there? {deal}"},
            {"day": 1, "channel": "linkedin", "action": "connect", "template": "Hi {first_name}"},
            {"day": 1, "channel": "linkedin", "action": "dm", "after": "accepted", "template": "Thanks {first_name}"},
            {"day": 2, "channel": "sms", "action": "text", "template": "Call?"}]}))).await;
        let seq = s["id"].as_str().expect("a sequence").to_string();
        let (ada, bo) = (ids[0].clone(), ids[1].clone());
        let (_, outsider) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Out Sider", "email": "o@out.io"}))).await;
        let (sq, a, b) = (seq.clone(), ada.clone(), bo.clone());
        state.store.write_async(move |c| {
            c.execute("INSERT INTO crm_enrollments (sequence_id,contact_id,status,step,created,updated,copy) VALUES (?1,?2,'active',1,1,1,'{\"3\":\"My own note\"}')", [&sq, &a])?;
            c.execute("INSERT INTO crm_enrollments (sequence_id,contact_id,status,step,created,updated) VALUES (?1,?2,'replied',1,1,1)", [&sq, &b])?;
            for who in [&a, &b] {
                c.execute("INSERT INTO crm_touches (id,contact_id,channel,action,status,sequence,step,done_at,mailbox,body,sent_subject,sent_thread,created,updated) \
                    VALUES (?1,?2,'email','email','done',?3,1,1000,'a@try.io','Subject: Edited\n\nHi, edited before it went','Edited','th1',1,1)", rusqlite::params![format!("TP-{who}"), who, sq])?;
            }
            c.execute("INSERT INTO crm_interactions (id,contact_id,date,created,updated,direction,notes) VALUES ('IX-P',?1,'2026-12-08',1500,1500,'in','Tell me more')", [&b])?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();

        let (st, v) = call(&app, "GET", &format!("/sequences/{seq}/people/{ada}"), &w, None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let states: Vec<&str> = v["steps"].as_array().unwrap().iter().map(|x| x["state"].as_str().unwrap()).collect();
        assert_eq!(states, ["sent", "upcoming", "upcoming", "waits_for_accept", "unreachable"], "{v}");
        let s = |n: usize| v["steps"][n - 1].clone();
        // Sent: the words that went, not the template as it reads now.
        assert_eq!((s(1)["subject"].clone(), s(1)["body"].clone()), (json!("Edited"), json!("Hi, edited before it went")), "{v}");
        assert_eq!((s(1)["from"].clone(), s(1)["footer"].clone()), (json!(["a@try.io"]), json!(crate::api::crm_email::UNSUBSCRIBE_FOOTER)));
        // Not planned yet: filled for her, threaded under step 1, from the same inbox, and the hole is named.
        assert_eq!((s(2)["subject"].clone(), s(2)["body"].clone()), (json!("Re: Edited"), json!("Still CTO there? ")), "{v}");
        assert_eq!((s(2)["empty_fields"].clone(), s(2)["due_estimated"].clone(), s(2)["from"].clone()), (json!(["{deal}"]), json!(true), json!(["a@try.io"])), "{v}");
        // Her own copy beats the template.
        assert_eq!((s(3)["source"].clone(), s(3)["body"].clone()), (json!("own_copy"), json!("My own note")));
        assert_eq!((s(4)["body"].clone(), s(4)["due_date"].clone()), (json!("Thanks Ada"), json!("")), "no date is promised for a step that waits");

        // Bo replied: nothing after step 1 goes out, and the reply is shown.
        let (_, v) = call(&app, "GET", &format!("/sequences/{seq}/people/{bo}"), &w, None).await;
        assert_eq!((v["steps"][0]["reply"].clone(), v["steps"][1]["state"].clone()), (json!("Tell me more"), json!("not_sent")), "{v}");
        assert_eq!(v["steps"][3]["state"], "not_sent", "a reply ends the wait for an accept too: {v}");
        // Reading plans nothing and takes no one's draft.
        let (_, t) = call(&app, "GET", &format!("/touches?sequence={seq}"), &w, None).await;
        assert_eq!(t.as_array().unwrap().len(), 2, "{t}");
        let (st, _) = call(&app, "GET", &format!("/sequences/{seq}/people/{}", outsider["id"].as_str().unwrap()), &w, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn progress_shows_each_person_by_step_with_totals_and_rates_and_touches_filter_by_sequence() {
        let (app, state, mut ids) = app_with_people().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "amux-gtm")];
        for (n, e) in [("Dee Ell", "dee@delta.io"), ("Eve Fox", "eve@eps.io"), ("Fay Gee", "fay@zeta.io")] {
            let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": n, "email": e, "company": "Acme"}))).await;
            ids.push(p["id"].as_str().unwrap().to_string());
        }
        let mk = |name: &str| json!({"name": name, "steps": [{"day": 0, "channel": "email", "action": "email"},
            {"day": 2, "channel": "linkedin", "action": "connect"}, {"day": 1, "channel": "linkedin", "action": "dm", "after": "accepted"}]});
        let (_, s) = call(&app, "POST", "/sequences", &w, Some(mk("Progress"))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, s2) = call(&app, "POST", "/sequences", &w, Some(mk("Other"))).await;
        let other = s2["id"].as_str().unwrap().to_string();
        let (_, empty) = call(&app, "GET", &format!("/sequences/{other}/progress"), &w, None).await;
        assert_eq!((empty["measured"].clone(), empty["n_considered"].clone(), empty["per_step"][0]["bounce_rate"].clone()), (json!(true), json!(0), Value::Null), "{empty}");
        let (st, _) = call(&app, "GET", "/sequences/SEQ-NOPE/progress", &w, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        let (ada, bo, cy, dee, eve, fay) = (ids[0].clone(), ids[1].clone(), ids[2].clone(), ids[3].clone(), ids[4].clone(), ids[5].clone());
        let (sq, ot) = (seq.clone(), other.clone());
        let people = ids.clone();
        state.store.write_async(move |c| {
            for p in &people {
                c.execute("INSERT INTO crm_enrollments (sequence_id,contact_id,status,step,created,updated) VALUES (?1,?2,'active',1,1,1)", [&sq, p])?;
            }
            // (id, contact, step, channel, action, status, done_at, mailbox, accepted_at, sequence)
            let rows = vec![
                ("TT-1", &people[0], 1i64, "email", "email", "done", Some(1000i64), "a@try.io", None::<i64>, &sq),
                ("TT-2", &people[1], 1, "email", "email", "done", Some(1000), "b@try.io", None, &sq),
                ("TT-3", &people[2], 1, "email", "email", "skipped", None, "", None, &sq),
                ("TT-4", &people[3], 1, "email", "email", "drafted", None, "", None, &sq),
                ("TT-5", &people[4], 1, "email", "email", "done", Some(1000), "a@try.io", None, &sq),
                ("TT-6", &people[4], 2, "linkedin", "connect", "done", Some(2000), "", Some(3000), &sq),
                ("TT-7", &people[4], 3, "linkedin", "dm", "done", Some(4000), "", None, &sq),
                ("TT-8", &people[5], 1, "email", "email", "done", Some(1000), "b@try.io", None, &sq),
                ("TT-9", &people[0], 1, "email", "email", "planned", None, "", None, &ot),
            ];
            for (id, who, step, ch, ac, st, done, mb, acc, sid) in rows {
                c.execute("INSERT INTO crm_touches (id,contact_id,channel,action,status,sequence,step,done_at,mailbox,accepted_at,created,updated) \
                    VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1,1)", rusqlite::params![id, who, ch, ac, st, sid, step, done, mb, acc])?;
            }
            // Bo bounced after his send; Fay's bounce and message both came before hers.
            c.execute("UPDATE crm_contacts SET bounced_at=1200 WHERE id=?1", [&people[1]])?;
            c.execute("UPDATE crm_contacts SET bounced_at=500 WHERE id=?1", [&people[5]])?;
            c.execute("INSERT INTO crm_interactions (id,contact_id,date,created,updated,direction) VALUES ('IX-1',?1,'2026-12-08',1500,1500,'in')", [&people[0]])?;
            c.execute("INSERT INTO crm_interactions (id,contact_id,date,created,updated,direction) VALUES ('IX-2',?1,'2026-12-08',900,900,'in')", [&people[5]])?;
            c.execute("INSERT INTO crm_interactions (id,contact_id,date,created,updated,direction) VALUES ('IX-3',?1,'2026-12-08',5000,5000,'out')", [&people[4]])?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();

        let (st, v) = call(&app, "GET", &format!("/sequences/{seq}/progress"), &w, None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!((v["measured"].clone(), v["n_considered"].clone(), v["n_people"].clone()), (json!(true), json!(8), json!(6)), "{v}");
        let person = |id: &str| v["people"].as_array().unwrap().iter().find(|p| p["contact_id"] == id).unwrap().clone();
        let a1 = person(&ada)["steps"]["1"].clone();
        assert_eq!((a1["sent"].clone(), a1["sent_at"].clone(), a1["mailbox"].clone(), a1["delivered"].clone(), a1["replied"].clone(), a1["replied_at"].clone()),
            (json!(true), json!(1000), json!("a@try.io"), json!(true), json!(true), json!(1500)), "{a1}");
        assert_eq!((a1["opened"].clone(), a1["opened_reason"].clone(), a1["clicked"].clone(), a1["clicked_reason"].clone()),
            (Value::Null, json!("not_tracked"), Value::Null, json!("not_tracked")), "opens and clicks are never a measured 0: {a1}");
        let b1 = person(&bo)["steps"]["1"].clone();
        assert_eq!((b1["bounced"].clone(), b1["delivered"].clone(), b1["replied"].clone()), (json!(true), json!(false), json!(false)), "{b1}");
        let c1 = person(&cy)["steps"]["1"].clone();
        assert_eq!((c1["status"].clone(), c1["sent"].clone(), c1["delivered"].clone()), (json!("skipped"), json!(false), Value::Null), "{c1}");
        assert_eq!(person(&dee)["steps"]["1"]["status"], "drafted");
        let f1 = person(&fay)["steps"]["1"].clone();
        assert_eq!((f1["bounced"].clone(), f1["replied"].clone()), (json!(false), json!(false)), "a bounce or message before the send is not this send's: {f1}");
        let e = person(&eve);
        assert_eq!((e["steps"]["2"]["connect_sent"].clone(), e["steps"]["2"]["accepted"].clone(), e["steps"]["2"]["accepted_at"].clone(), e["steps"]["2"]["delivered"].clone()),
            (json!(true), json!(true), json!(3000), Value::Null), "{e}");
        assert_eq!((e["steps"]["3"]["dm_sent"].clone(), e["steps"]["3"]["replied"].clone()), (json!(true), json!(false)), "an outbound message is not a reply: {e}");
        assert!(person(&ada)["steps"].get("2").is_none(), "no touch, no cell");

        let s1 = v["per_step"][0].clone();
        assert_eq!((s1["enrolled"].clone(), s1["touched"].clone(), s1["sent"].clone(), s1["delivered"].clone(), s1["bounced"].clone(), s1["replied"].clone(),
            s1["skipped"].clone(), s1["drafted"].clone()), (json!(6), json!(6), json!(4), json!(3), json!(1), json!(1), json!(1), json!(1)), "{s1}");
        assert_eq!((s1["bounce_rate"].clone(), s1["reply_rate"].clone(), s1["accept_rate"].clone()), (json!(0.25), json!(0.25), Value::Null), "{s1}");
        let s2 = v["per_step"][1].clone();
        assert_eq!((s2["connects_sent"].clone(), s2["accepted"].clone(), s2["accept_rate"].clone(), s2["bounce_rate"].clone(), s2["reply_rate"].clone()),
            (json!(1), json!(1), json!(1.0), Value::Null, json!(0.0)), "no email sent at a LinkedIn step: its bounce rate is null, not 0: {s2}");
        let s3 = v["per_step"][2].clone();
        assert_eq!((s3["dms_sent"].clone(), s3["accept_rate"].clone(), s3["opened"].clone()), (json!(1), Value::Null, Value::Null), "{s3}");
        assert_eq!(v["totals"], json!({"enrolled": 6, "reached": 4, "replied": 1, "reply_rate": 0.25}), "{v}");

        // GET /touches?sequence= filters by sequence, and still by person.
        let (_, t) = call(&app, "GET", &format!("/touches?sequence={seq}"), &w, None).await;
        assert_eq!(t.as_array().unwrap().len(), 8, "{t}");
        assert!(t.as_array().unwrap().iter().all(|x| x["sequence"] == seq.as_str()));
        let (_, t) = call(&app, "GET", &format!("/touches?sequence={other}"), &w, None).await;
        assert_eq!(t.as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect::<Vec<_>>(), vec!["TT-9"]);
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={ada}"), &w, None).await;
        assert_eq!(t.as_array().unwrap().len(), 2, "{t}");
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={ada}&sequence={seq}"), &w, None).await;
        assert_eq!(t.as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect::<Vec<_>>(), vec!["TT-1"]);
    }
}
