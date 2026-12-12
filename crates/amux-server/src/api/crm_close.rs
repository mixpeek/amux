//! Closing the loop in the CRM (docs/design/crm-outbound-acceptance.md,
//! sections 10 to 16; owner 2026-11-27: "it barely covers closing, and
//! closing is the point ... all 34 rows could read Pass and a deal would still
//! never move past lead").
//!
//! Stages. Every stage change goes through [`move_stage`]: one row in
//! `crm_deal_stages` (from, to, when, who, why) and a `crm.deal.stage` event,
//! so the funnel counts a demo that later moved on or was lost. The rules,
//! checked by [`check_stage`] wherever a stage is set:
//!   - only the owner moves a deal to or from `proposal` or `won` (the human
//!     boundary: the agents drive to booked and nurtured; the owner prices and
//!     signs), refused as `crm_deal_owner_stage`;
//!   - `won` needs `amount` (the signed value) and `close_date` (`crm_deal_won_incomplete`);
//!     `mrr_usd` is optional, for a deal that really is a subscription;
//!   - `lost` needs a `lost_reason` from [`LOST_REASONS`] (`crm_deal_lost_reason`).
//!
//!   GET  /api/crm/deals/{id}/stages   the deal's stage history, oldest first
//!
//! The demo (rows 37 and 53). A deal reaching `demo` files one Needs-you card
//! for the owner, who runs the call ([`demo_handoff`]); the deal leaving
//! `demo` closes it. After the call, with its notes logged on the deal's person
//! as a `call` interaction (a `meeting` is a booking), or passed here as
//! `notes`, a worker or the owner says how it went:
//!   POST /api/crm/deals/{id}/demo-done   {to: trial|proposal, next_step, notes?}
//! A worker may move it to `trial`; `proposal` is the owner's, like every
//! pricing step. Refused without call notes (`crm_demo_done_no_call_notes`)
//! or off `demo` (`crm_demo_done_not_at_demo`).
//!
//! Replies. A worker reads each reply and records its intent:
//!   POST /api/crm/replies/{interaction_id}/intent
//!        {intent, why, follow_up_date?, do_not_contact?, lost_reason?, referral?: {name, email?, linkedin?, role?}}
//! with intent one of [`INTENTS`]. Reading it is the worker's judgement; the
//! server stores it on the interaction, makes the move it implies (section 11
//! of the plan) and emits `crm.reply.classified`.
//!
//! Measurement. GET /api/crm/funnel (group=sequence, cohort, campaign or signal) serves the `crm.funnel.v1` contract that
//! mixpeek's gtm-engine report reads: enrolled, contacted, replied, booked,
//! demoed, won and lost per sequence or cohort, each counted once per person,
//! with conversion per step and MRR. The names and their meanings stay fixed;
//! a change ships as v2 beside v1. `crm.funnel.changed` names what moved, so a
//! consumer re-reads instead of polling.
//!
//! Address check. Before the first cold email, [`check_email`]: the syntax, a
//! role address, a known disposable domain, and the domain's MX records over
//! the system resolver. Free; a paid mailbox-level check is the owner's
//! decision. POST /api/crm/contacts/{id}/check-email runs it on demand.

use super::calendar::query_rows_json;
use super::crm_accounts::{ev, now_secs, source_of, STAGES};
use super::{internal, AppState};
use crate::db::board_store::next_issue_id;
use crate::db::WriteOutcome;
use amux_core::revision::MutationKind;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/replies/{id}/intent", post(intent_route))
        .route("/funnel", get(funnel_route))
        .route("/deals/{id}/stages", get(stages_route))
        .route("/deals/{id}/demo-done", post(demo_done_route))
        .route("/contacts/{id}/check-email", post(check_email_route))
}

/// Stages only the owner moves a deal to or from.
pub const OWNER_STAGES: &[&str] = &["proposal", "won"];
pub const LOST_REASONS: &[&str] = &["no_budget", "no_need", "timing", "competitor", "no_response", "other"];
pub const INTENTS: &[&str] = &["interested", "book_later", "objection", "not_interested", "referral"];
/// Actions that reach nobody's inbox: not counted as "contacted" by the funnel,
/// whatever AMUX_CRM_AUTO_ACTIONS says, so the contract's meaning stays fixed.
const SILENT_ACTIONS: &[&str] = &["note", "follow", "like", "watch"];
pub const FUNNEL_CONTRACT: &str = "crm.funnel.v1";

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn slot<T>(s: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn rank(stage: &str) -> usize {
    STAGES.iter().position(|s| *s == stage).unwrap_or(0)
}

/// Whether a deal may move from `from` to `to` with these fields, and who is asking.
/// `deal` is the deal as it will be after the write (its current row with the
/// request's fields laid over it). Err is (verdict, message).
pub(crate) fn check_stage(from: &str, to: &str, deal: &Value, owner: bool) -> Result<(), (&'static str, String)> {
    if from == to {
        return Ok(());
    }
    if !owner && (OWNER_STAGES.contains(&to) || OWNER_STAGES.contains(&from)) {
        return Err(("crm_deal_owner_stage", format!(
            "only the owner moves a deal to or from {}: the agents drive to a booked meeting and keep it warm; the owner prices and signs", OWNER_STAGES.join(" or "))));
    }
    let has = |k: &str| match deal.get(k) {
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x > 0.0),
        Some(Value::String(s)) => !s.trim().is_empty(),
        _ => false,
    };
    if to == "won" {
        // The signed value and the day. A contract is not a subscription, so
        // mrr_usd is optional: set it on a deal that really is monthly.
        let missing: Vec<&str> = ["amount", "close_date"].into_iter().filter(|k| !has(k)).collect();
        if !missing.is_empty() {
            return Err(("crm_deal_won_incomplete", format!("a won deal needs {}", missing.join(", "))));
        }
    }
    if to == "lost" {
        let r = deal.get("lost_reason").and_then(Value::as_str).unwrap_or("");
        if !LOST_REASONS.contains(&r) {
            return Err(("crm_deal_lost_reason", format!("a lost deal needs lost_reason, one of {}", LOST_REASONS.join(", "))));
        }
    }
    Ok(())
}

/// Record a deal's first stage (a new deal), so its history starts where it does.
pub(crate) fn first_stage(conn: &rusqlite::Connection, deal: &str, stage: &str, by: &str, why: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO crm_deal_stages (deal_id, from_stage, to_stage, at, by, why) VALUES (?1,'',?2,?3,?4,?5)",
        rusqlite::params![deal, stage, now_secs(), by, why],
    )?;
    if stage == "demo" {
        demo_handoff(conn, deal)?;
    }
    Ok(())
}

fn demo_card_source(deal: &str) -> String {
    format!("crm-demo:{deal}")
}

/// The open Needs-you card for a deal's demo, if one is filed.
fn demo_card(conn: &rusqlite::Connection, deal: &str) -> Option<String> {
    conn.query_row(
        "SELECT id FROM issues WHERE source=?1 AND status NOT IN ('done','verified','discarded') ORDER BY created DESC LIMIT 1",
        [demo_card_source(deal)],
        |r| r.get(0),
    )
    .ok()
}

/// Row 53, the hand-off: a deal at `demo` is the owner's to run. One Needs-you
/// card per deal, on the owner's board, naming who is on the call, the next
/// step and the app, and saying what closes it. Filed in the same write as the
/// stage move, so a booking never reaches `demo` without it.
/// AMUX_CRM_DEMO_HANDOFF=0 files none.
pub(crate) fn demo_handoff(conn: &rusqlite::Connection, deal: &str) -> rusqlite::Result<Option<String>> {
    if crate::config::env_string("AMUX_CRM_DEMO_HANDOFF", "1").trim() == "0" || demo_card(conn, deal).is_some() {
        return Ok(None);
    }
    let row: Option<(String, String, String, String, String)> = conn
        .query_row(
            "SELECT d.title, COALESCE(a.name,''), d.contact_ids, d.next_step, d.asset_url FROM crm_deals d              LEFT JOIN crm_accounts a ON a.id=d.account_id WHERE d.id=?1",
            [deal],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok();
    let Some((title, account, contact_ids, next_step, asset_url)) = row else { return Ok(None) };
    let ids: Vec<String> = serde_json::from_str(&contact_ids).unwrap_or_default();
    let mut people = Vec::new();
    for id in &ids {
        if let Ok((name, role)) = conn.query_row("SELECT name, role FROM crm_contacts WHERE id=?1", [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            people.push(if role.is_empty() { format!("{name} ({id})") } else { format!("{name}, {role} ({id})") });
        }
    }
    let company = if account.is_empty() { title.clone() } else { account };
    let who = if people.is_empty() { company.clone() } else { format!("{} at {company}", people.join(", ")) };
    let mut desc = format!("Deal {deal} ({title}) reached demo: {who} booked a call.\n\nNext step: {next_step}");
    if !asset_url.is_empty() {
        desc.push_str(&format!("\n\nTheir app: {asset_url}"));
    }
    desc.push_str(&format!(
        "\n\nThe brief, the reply thread and the notes are on the deal and the person in the CRM tab. After the call, log the notes \
         (amux crm log <person> \"what was said\" type=call), then amux crm demo-done {deal} trial|proposal \"next step\". \
         That moves the deal and closes this card. proposal is yours; a worker may move it to trial."
    ));
    let short = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let issue = crate::db::board_store::NewIssue {
        title: short(&format!("Run the demo with {who}"), 180),
        desc,
        status: "needsyou".into(),
        session: None,
        item_type: "decision".into(),
        creator: "crm".into(),
        owner_type: "human".into(),
        due: None,
        due_time: None,
        reviewer: None,
        shepherd: None,
        gate: vec![],
        depends_on: vec![],
        tags: vec!["crm".into(), "crm-demo".into()],
        ask_type: Some("decision".into()),
        next_action: None,
        acceptance_criteria: None,
        ask_question: Some(short(&format!("Will you run the demo with {who}, then say whether it goes to trial or proposal?"), 300)),
        ask_unblocks: Some("The call notes and amux crm demo-done move the deal to trial or proposal with its next step, and close this card.".into()),
        ask_actor: Some(crate::api::turn_end::owner_name()),
        source: Some(demo_card_source(deal)),
        requested_by: None,
        callback_session: None,
        callback_prompt: None,
    };
    let card = crate::db::board_store::create_issue(conn, &issue, now_secs())?;
    tracing::info!(target: "amux::crm", deal = %deal, card = %card.id, measured = true, n_considered = 1,
        verdict = "crm_demo_handoff_filed", "a deal reached demo: the owner has a Needs-you card to run it");
    Ok(Some(card.id))
}

/// The deal left `demo`: close its hand-off card, saying where it went. A card
/// that will not move is logged, never left to look open in silence.
fn close_demo_card(conn: &rusqlite::Connection, deal: &str, to: &str, by: &str) -> rusqlite::Result<()> {
    let Some(card) = demo_card(conn, deal) else { return Ok(()) };
    let line = format!("the deal moved from demo to {to} ({by})");
    let opts = crate::db::advance::AdvanceOpts {
        gate_ack: true,
        skip_continuation: true,
        reason: Some(line.clone()),
        log_line: Some(format!("crm-demo:{deal} {line}")),
        ..Default::default()
    };
    let dest = if to == "lost" { "discarded" } else { "done" };
    if let Err(refusal) = crate::db::advance::advance(conn, &card, dest, "crm", &opts)? {
        tracing::warn!(target: "amux::crm", deal = %deal, card = %card, refusal = ?refusal, measured = true, n_considered = 1,
            verdict = "crm_demo_card_unmoved", "the deal left demo but its Needs-you card would not move");
    }
    Ok(())
}

/// Move a deal to `to`: the stage, `next_step` when given, one history row.
/// Returns the `crm.deal.stage` payload, or None when the deal is missing or
/// already there (then only `next_step` is written). The rules are the
/// caller's ([`check_stage`]); this writes what was allowed.
pub(crate) fn move_stage(conn: &rusqlite::Connection, deal: &str, to: &str, by: &str, why: &str, next_step: Option<&str>) -> rusqlite::Result<Option<Value>> {
    let cur: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT d.stage, d.title, d.account_id, COALESCE(a.name,'') FROM crm_deals d LEFT JOIN crm_accounts a ON a.id=d.account_id WHERE d.id=?1 AND d.deleted IS NULL",
            [deal],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok();
    let Some((from, title, account, account_name)) = cur else { return Ok(None) };
    let now = now_secs();
    if let Some(ns) = next_step {
        conn.execute("UPDATE crm_deals SET next_step=?2, updated=?3 WHERE id=?1", rusqlite::params![deal, ns, now])?;
    }
    if from == to {
        return Ok(None);
    }
    conn.execute("UPDATE crm_deals SET stage=?2, updated=?3 WHERE id=?1", rusqlite::params![deal, to, now])?;
    conn.execute(
        "INSERT INTO crm_deal_stages (deal_id, from_stage, to_stage, at, by, why) VALUES (?1,?2,?3,?4,?5,?6)",
        rusqlite::params![deal, &from, to, now, by, why],
    )?;
    let next: String = conn.query_row("SELECT next_step FROM crm_deals WHERE id=?1", [deal], |r| r.get(0)).unwrap_or_default();
    tracing::info!(target: "amux::crm", deal = %deal, from = %from, to = %to, by = %by, measured = true, n_considered = 1,
        verdict = "crm_deal_stage_moved", "a deal moved stage: {why}");
    if to == "demo" {
        demo_handoff(conn, deal)?;
    } else if from == "demo" {
        close_demo_card(conn, deal, to, by)?;
    }
    Ok(Some(json!({ "deal_id": deal, "title": title, "account_id": account, "account_name": account_name,
        "from": from, "to": to, "by": by, "why": why, "next_step": next })))
}

/// The person's open deal (theirs, or their company's), oldest first.
pub(crate) fn open_deal_for(conn: &rusqlite::Connection, contact: &str) -> Option<(String, String)> {
    let account: String = conn.query_row("SELECT account_id FROM crm_contacts WHERE id=?1", [contact], |r| r.get(0)).unwrap_or_default();
    conn.query_row(
        "SELECT id, stage FROM crm_deals WHERE deleted IS NULL AND stage NOT IN ('won','lost') \
         AND (contact_ids LIKE '%\"' || ?1 || '\"%' OR (?2<>'' AND account_id=?2)) ORDER BY created LIMIT 1",
        [contact, account.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .ok()
}

/// A new deal for a person, at `stage`, with its first history row.
pub(crate) fn open_deal(conn: &rusqlite::Connection, contact: &str, stage: &str, next_step: &str, source: &str, notes: &str) -> rusqlite::Result<String> {
    let (name, account, company): (String, String, String) = conn
        .query_row(
            "SELECT c.name, c.account_id, COALESCE(NULLIF(a.name,''), c.company) FROM crm_contacts c LEFT JOIN crm_accounts a ON a.id=c.account_id WHERE c.id=?1",
            [contact],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap_or_default();
    let id = next_issue_id(conn, "DEAL")?;
    let title = if company.trim().is_empty() { name } else { company };
    let now = now_secs();
    // A deal opened from a campaign's sequence belongs to that campaign.
    let campaign = super::crm_campaigns::of_contact(conn, contact);
    conn.execute(
        "INSERT INTO crm_deals (id,title,account_id,contact_ids,stage,next_step,notes,source,external,created,updated,campaign_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'{}',?9,?9,?10)",
        rusqlite::params![&id, title, account, json!([contact]).to_string(), stage, next_step, notes, source, now, campaign],
    )?;
    first_stage(conn, &id, stage, source, notes)?;
    Ok(id)
}

/// A booked meeting (row 35): the person's deal moves to `demo` (opened there
/// when they had none) with "prep the demo" as its next step, and a prep
/// touch is planned for whoever worked them. Returns (stage event, prep touch).
pub(crate) fn on_booking_deal(conn: &rusqlite::Connection, contact: &str) -> rusqlite::Result<(Option<Value>, Option<String>)> {
    let next = "prep the demo: read the brief, open the app, write the questions to ask";
    let stage = match open_deal_for(conn, contact) {
        Some((deal, stage)) if rank(&stage) < rank("demo") => move_stage(conn, &deal, "demo", "booking", "they booked a meeting", Some(next))?,
        Some(_) => None,
        None => {
            let deal = open_deal(conn, contact, "demo", next, "booking", "they booked a meeting")?;
            Some(json!({ "deal_id": deal, "from": "", "to": "demo", "by": "booking", "why": "they booked a meeting", "next_step": next }))
        }
    };
    // Whoever last worked this person prepares the demo.
    let assignee: String = conn
        .query_row("SELECT assignee FROM crm_touches WHERE contact_id=?1 AND assignee<>'' AND deleted IS NULL ORDER BY updated DESC LIMIT 1", [contact], |r| r.get(0))
        .unwrap_or_default();
    let open: bool = conn
        .query_row("SELECT 1 FROM crm_touches WHERE contact_id=?1 AND source='booking' AND status IN ('planned','drafted','approved') AND deleted IS NULL", [contact], |_| Ok(true))
        .unwrap_or(false);
    let prep = if open { None } else {
        let id = next_issue_id(conn, "TCH")?;
        let now = now_secs();
        conn.execute(
            "INSERT INTO crm_touches (id,contact_id,channel,action,body,due_date,assignee,status,sequence,step,source,created,updated) \
             VALUES (?1,?2,'other','note','',?3,?4,'planned','',0,'booking',?5,?5)",
            rusqlite::params![&id, contact, chrono::Local::now().format("%Y-%m-%d").to_string(), assignee, now],
        )?;
        Some(id)
    };
    Ok((stage, prep))
}

/// A call touch for today, for whoever last worked the person, unless one is
/// already open. A call reaches someone outside, so it waits for the owner's
/// approve like any touch; with no phone number on file the worker finds one.
fn plan_call(conn: &rusqlite::Connection, contact: &str) -> rusqlite::Result<Option<String>> {
    let open: bool = conn
        .query_row("SELECT 1 FROM crm_touches WHERE contact_id=?1 AND action='call' AND status IN ('planned','drafted','approved') AND deleted IS NULL", [contact], |_| Ok(true))
        .unwrap_or(false);
    if open {
        return Ok(None);
    }
    let assignee: String = conn
        .query_row("SELECT assignee FROM crm_touches WHERE contact_id=?1 AND assignee<>'' AND deleted IS NULL ORDER BY updated DESC LIMIT 1", [contact], |r| r.get(0))
        .unwrap_or_default();
    let id = next_issue_id(conn, "TCH")?;
    let now = now_secs();
    conn.execute(
        "INSERT INTO crm_touches (id,contact_id,channel,action,body,due_date,assignee,status,sequence,step,source,created,updated) \
         VALUES (?1,?2,'phone','call','',?3,?4,'planned','',0,'reply:interested',?5,?5)",
        rusqlite::params![&id, contact, chrono::Local::now().format("%Y-%m-%d").to_string(), assignee, now],
    )?;
    Ok(Some(id))
}

// ---- stage history ---------------------------------------------------------------------

async fn stages_route(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> {
        Ok(query_rows_json(&*store.read()?, "SELECT from_stage, to_stage, at, by, why FROM crm_deal_stages WHERE deal_id=?1 ORDER BY at, id", &[&id as &dyn rusqlite::ToSql])?)
    })
    .await
    {
        Ok(Ok(rows)) => Json(json!({ "stages": rows })).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

// ---- the demo is done ------------------------------------------------------------------

/// After-demo stages a demo-done may name.
pub const AFTER_DEMO: &[&str] = &["trial", "proposal"];

/// Row 37: after the call, with its notes logged, the deal moves to `trial` or
/// `proposal` with its next step, and the demo card closes.
async fn demo_done_route(State(state): State<AppState>, headers: HeaderMap, Path(deal): Path<String>, Json(body): Json<Value>) -> Response {
    let s = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (to, next_step, given_notes) = (s("to"), s("next_step"), s("notes"));
    if !AFTER_DEMO.contains(&to.as_str()) {
        return err(StatusCode::BAD_REQUEST, json!({ "error": format!("to is one of {}", AFTER_DEMO.join(", ")), "code": "crm_demo_done_stage" }));
    }
    if next_step.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "say what happens next: next_step", "code": "crm_demo_done_next_step" }));
    }
    let by = source_of(&json!({}), &headers);
    let owner = super::standing_approvals::is_owner_request(&headers);
    let out: Arc<Mutex<Option<IntentWrite>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let refuse = |st: StatusCode, code: &str, msg: String| {
                *slot(&w) = Some(Err((st, json!({ "error": msg, "code": code }))));
                Ok(WriteOutcome { applied: false, events: vec![] })
            };
            let row: Option<(String, String)> = conn
                .query_row("SELECT stage, contact_ids FROM crm_deals WHERE id=?1 AND deleted IS NULL", [&deal], |r| Ok((r.get(0)?, r.get(1)?)))
                .ok();
            let Some((stage, contact_ids)) = row else {
                return refuse(StatusCode::NOT_FOUND, "not_found", "no deal with that id".into());
            };
            if stage != "demo" {
                return refuse(StatusCode::CONFLICT, "crm_demo_done_not_at_demo", format!("the deal is at {stage}; demo-done moves a deal on from demo"));
            }
            if let Err((code, msg)) = check_stage(&stage, &to, &json!({}), owner) {
                return refuse(StatusCode::CONFLICT, code, msg);
            }
            // The call's notes: given here (logged now as a `call` on the
            // deal's first person), or a `call` logged on one of the deal's
            // people, or on the deal, since it reached demo. A `meeting` is
            // the booking, not the notes.
            let ids: Vec<String> = serde_json::from_str(&contact_ids).unwrap_or_default();
            let notes: Option<String> = if !given_notes.is_empty() {
                let Some(person) = ids.first() else {
                    return refuse(StatusCode::CONFLICT, "crm_demo_done_no_person", "the deal names no person to log the call on".into());
                };
                let id = ulid::Ulid::new().to_string();
                let now = now_secs();
                conn.execute(
                    "INSERT INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction,deal_id) VALUES (?1,?2,?3,'call',?4,?5,?5,'',?6)",
                    rusqlite::params![&id, person, chrono::Local::now().format("%Y-%m-%d").to_string(), &given_notes, now, &deal],
                )?;
                Some(id)
            } else {
                let since: i64 = conn
                    .query_row("SELECT COALESCE(MAX(at),0) FROM crm_deal_stages WHERE deal_id=?1 AND to_stage='demo'", [&deal], |r| r.get(0))
                    .unwrap_or(0);
                conn.query_row(
                    "SELECT id FROM crm_interactions WHERE type='call' AND TRIM(notes)<>'' AND created>=?3 \
                     AND (deal_id=?1 OR ?2 LIKE '%\"' || contact_id || '\"%') ORDER BY created DESC LIMIT 1",
                    rusqlite::params![&deal, &contact_ids, since],
                    |r| r.get(0),
                )
                .ok()
            };
            let Some(notes) = notes else {
                return refuse(StatusCode::CONFLICT, "crm_demo_done_no_call_notes", format!(
                    "log the call's notes first (amux crm log <person> \"what was said\" type=call, on one of {contact_ids}), or pass them as notes"));
            };
            let moved = move_stage(conn, &deal, &to, &by, &format!("demo done; call notes {notes}"), Some(&next_step))?;
            *slot(&w) = Some(Ok(json!({ "deal_id": deal, "to": to, "next_step": next_step, "call_notes": notes, "deal": moved })));
            Ok(WriteOutcome { applied: true, events: vec![ev("crm_deal", &deal, MutationKind::Updated)] })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let taken = slot(&out).take();
    match taken {
        Some(Ok(v)) => {
            if let Some(d) = v.get("deal").filter(|d| !d.is_null()) {
                super::crm_agent::emit(&state, "crm.deal.stage", d.clone()).await;
            }
            tracing::info!(target: "amux::crm", deal = %v["deal_id"].as_str().unwrap_or(""), to = %v["to"].as_str().unwrap_or(""),
                measured = true, n_considered = 1, verdict = "crm_demo_done", "a demo was done and the deal moved on");
            Json(v).into_response()
        }
        Some(Err((st, b))) => {
            tracing::info!(target: "amux::crm", code = %b["code"].as_str().unwrap_or(""), measured = true, n_considered = 1,
                verdict = "crm_demo_done_refused", "a demo-done was refused");
            err(st, b)
        }
        None => internal(anyhow::anyhow!("demo-done wrote nothing")),
    }
}

// ---- reply intent ----------------------------------------------------------------------

/// What an intent write did, or the status and body that refused it.
type IntentWrite = Result<Value, (StatusCode, Value)>;

async fn intent_route(State(state): State<AppState>, headers: HeaderMap, Path(ix): Path<String>, Json(body): Json<Value>) -> Response {
    let s = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let intent = s("intent");
    if !INTENTS.contains(&intent.as_str()) {
        return err(StatusCode::BAD_REQUEST, json!({ "error": format!("intent is one of {}", INTENTS.join(", ")), "code": "crm_intent_unknown" }));
    }
    let referral = body.get("referral").cloned().unwrap_or(Value::Null);
    if intent == "referral" && referral.get("name").and_then(Value::as_str).unwrap_or("").trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "a referral names the person: referral: {name, email?, linkedin?, role?}", "code": "crm_intent_referral_unnamed" }));
    }
    let by = source_of(&json!({}), &headers);
    let owner = super::standing_approvals::is_owner_request(&headers);
    let (why, follow, lost_reason) = (s("why"), s("follow_up_date"), s("lost_reason"));
    let dnc = body.get("do_not_contact").and_then(Value::as_bool) == Some(true);
    let booking_url = crate::config::env_string("AMUX_CRM_BOOKING_URL", "");
    let out: Arc<Mutex<Option<IntentWrite>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let row: Option<(String, String)> = conn
                .query_row("SELECT contact_id, direction FROM crm_interactions WHERE id=?1", [&ix], |r| Ok((r.get(0)?, r.get(1)?)))
                .ok();
            let Some((contact, _direction)) = row else {
                *slot(&w) = Some(Err((StatusCode::NOT_FOUND, json!({ "error": "no interaction with that id", "code": "not_found" }))));
                return Ok(WriteOutcome { applied: false, events: vec![] });
            };
            conn.execute("UPDATE crm_interactions SET intent=?2, intent_why=?3, updated=?4 WHERE id=?1", rusqlite::params![&ix, &intent, &why, now_secs()])?;
            let name: String = conn.query_row("SELECT name FROM crm_contacts WHERE id=?1", [&contact], |r| r.get(0)).unwrap_or_default();
            let mut stage_ev: Option<Value> = None;
            let mut referral_id: Option<String> = None;
            let mut call_touch: Option<String> = None;
            let mut note = String::new();
            let forward = |conn: &rusqlite::Connection, next: &str| -> rusqlite::Result<Option<Value>> {
                match open_deal_for(conn, &contact) {
                    Some((deal, stage)) if rank(&stage) < rank("qualification") => move_stage(conn, &deal, "qualification", &by, &format!("their reply reads {intent}"), Some(next)),
                    Some((deal, _)) => {
                        conn.execute("UPDATE crm_deals SET next_step=?2, updated=?3 WHERE id=?1", rusqlite::params![&deal, next, now_secs()])?;
                        Ok(None)
                    }
                    None => {
                        let deal = open_deal(conn, &contact, "qualification", next, &by, &format!("their reply reads {intent}"))?;
                        Ok(Some(json!({ "deal_id": deal, "from": "", "to": "qualification", "by": by, "why": format!("their reply reads {intent}"), "next_step": next })))
                    }
                }
            };
            match intent.as_str() {
                "interested" => {
                    let next = if booking_url.is_empty() { "push for a booked meeting".to_string() } else { format!("push for a booked meeting: {booking_url}") };
                    stage_ev = forward(conn, &next)?;
                    // Call every positive reply: a call planned for today, for whoever worked them.
                    call_touch = plan_call(conn, &contact)?;
                }
                "book_later" => {
                    let date = if follow.is_empty() { (chrono::Local::now().date_naive() + chrono::Duration::days(14)).format("%Y-%m-%d").to_string() } else { follow.clone() };
                    conn.execute("UPDATE crm_interactions SET follow_up_date=?2, follow_up_note=?3 WHERE id=?1",
                        rusqlite::params![&ix, &date, format!("they asked to talk later: {why}")])?;
                    stage_ev = forward(conn, &format!("follow up on {date}"))?;
                }
                "objection" => {
                    stage_ev = forward(conn, &format!("answer their objection: {why}"))?;
                }
                "not_interested" => {
                    let now = now_secs();
                    conn.execute("UPDATE crm_enrollments SET status='stopped', updated=?2 WHERE contact_id=?1 AND status='active'", rusqlite::params![&contact, now])?;
                    conn.execute("UPDATE crm_touches SET status='skipped', result='stopped: not interested', updated=?2 WHERE contact_id=?1 AND deleted IS NULL AND status IN ('planned','drafted','approved')",
                        rusqlite::params![&contact, now])?;
                    if dnc {
                        conn.execute("UPDATE crm_contacts SET status='do_not_contact', updated=?2 WHERE id=?1", rusqlite::params![&contact, now])?;
                    }
                    if let Some((deal, stage)) = open_deal_for(conn, &contact) {
                        let reason = if LOST_REASONS.contains(&lost_reason.as_str()) { lost_reason.clone() } else { "no_need".to_string() };
                        let deal_row = json!({ "lost_reason": reason });
                        match check_stage(&stage, "lost", &deal_row, owner) {
                            Ok(()) => {
                                conn.execute("UPDATE crm_deals SET lost_reason=?2 WHERE id=?1", rusqlite::params![&deal, &reason])?;
                                stage_ev = move_stage(conn, &deal, "lost", &by, &format!("not interested: {why}"), Some("none"))?;
                            }
                            Err((_, m)) => note = format!("the deal stays at {stage}: {m}"),
                        }
                    }
                }
                _ => {
                    // A referral: the person they named, at the same company, credited to them.
                    let r = |k: &str| referral.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
                    let (account, company): (String, String) = conn
                        .query_row("SELECT account_id, company FROM crm_contacts WHERE id=?1", [&contact], |x| Ok((x.get(0)?, x.get(1)?)))
                        .unwrap_or_default();
                    let id = next_issue_id(conn, "PPL")?;
                    let now = now_secs();
                    conn.execute(
                        "INSERT INTO crm_contacts (id,name,email,linkedin,role,company,account_id,source,notes,created,updated) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)",
                        rusqlite::params![&id, r("name"), r("email").to_lowercase(), r("linkedin"), r("role"), company, account,
                            format!("referral:{contact}"), format!("referred by {name}: {why}"), now],
                    )?;
                    referral_id = Some(id);
                }
            }
            let mut events = vec![ev("crm_contact", &contact, MutationKind::Updated)];
            if stage_ev.is_some() {
                events.push(ev("crm_deal", "", MutationKind::Updated));
            }
            if let Some(id) = &referral_id {
                events.push(ev("crm_contact", id, MutationKind::Created));
            }
            *slot(&w) = Some(Ok(json!({
                "interaction_id": ix, "contact_id": contact, "name": name, "intent": intent, "why": why,
                "deal": stage_ev, "referral_contact_id": referral_id, "call_touch_id": call_touch, "note": note,
            })));
            Ok(WriteOutcome { applied: true, events })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let taken = slot(&out).take();
    match taken {
        Some(Ok(v)) => {
            if let Some(d) = v.get("deal").filter(|d| !d.is_null()) {
                super::crm_agent::emit(&state, "crm.deal.stage", d.clone()).await;
            }
            super::crm_agent::emit(&state, "crm.reply.classified", v.clone()).await;
            emit_funnel_changed(&state, "reply_classified", v["contact_id"].as_str().unwrap_or("")).await;
            tracing::info!(target: "amux::crm", intent = %v["intent"].as_str().unwrap_or(""), measured = true, n_considered = 1,
                verdict = "crm_reply_classified", "a worker recorded what a reply means");
            Json(v).into_response()
        }
        Some(Err((st, b))) => err(st, b),
        None => internal(anyhow::anyhow!("intent wrote nothing")),
    }
}

// ---- the funnel ------------------------------------------------------------------------

/// `crm.funnel.changed`: what moved, and for whom. The numbers come from
/// GET /api/crm/funnel; the event tells a consumer to read them again.
pub(crate) async fn emit_funnel_changed(state: &AppState, reason: &str, contact: &str) {
    let store = state.store.clone();
    let c = contact.to_string();
    let seqs: Vec<String> = tokio::task::spawn_blocking(move || -> Vec<String> {
        let Ok(conn) = store.read() else { return vec![] };
        let Ok(mut q) = conn.prepare("SELECT sequence_id FROM crm_enrollments WHERE contact_id=?1") else { return vec![] };
        q.query_map([&c], |r| r.get::<_, String>(0)).map(|it| it.filter_map(Result::ok).collect()).unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    super::crm_agent::emit(state, "crm.funnel.changed", json!({ "contract": FUNNEL_CONTRACT, "reason": reason, "contact_id": contact, "sequences": seqs })).await;
}

#[derive(Default)]
struct Group {
    name: String,
    people: BTreeMap<String, [bool; 10]>,
    won_deals: HashSet<String>,
}

const STEPS: [&str; 7] = ["enrolled", "contacted", "replied", "booked", "demoed", "won", "lost"];
/// LinkedIn, beside the main steps: people sent a connect, and those who accepted it.
const LINKEDIN_STEPS: [&str; 2] = ["connects", "accepted"];
/// Leads: people whose reply a worker read as interested.
const LEAD_STEPS: [&str; 1] = ["interested"];

pub(crate) fn funnel(conn: &rusqlite::Connection, q: &HashMap<String, String>) -> rusqlite::Result<Value> {
    let group = q.get("group").map(String::as_str).unwrap_or("sequence");
    let (by_cohort, by_campaign, by_signal) = (group == "cohort", group == "campaign", group == "signal");
    let since_day = q.get("since").cloned().unwrap_or_default();
    let since_ts = chrono::NaiveDate::parse_from_str(&since_day, "%Y-%m-%d").ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0)).map(|t| t.and_utc().timestamp()).unwrap_or(0);
    let seq_f = q.get("sequence").cloned().unwrap_or_default();
    let cohort_f = q.get("cohort").cloned().unwrap_or_default();
    let campaign_f = q.get("campaign").cloned().unwrap_or_default();
    let signal_f = q.get("signal").cloned().unwrap_or_default();
    type Row = (String, String, String, String, i64, String, String, String, String);
    let rows: Vec<Row> = conn
        .prepare(
            "SELECT e.sequence_id, COALESCE(s.name,''), e.contact_id, e.cohort, e.created, e.status, COALESCE(s.campaign_id,''), COALESCE(cp.name,''), e.signal \
             FROM crm_enrollments e LEFT JOIN crm_sequences s ON s.id=e.sequence_id LEFT JOIN crm_campaigns cp ON cp.id=s.campaign_id AND cp.deleted IS NULL \
             WHERE e.created>=?1 AND (?2='' OR e.sequence_id=?2) AND (?3='' OR e.cohort=?3) AND (?4='' OR s.campaign_id=?4) AND (?5='' OR e.signal=?5)",
        )?
        .query_map(rusqlite::params![since_ts, &seq_f, &cohort_f, &campaign_f, &signal_f], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let silent = SILENT_ACTIONS.iter().map(|a| format!("'{a}'")).collect::<Vec<_>>().join(",");
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for (seq, seq_name, contact, cohort, at, status, campaign, campaign_name, signal) in &rows {
        let one = |sql: &str| -> bool { conn.query_row(sql, rusqlite::params![contact, at], |_| Ok(true)).unwrap_or(false) };
        let contacted = one(&format!("SELECT 1 FROM crm_touches WHERE contact_id=?1 AND deleted IS NULL AND status='done' AND COALESCE(done_at,updated)>=?2 AND action NOT IN ({silent}) LIMIT 1"));
        let replied = status == "replied" || one("SELECT 1 FROM crm_interactions WHERE contact_id=?1 AND direction='in' AND created>=?2 LIMIT 1");
        let booked = status == "booked" || one("SELECT 1 FROM crm_interactions WHERE contact_id=?1 AND type IN ('meeting','booking') AND created>=?2 LIMIT 1");
        let account: String = conn.query_row("SELECT account_id FROM crm_contacts WHERE id=?1", [contact], |r| r.get(0)).unwrap_or_default();
        let deals: Vec<(String, String)> = conn
            .prepare("SELECT id, stage FROM crm_deals WHERE deleted IS NULL AND (contact_ids LIKE '%\"' || ?1 || '\"%' OR (?2<>'' AND account_id=?2))")?
            .query_map([contact.as_str(), account.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let reached = |deal: &str, stages: &str| -> bool {
            conn.query_row(&format!("SELECT 1 FROM crm_deal_stages WHERE deal_id=?1 AND at>=?2 AND to_stage IN ({stages}) LIMIT 1"), rusqlite::params![deal, at], |_| Ok(true))
                .unwrap_or(false)
        };
        let demoed = deals.iter().any(|(d, _)| reached(d, "'demo','trial','proposal','won'"));
        let won: Vec<&String> = deals.iter().filter(|(d, _)| reached(d, "'won'")).map(|(d, _)| d).collect();
        let lost = deals.iter().any(|(d, st)| st == "lost" && reached(d, "'lost'"));
        let connects = one("SELECT 1 FROM crm_touches WHERE contact_id=?1 AND deleted IS NULL AND action='connect' AND status='done' AND COALESCE(done_at,updated)>=?2 LIMIT 1");
        let accepted = one("SELECT 1 FROM crm_touches WHERE contact_id=?1 AND deleted IS NULL AND action='connect' AND accepted_at>=?2 LIMIT 1");
        // A lead: a reply a worker read as interested (crm.reply.classified).
        let interested = one("SELECT 1 FROM crm_interactions WHERE contact_id=?1 AND intent='interested' AND created>=?2 LIMIT 1");
        let key = if by_signal { if signal.is_empty() { "(none)".to_string() } else { signal.clone() } }
            else if by_cohort { if cohort.is_empty() { "(none)".to_string() } else { cohort.clone() } }
            else if by_campaign { if campaign.is_empty() { "(none)".to_string() } else { campaign.clone() } }
            else { seq.clone() };
        let g = groups.entry(key).or_default();
        if by_campaign {
            g.name = if campaign.is_empty() { "No campaign".into() } else { campaign_name.clone() };
        } else if !by_cohort {
            g.name = seq_name.clone();
        }
        let flags = [true, contacted, replied, booked, demoed, !won.is_empty(), lost, connects, accepted, interested];
        let cur = g.people.entry(contact.clone()).or_insert([false; 10]);
        for (i, f) in flags.iter().enumerate() {
            cur[i] |= *f;
        }
        g.won_deals.extend(won.into_iter().cloned());
    }
    let mut out = Vec::new();
    for (key, g) in &groups {
        let count = |i: usize| g.people.values().filter(|f| f[i]).count() as i64;
        let c: Vec<i64> = (0..10).map(count).collect();
        let ratio = |a: i64, b: i64| if b == 0 { Value::Null } else { json!(((a as f64 / b as f64) * 10_000.0).round() / 10_000.0) };
        let (mut mrr, mut amount) = (0.0f64, 0.0f64);
        for d in &g.won_deals {
            let (m, a, cur): (Option<f64>, Option<f64>, String) = conn
                .query_row("SELECT mrr_usd, amount, currency FROM crm_deals WHERE id=?1", [d], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap_or((None, None, String::new()));
            mrr += m.unwrap_or(0.0);
            if cur.eq_ignore_ascii_case("USD") || cur.is_empty() {
                amount += a.unwrap_or(0.0);
            }
        }
        let mut row = json!({ "group": if by_signal { "signal" } else if by_cohort { "cohort" } else if by_campaign { "campaign" } else { "sequence" }, "key": key,
            "name": if by_cohort || by_signal { key.clone() } else { g.name.clone() } });
        for (i, step) in STEPS.iter().chain(LINKEDIN_STEPS.iter()).chain(LEAD_STEPS.iter()).enumerate() {
            row[*step] = json!(c[i]);
        }
        row["conversion"] = json!({
            "contacted_per_enrolled": ratio(c[1], c[0]), "replied_per_contacted": ratio(c[2], c[1]), "booked_per_replied": ratio(c[3], c[2]),
            "demoed_per_booked": ratio(c[4], c[3]), "won_per_demoed": ratio(c[5], c[4]), "won_per_enrolled": ratio(c[5], c[0]),
            "accepted_per_connect": ratio(c[8], c[7]), "interested_per_replied": ratio(c[9], c[2]),
        });
        row["mrr_usd"] = json!(mrr);
        // Contacts per lead: people contacted per interested reply (lower is
        // better; under 500 is good, 2,000 to 3,000 means the offer or the
        // segment needs work). Null until there is a lead.
        row["contacts_per_lead"] = if c[9] > 0 { json!(((c[1] as f64 / c[9] as f64) * 10.0).round() / 10.0) } else { Value::Null };
        row["won_amount_usd"] = json!(amount);
        out.push(row);
    }
    Ok(json!({
        "contract": FUNNEL_CONTRACT, "measured": true, "n_considered": rows.len(), "why_unmeasured": Value::Null,
        "since": since_day, "as_of": chrono::Utc::now().to_rfc3339(), "groups": out,
    }))
}

async fn funnel_route(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Value> { Ok(funnel(&*store.read()?, &q)?) }).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => {
            tracing::warn!(target: "amux::crm", measured = false, verdict = "crm_funnel_failed", "the funnel could not be read: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "contract": FUNNEL_CONTRACT, "measured": false, "n_considered": 0,
                "why_unmeasured": e.to_string(), "groups": [] }))).into_response()
        }
        Err(e) => internal(anyhow::anyhow!(e)),
    }
}

// ---- address check ---------------------------------------------------------------------

const ROLE_LOCALS: &[&str] = &["info", "sales", "support", "hello", "contact", "admin", "office", "team", "help", "billing", "jobs", "careers",
    "marketing", "press", "noreply", "no-reply", "webmaster", "postmaster", "abuse"];
const DISPOSABLE: &[&str] = &["mailinator.com", "guerrillamail.com", "10minutemail.com", "tempmail.com", "temp-mail.org", "yopmail.com",
    "trashmail.com", "sharklasers.com", "getnada.com", "dispostable.com", "maildrop.cc", "throwawaymail.com"];

/// No whitespace, control character or angle bracket: an address with one is
/// not an address, and in an SMTP command a CR or LF would start a new command
/// (land review F3: an imported address could have injected a message).
pub(crate) fn safe_address(a: &str) -> bool {
    !a.is_empty() && !a.chars().any(|c| c.is_whitespace() || c.is_control() || c == '<' || c == '>')
}

/// The free check of an address before a cold send. `mx` is the domain's MX
/// lookup: Some(true) found, Some(false) the domain has none, None the
/// lookup could not run (then `measured` is false and nothing is refused).
pub(crate) fn email_verdict(addr: &str, mx: Option<bool>) -> Value {
    let a = addr.trim().to_lowercase();
    let mut parts = a.splitn(2, '@');
    let (local, domain) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let syntax = !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.') && !domain.contains('@')
        && safe_address(&a);
    let role = ROLE_LOCALS.contains(&local);
    let disposable = DISPOSABLE.contains(&domain);
    let (ok, why) = if !syntax { (false, "not an email address") }
        else if disposable { (false, "a disposable mail domain") }
        else if mx == Some(false) { (false, "the domain takes no mail (no MX record)") }
        else { (true, "") };
    json!({ "address": a, "ok": ok, "why": why, "syntax": syntax, "role": role, "disposable": disposable, "mx": mx,
        "measured": mx.is_some() || !syntax || disposable, "checked_at": now_secs() })
}

/// The domain's MX records, asked of the first nameserver in /etc/resolv.conf
/// over UDP. None when no nameserver is configured or the lookup failed.
#[cfg(not(test))]
pub(crate) fn has_mx(domain: &str) -> Option<bool> {
    let ns = std::fs::read_to_string("/etc/resolv.conf").ok()?
        .lines().find_map(|l| l.trim().strip_prefix("nameserver").map(|s| s.trim().to_string()))?;
    let addr: std::net::IpAddr = ns.parse().ok()?;
    let sock = std::net::UdpSocket::bind(if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }).ok()?;
    sock.set_read_timeout(Some(std::time::Duration::from_secs(3))).ok()?;
    let id: u16 = (now_secs() & 0xffff) as u16;
    sock.send_to(&mx_query(id, domain), (addr, 53)).ok()?;
    let mut buf = [0u8; 1500];
    let (n, _) = sock.recv_from(&mut buf).ok()?;
    mx_answer(&buf[..n], id)
}

/// What a domain's mail server says about one mailbox, as Instantly's
/// verification does: connect to its MX on port 25, `RCPT TO` the address and
/// a made-up one at the same domain (a server that takes both is catch-all),
/// and hang up before any message. Some((exists, catch_all, detail)):
/// exists Some(false) is a refusal (5xx); None when the server would not say
/// (4xx, a greylist, a block). None overall when no server could be reached
/// (port 25 closed here): the check then says it did not look.
#[cfg(not(test))]
pub(crate) fn smtp_probe(addr: &str) -> Option<(Option<bool>, bool, String)> {
    use std::io::{BufRead, BufReader, Write};
    if !safe_address(addr) {
        return Some((Some(false), false, "not an address: whitespace, a control character or <>".into()));
    }
    let domain = addr.rsplit('@').next()?.to_lowercase();
    let ns = std::fs::read_to_string("/etc/resolv.conf").ok()?
        .lines().find_map(|l| l.trim().strip_prefix("nameserver").map(|s| s.trim().to_string()))?;
    let ip: std::net::IpAddr = ns.parse().ok()?;
    let sock = std::net::UdpSocket::bind(if ip.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }).ok()?;
    sock.set_read_timeout(Some(std::time::Duration::from_secs(3))).ok()?;
    let id: u16 = ((now_secs() >> 3) & 0xffff) as u16 ^ 0x5a5a;
    sock.send_to(&mx_query(id, &domain), (ip, 53)).ok()?;
    let mut buf = [0u8; 1500];
    let (n, _) = sock.recv_from(&mut buf).ok()?;
    let hosts = mx_hosts_answer(&buf[..n], id)?;
    let helo = crate::config::env_string("AMUX_CRM_SMTP_HELO", "localhost");
    for host in hosts.iter().take(2) {
        let Ok(mut addrs) = std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), 25)) else { continue };
        let Some(sa) = addrs.next() else { continue };
        let Ok(stream) = std::net::TcpStream::connect_timeout(&sa, std::time::Duration::from_secs(6)) else { continue };
        if stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).is_err() || stream.set_write_timeout(Some(std::time::Duration::from_secs(10))).is_err() {
            continue;
        }
        let mut w = match stream.try_clone() { Ok(w) => w, Err(_) => continue };
        let mut r = BufReader::new(stream);
        // One reply: its code, after any continuation lines ("250-...").
        let reply = |r: &mut BufReader<std::net::TcpStream>| -> Option<(u16, String)> {
            let mut last = String::new();
            for _ in 0..40 {
                let mut line = String::new();
                if r.read_line(&mut line).ok()? == 0 { return None; }
                last = line.trim_end().to_string();
                if last.as_bytes().get(3) != Some(&b'-') { break; }
            }
            Some((last.get(..3)?.parse().ok()?, last))
        };
        let say = |w: &mut std::net::TcpStream, r: &mut BufReader<std::net::TcpStream>, cmd: &str| -> Option<(u16, String)> {
            w.write_all(format!("{cmd}\r\n").as_bytes()).ok()?;
            reply(r)
        };
        let Some((220, _)) = reply(&mut r) else { continue };
        if !matches!(say(&mut w, &mut r, &format!("EHLO {helo}")), Some((250, _))) { continue; }
        if !matches!(say(&mut w, &mut r, "MAIL FROM:<>"), Some((250, _))) { continue; }
        let Some((code, text)) = say(&mut w, &mut r, &format!("RCPT TO:<{addr}>")) else { continue };
        let fake = format!("amux-check-{}@{domain}", now_secs() % 1_000_000_007);
        let catch_all = code / 100 == 2 && matches!(say(&mut w, &mut r, &format!("RCPT TO:<{fake}>")), Some((c, _)) if c / 100 == 2);
        // A server that drops the line at QUIT has already answered the question.
        if say(&mut w, &mut r, "QUIT").is_none() {
            tracing::debug!(target: "amux::crm", host = %host, verdict = "crm_smtp_probe_quit_unanswered", "the mail server closed before answering QUIT");
        }
        let exists = match code / 100 { 2 => Some(true), 5 => Some(false), _ => None };
        return Some((exists, catch_all, text.chars().take(160).collect()));
    }
    None
}

/// Tests never touch the network: `nobody@` is refused, `@catchall.` takes anything.
#[cfg(test)]
pub(crate) fn smtp_probe(addr: &str) -> Option<(Option<bool>, bool, String)> {
    let a = addr.to_lowercase();
    if a.starts_with("nobody@") {
        return Some((Some(false), false, "550 5.1.1 no such user".into()));
    }
    Some((Some(true), a.contains("@catchall."), "250 2.1.5 OK".into()))
}

/// A 5xx that names a blocklist refuses the connecting IP, not the recipient.
pub(crate) fn blocklist_refusal(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    ["spamhaus", "listed by pbl", " pbl", "zen.", "rbl", "blocklist", "blacklist", "listed by", "client host blocked", "ip blocked", "blocked using"]
        .iter()
        .any(|k| d.contains(k))
}

/// Fold the mailbox probe into a check: a refused mailbox fails it, as a
/// bounce would; a catch-all domain passes with `catch_all` set.
pub(crate) fn with_mailbox(mut v: Value, probe: Option<(Option<bool>, bool, String)>) -> Value {
    match probe {
        None => {
            v["mailbox"] = Value::Null;
            v["mailbox_measured"] = json!(false);
        }
        // A refusal of the PROBING MACHINE, not the mailbox (mxp-brand-a-day,
        // 12-08): mimecast answered "550 ... Listed by PBL, see
        // check.spamhaus..." because this Mac's residential IP is on the
        // Spamhaus PBL, and 58 of 59 SEQ-33 approvals were refused as "no such
        // mailbox". The real send goes through Gmail, which that list does
        // not touch. Unmeasured, the address check stands on its own.
        Some((Some(false), _, detail)) if blocklist_refusal(&detail) => {
            tracing::info!(target: "amux::crm", detail = %detail, measured = false, n_considered = 1,
                verdict = "crm_mailbox_probe_blocklisted", "the mail server refused this machine (a blocklist), not the mailbox");
            v["mailbox"] = Value::Null;
            v["mailbox_measured"] = json!(false);
            v["mailbox_detail"] = json!(detail);
            v["mailbox_unmeasured_why"] = json!("the mail server refused this machine's address (a blocklist), so the mailbox was not checked");
        }
        Some((exists, catch_all, detail)) => {
            v["mailbox"] = json!(exists);
            v["catch_all"] = json!(catch_all);
            v["mailbox_detail"] = json!(detail);
            v["mailbox_measured"] = json!(exists.is_some());
            if exists == Some(false) && v["ok"] == json!(true) {
                v["ok"] = json!(false);
                v["why"] = json!("the mail server says there is no such mailbox");
                v["measured"] = json!(true);
            }
        }
    }
    v
}

/// Tests never touch the network: reserved names (RFC 2606) take no mail, the rest do.
#[cfg(test)]
pub(crate) fn has_mx(domain: &str) -> Option<bool> {
    Some(!(domain.ends_with(".example") || domain.ends_with(".invalid")))
}

fn mx_query(id: u16, domain: &str) -> Vec<u8> {
    let mut q = Vec::with_capacity(32 + domain.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]); // recursion desired; one question
    for label in domain.trim_end_matches('.').split('.') {
        q.push(label.len().min(63) as u8);
        q.extend_from_slice(&label.as_bytes()[..label.len().min(63)]);
    }
    q.extend_from_slice(&[0, 0, 15, 0, 1]); // root, QTYPE MX, QCLASS IN
    q
}

/// The mail servers an MX answer names, lowest preference first. Empty for
/// none (or only a null MX); None for a reply that is not ours.
fn mx_hosts_answer(b: &[u8], id: u16) -> Option<Vec<String>> {
    if b.len() < 12 || u16::from_be_bytes([b[0], b[1]]) != id || b[2] & 0x80 == 0 || b[3] & 0x0f != 0 {
        return None;
    }
    let (qd, an) = (u16::from_be_bytes([b[4], b[5]]), u16::from_be_bytes([b[6], b[7]]));
    fn skip_name(b: &[u8], mut i: usize) -> Option<usize> {
        loop {
            let l = *b.get(i)? as usize;
            if l == 0 { return Some(i + 1); }
            if l & 0xc0 == 0xc0 { return Some(i + 2); }
            i += 1 + l;
        }
    }
    // Read a name, following compression pointers (bounded).
    fn read_name(b: &[u8], mut i: usize) -> Option<String> {
        let mut labels = Vec::new();
        for _ in 0..64 {
            let l = *b.get(i)? as usize;
            if l == 0 { break; }
            if l & 0xc0 == 0xc0 {
                i = ((l & 0x3f) << 8) | *b.get(i + 1)? as usize;
                continue;
            }
            labels.push(String::from_utf8_lossy(b.get(i + 1..i + 1 + l)?).to_string());
            i += 1 + l;
        }
        Some(labels.join("."))
    }
    let mut i = 12;
    for _ in 0..qd {
        i = skip_name(b, i)? + 4;
    }
    let mut out: Vec<(u16, String)> = Vec::new();
    for _ in 0..an {
        i = skip_name(b, i)?;
        let ty = u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]);
        let len = u16::from_be_bytes([*b.get(i + 8)?, *b.get(i + 9)?]) as usize;
        let rd = i + 10;
        if ty == 15 && len >= 3 {
            let pref = u16::from_be_bytes([*b.get(rd)?, *b.get(rd + 1)?]);
            let host = read_name(b, rd + 2)?;
            if !host.is_empty() {
                out.push((pref, host));
            }
        }
        i = rd + len;
    }
    out.sort();
    Some(out.into_iter().map(|(_, h)| h).collect())
}

/// Some(true) when the answer names a mail server, Some(false) for NXDOMAIN,
/// an empty answer, or only a "null MX" (RFC 7505: preference 0 and the root
/// as exchange, a domain saying it takes no mail), None for a reply that is
/// not ours or a server failure.
fn mx_answer(b: &[u8], id: u16) -> Option<bool> {
    if b.len() < 12 || u16::from_be_bytes([b[0], b[1]]) != id || b[2] & 0x80 == 0 {
        return None;
    }
    let rcode = b[3] & 0x0f;
    let (qd, an) = (u16::from_be_bytes([b[4], b[5]]), u16::from_be_bytes([b[6], b[7]]));
    match rcode {
        0 => {}
        3 => return Some(false),
        _ => return None,
    }
    if an == 0 {
        return Some(false);
    }
    // Skip a name: labels to a zero byte, or a 2-byte compression pointer.
    fn skip_name(b: &[u8], mut i: usize) -> Option<usize> {
        loop {
            let l = *b.get(i)? as usize;
            if l == 0 { return Some(i + 1); }
            if l & 0xc0 == 0xc0 { return Some(i + 2); }
            i += 1 + l;
        }
    }
    let mut i = 12;
    for _ in 0..qd {
        i = skip_name(b, i)? + 4;
    }
    let mut real = false;
    for _ in 0..an {
        i = skip_name(b, i)?;
        let ty = u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]);
        let len = u16::from_be_bytes([*b.get(i + 8)?, *b.get(i + 9)?]) as usize;
        let rd = i + 10;
        if ty == 15 && len >= 3 {
            // preference (2 bytes), then the exchange; a lone zero byte is the root.
            let null = len == 3 && b.get(rd + 2) == Some(&0);
            real |= !null;
        }
        i = rd + len;
    }
    Some(real)
}

/// Check a person's address and store the result on them (`email_check`).
pub(crate) async fn check_and_store(state: &AppState, contact: &str) -> Option<Value> {
    let store = state.store.clone();
    let c = contact.to_string();
    let email: String = tokio::task::spawn_blocking(move || -> Option<String> {
        store.read().ok()?.query_row("SELECT email FROM crm_contacts WHERE id=?1 AND deleted IS NULL", [&c], |r| r.get(0)).ok()
    })
    .await
    .ok()
    .flatten()?;
    if email.trim().is_empty() {
        return Some(json!({ "ok": false, "why": "no email address", "measured": true }));
    }
    let domain = email.rsplit('@').next().unwrap_or("").to_lowercase();
    // AMUX_CRM_MX_CHECK=0 turns the lookup off (the e2e servers, whose made-up
    // domains have no mail); the check then says it did not look.
    let mx = if crate::config::env_string("AMUX_CRM_MX_CHECK", "1") == "0" { None } else {
        tokio::task::spawn_blocking(move || has_mx(&domain)).await.ok().flatten()
    };
    let mut v = email_verdict(&email, mx);
    // The mailbox itself, when the domain takes mail (AMUX_CRM_SMTP_CHECK=0 skips it).
    if v["ok"] == json!(true) && mx == Some(true) && crate::config::env_string("AMUX_CRM_SMTP_CHECK", "1") != "0" {
        let a = email.clone();
        let probe = tokio::task::spawn_blocking(move || smtp_probe(&a)).await.ok().flatten();
        v = with_mailbox(v, probe);
    }
    let (c2, body) = (contact.to_string(), v.to_string());
    let _ = state
        .store
        .write_async(move |conn| {
            conn.execute("UPDATE crm_contacts SET email_check=?2 WHERE id=?1", rusqlite::params![&c2, &body])?;
            Ok(WriteOutcome { applied: true, events: vec![ev("crm_contact", &c2, MutationKind::Updated)] })
        })
        .await;
    tracing::info!(target: "amux::crm", contact = %contact, ok = v["ok"].as_bool().unwrap_or(false), measured = v["measured"].as_bool().unwrap_or(false),
        mailbox = ?v["mailbox"].as_bool(), catch_all = v["catch_all"].as_bool().unwrap_or(false),
        n_considered = 1, verdict = "crm_email_checked", "an address was checked before a cold send");
    Some(v)
}

async fn check_email_route(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match check_and_store(&state, &id).await {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, json!({ "error": "not found" })),
    }
}

#[cfg(test)]
mod tests {
    // An MX answer for acme.io naming two servers, the second by a compression
    // pointer back into the question; lowest preference first.
    #[test]
    fn an_mx_answer_names_its_mail_servers_in_preference_order() {
        let mut b = mx_query(7, "acme.io");
        b[2] = 0x81;
        b[3] = 0x80;
        b[7] = 2; // two answers
        let ans = |pref: u16, name: &[u8]| {
            let mut a = vec![0xc0, 12, 0, 15, 0, 1, 0, 0, 0, 60];
            a.extend_from_slice(&((name.len() + 2) as u16).to_be_bytes());
            a.extend_from_slice(&pref.to_be_bytes());
            a.extend_from_slice(name);
            a
        };
        b.extend(ans(20, &[3, b'a', b'l', b't', 0xc0, 12]));
        b.extend(ans(10, &[2, b'm', b'x', 0xc0, 12]));
        assert_eq!(mx_hosts_answer(&b, 7), Some(vec!["mx.acme.io".to_string(), "alt.acme.io".to_string()]));
        assert_eq!(mx_hosts_answer(&b, 8), None, "not our query");
        let v = with_mailbox(email_verdict("nobody@acme.io", Some(true)), smtp_probe("nobody@acme.io"));
        assert_eq!((v["ok"].as_bool(), v["mailbox"].as_bool()), (Some(false), Some(false)), "{v}");
        let v = with_mailbox(email_verdict("ada@catchall.io", Some(true)), smtp_probe("ada@catchall.io"));
        assert_eq!((v["ok"].as_bool(), v["catch_all"].as_bool()), (Some(true), Some(true)), "{v}");
        let inj = "a>\r\nRCPT TO:<victim@target.com>\r\nDATA\r\n@target.com";
        assert!(!safe_address(inj) && email_verdict(inj, Some(true))["ok"] == json!(false), "CR/LF never reaches an SMTP command");
        let v = with_mailbox(email_verdict("ada@acme.io", Some(true)), None);
        assert_eq!((v["ok"].as_bool(), v["mailbox_measured"].as_bool()), (Some(true), Some(false)), "a probe that could not run refuses nothing: {v}");
        // mxp-brand-a-day, 12-08: mimecast refused this Mac's residential IP
        // (Spamhaus PBL), which read as "no such mailbox" and refused 58
        // approvals. A blocklist refusal leaves the mailbox unmeasured.
        let pbl = "550 zen.mimecast.org Listed by PBL, see https://check.spamhaus.org/query/ip/1.2.3.4".to_string();
        let v = with_mailbox(email_verdict("jane@elfbeauty.com", Some(true)), Some((Some(false), false, pbl)));
        assert_eq!((v["ok"].as_bool(), v["mailbox_measured"].as_bool(), v["mailbox"].is_null()), (Some(true), Some(false), true), "{v}");
        assert!(v["mailbox_unmeasured_why"].as_str().unwrap_or("").contains("blocklist"), "{v}");
        let v = with_mailbox(email_verdict("jane@elfbeauty.com", Some(true)), Some((Some(false), false, "550 5.1.1 User unknown".into())));
        assert_eq!(v["ok"].as_bool(), Some(false), "a real no-such-user still fails: {v}");
    }

    use super::*;

    #[test]
    fn the_stage_rules_hold_the_owner_boundary_and_the_closing_fields() {
        let full = json!({ "amount": 12000, "close_date": "2026-12-01" });
        assert_eq!(check_stage("demo", "won", &full, false).unwrap_err().0, "crm_deal_owner_stage", "a worker cannot sign");
        assert_eq!(check_stage("proposal", "lost", &json!({ "lost_reason": "timing" }), false).unwrap_err().0, "crm_deal_owner_stage", "a lost proposal is the owner's");
        assert!(check_stage("demo", "won", &full, true).is_ok(), "a contract needs no monthly figure");
        assert_eq!(check_stage("demo", "won", &json!({ "amount": 12000 }), true).unwrap_err().0, "crm_deal_won_incomplete");
        assert_eq!(check_stage("demo", "lost", &json!({}), false).unwrap_err().0, "crm_deal_lost_reason");
        assert!(check_stage("demo", "lost", &json!({ "lost_reason": "no_budget" }), false).is_ok());
        assert!(check_stage("lead", "demo", &json!({}), false).is_ok(), "a worker moves a deal up to demo");
    }

    #[test]
    fn an_address_fails_on_syntax_a_throwaway_domain_or_no_mx_and_a_role_is_flagged() {
        assert_eq!(email_verdict("ada@acme.io", Some(true))["ok"], true);
        assert_eq!(email_verdict("ada@acme", Some(true))["ok"], false);
        assert_eq!(email_verdict("ada@mailinator.com", Some(true))["why"], "a disposable mail domain");
        assert_eq!(email_verdict("ada@nowhere.example", Some(false))["ok"], false);
        let v = email_verdict("info@acme.io", Some(true));
        assert_eq!((v["ok"].as_bool(), v["role"].as_bool()), (Some(true), Some(true)));
        let v = email_verdict("ada@acme.io", None);
        assert_eq!((v["ok"].as_bool(), v["measured"].as_bool()), (Some(true), Some(false)), "a lookup that could not run refuses nothing and says so");
    }

    #[test]
    fn an_mx_question_and_its_answers_read_as_dns_packets() {
        let q = mx_query(0x1234, "acme.io");
        assert_eq!(&q[..2], &[0x12, 0x34]);
        assert_eq!(&q[12..], &[4, b'a', b'c', b'm', b'e', 2, b'i', b'o', 0, 0, 15, 0, 1]);
        // A reply: header, the question echoed, one MX answer pointing at the question's name.
        let answer = |exchange: &[u8]| {
            let mut a = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
            a.extend_from_slice(&q[12..]);
            a.extend_from_slice(&[0xc0, 12, 0, 15, 0, 1, 0, 0, 1, 0]);
            a.extend_from_slice(&((2 + exchange.len()) as u16).to_be_bytes());
            a.extend_from_slice(&[0, 10]);
            a.extend_from_slice(exchange);
            a
        };
        assert_eq!(mx_answer(&answer(&[2, b'm', b'x', 0xc0, 12]), 0x1234), Some(true), "a real mail server");
        assert_eq!(mx_answer(&answer(&[0]), 0x1234), Some(false), "a null MX: the domain takes no mail");
        let mut none = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        none.extend_from_slice(&q[12..]);
        assert_eq!(mx_answer(&none, 0x1234), Some(false), "no records");
        none[3] = 0x83;
        assert_eq!(mx_answer(&none, 0x1234), Some(false), "NXDOMAIN");
        assert_eq!(mx_answer(&none, 0x9999), None, "not our question");
    }
    use crate::api::standing_approvals::tests::{call, test_state};

    async fn app() -> (Router, AppState) {
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(crate::api::crm_agent::routes())
            .merge(crate::api::crm_outbound::routes()).merge(routes()).with_state(state.clone());
        (app, state)
    }
    const OWNER: [(&str, &str); 1] = [("authorization", "Bearer owner-secret")];
    const W: [(&str, &str); 1] = [("x-amux-session", "amux-gtm")];

    fn events(state: &AppState, ty: &str) -> Vec<Value> {
        let conn = state.store.read().unwrap();
        let mut q = conn.prepare("SELECT data FROM session_events WHERE type=?1 ORDER BY id").unwrap();
        q.query_map([ty], |r| r.get::<_, String>(0)).unwrap().filter_map(Result::ok).map(|d| serde_json::from_str(&d).unwrap()).collect()
    }

    async fn reply(state: &AppState, contact: &str, text: &str) -> String {
        let (c, t, ix) = (contact.to_string(), text.to_string(), ulid::Ulid::new().to_string());
        let i2 = ix.clone();
        state.store.write_async(move |conn| {
            conn.execute("INSERT INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction) VALUES (?1,?2,'2026-11-27','email',?3,?4,?4,'in')",
                rusqlite::params![&i2, &c, &t, now_secs()])?;
            crate::api::crm_outbound::on_reply(conn, &c, &t)?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        ix
    }

    fn demo_cards(state: &AppState, deal: &str) -> Vec<(String, String, String)> {
        let conn = state.store.read().unwrap();
        let mut q = conn.prepare("SELECT id, status, COALESCE(ask_question,'') FROM issues WHERE source=?1 ORDER BY created").unwrap();
        q.query_map([format!("crm-demo:{deal}")], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().filter_map(Result::ok).collect()
    }

    #[tokio::test]
    async fn a_demo_hands_off_to_the_owner_and_demo_done_moves_it_on() {
        let (app, state) = app().await;
        let (_, a) = call(&app, "POST", "/accounts", &OWNER, Some(json!({"name": "Framewise", "domain": "framewise.io"}))).await;
        let acct = a["id"].as_str().unwrap().to_string();
        let (_, p) = call(&app, "POST", "/contacts", &OWNER, Some(json!({"name": "Omar Diaz", "role": "VP Content", "email": "omar@framewise.io", "account_id": acct}))).await;
        let omar = p["id"].as_str().unwrap().to_string();

        // Row 53: a booking opens the deal at demo and files one Needs-you card for the owner.
        call(&app, "POST", &format!("/contacts/{omar}/interactions"), &W, Some(json!({"type": "meeting", "notes": "booked via /demo", "direction": "in"}))).await;
        let (_, deals) = call(&app, "GET", "/deals", &OWNER, None).await;
        let deal = deals[0]["id"].as_str().unwrap().to_string();
        assert_eq!(deals[0]["stage"], "demo");
        let cards = demo_cards(&state, &deal);
        assert_eq!(cards.len(), 1, "{cards:?}");
        assert_eq!(cards[0].1, "needsyou");
        assert!(cards[0].2.contains("Omar Diaz") && cards[0].2.contains("Framewise"), "the ask names who is on the call: {}", cards[0].2);
        call(&app, "POST", &format!("/contacts/{omar}/interactions"), &W, Some(json!({"type": "meeting", "notes": "rebooked", "direction": "in"}))).await;
        assert_eq!(demo_cards(&state, &deal).len(), 1, "a second booking files no second card");

        // Row 37: the refusals.
        let path = format!("/deals/{deal}/demo-done");
        let (st, r) = call(&app, "POST", &path, &W, Some(json!({"to": "proposal", "next_step": "send pricing"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_deal_owner_stage")), "pricing is the owner's");
        let (st, r) = call(&app, "POST", &path, &W, Some(json!({"to": "trial", "next_step": "set up the trial"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_demo_done_no_call_notes")), "the booking is not the call's notes: {r}");
        let (st, r) = call(&app, "POST", &path, &W, Some(json!({"to": "trial"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::BAD_REQUEST, Some("crm_demo_done_next_step")));
        let (st, r) = call(&app, "POST", &path, &W, Some(json!({"to": "won", "next_step": "x"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::BAD_REQUEST, Some("crm_demo_done_stage")));
        assert_eq!(demo_cards(&state, &deal)[0].1, "needsyou", "a refused demo-done leaves the card open");

        // The call's notes land; the worker moves it to trial with the next step, and the card closes.
        call(&app, "POST", &format!("/contacts/{omar}/interactions"), &W, Some(json!({"type": "call", "notes": "wants a 2-week trial on their archive"}))).await;
        let (st, v) = call(&app, "POST", &path, &W, Some(json!({"to": "trial", "next_step": "load their archive into the trial"}))).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let (_, d) = call(&app, "GET", &format!("/deals/{deal}"), &OWNER, None).await;
        assert_eq!((d["stage"].as_str(), d["next_step"].as_str()), (Some("trial"), Some("load their archive into the trial")));
        assert_eq!(demo_cards(&state, &deal)[0].1, "done", "leaving demo closes the hand-off");
        let (st, r) = call(&app, "POST", &path, &W, Some(json!({"to": "trial", "next_step": "again"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_demo_done_not_at_demo")));
        assert!(events(&state, "crm.deal.stage").iter().any(|e| e["deal_id"] == deal.as_str() && e["to"] == "trial"));

        // The owner may go straight to proposal, passing the notes in the same call.
        let (_, p2) = call(&app, "POST", "/contacts", &OWNER, Some(json!({"name": "Lea Moss", "email": "lea@cutline.tv"}))).await;
        let lea = p2["id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/contacts/{lea}/interactions"), &W, Some(json!({"type": "meeting", "notes": "booked", "direction": "in"}))).await;
        let (_, deals) = call(&app, "GET", "/deals", &OWNER, None).await;
        let deal2 = deals.as_array().unwrap().iter().find(|d| d["id"] != deal.as_str()).unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(demo_cards(&state, &deal2).len(), 1);
        let (st, v) = call(&app, "POST", &format!("/deals/{deal2}/demo-done"), &OWNER,
            Some(json!({"to": "proposal", "next_step": "send the pricing proposal by Friday", "notes": "two teams, wants SSO"}))).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let notes_id = v["call_notes"].as_str().unwrap().to_string();
        let (ty, deal_of): (String, String) = state.store.read().unwrap()
            .query_row("SELECT type, deal_id FROM crm_interactions WHERE id=?1", [&notes_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((ty.as_str(), deal_of.as_str()), ("call", deal2.as_str()), "the notes are logged as a call on the deal");
        assert_eq!(demo_cards(&state, &deal2)[0].1, "done");
    }

    #[tokio::test]
    async fn a_deal_runs_from_reply_to_won_and_the_funnel_counts_each_step_once() {
        let (app, state) = app().await;
        let (_, a) = call(&app, "POST", "/accounts", &OWNER, Some(json!({"name": "Renderwell", "domain": "renderwell.io"}))).await;
        let acct = a["id"].as_str().unwrap().to_string();
        let (_, p) = call(&app, "POST", "/contacts", &OWNER, Some(json!({"name": "Nina Park", "email": "nina@renderwell.io", "account_id": acct}))).await;
        let nina = p["id"].as_str().unwrap().to_string();
        let (_, s) = call(&app, "POST", "/sequences", &W, Some(json!({"name": "IP check", "steps": [
            {"channel": "email", "action": "email", "template": "Hi {first_name}, the app: {asset_url}"}, {"day": 3, "channel": "linkedin", "action": "dm"}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &W, Some(json!({"contact_ids": [nina.clone()], "cohort": "ip-check-2026-12", "signal": "Hiring"}))).await;
        let t1 = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{t1}/approve"), &OWNER, None).await;
        call(&app, "POST", &format!("/touches/{t1}/done"), &W, Some(json!({"result": "sent"}))).await;

        // A reply opens the deal at lead; the worker reads it as interested and it moves to qualification.
        let ix = reply(&state, &nina, "sounds interesting, tell me more").await;
        let (_, deals) = call(&app, "GET", "/deals", &OWNER, None).await;
        let deal = deals[0]["id"].as_str().unwrap().to_string();
        assert_eq!(deals[0]["stage"], "lead", "a reply alone does not say yes");
        let (st, v) = call(&app, "POST", &format!("/replies/{ix}/intent"), &W, Some(json!({"intent": "interested", "why": "asked for more"}))).await;
        assert_eq!((st, v["deal"]["to"].as_str()), (StatusCode::OK, Some("qualification")), "{v}");
        let call_id = v["call_touch_id"].as_str().expect("an interested reply plans a call").to_string();
        let (_, ct) = call(&app, "GET", &format!("/touches?contact_id={nina}"), &OWNER, None).await;
        assert!(ct.as_array().unwrap().iter().any(|t| t["id"] == call_id.as_str() && t["action"] == "call" && t["status"] == "planned" && t["assignee"] == "amux-gtm"), "{ct}");
        let (st, _) = call(&app, "POST", &format!("/replies/{ix}/intent"), &W, Some(json!({"intent": "maybe"}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "an intent outside the five is refused");

        // The deal's app reaches the next draft.
        call(&app, "PATCH", &format!("/deals/{deal}"), &W, Some(json!({"asset_url": "https://apps.example/renderwell"}))).await;
        let filled = { let conn = state.store.read().unwrap(); crate::api::crm_outbound::fill(&conn, "see {asset_url} for {deal}", &nina) };
        assert_eq!(filled, "see https://apps.example/renderwell for Renderwell");

        // A booking moves it to demo and plans the prep touch.
        let (st, _) = call(&app, "POST", &format!("/contacts/{nina}/interactions"), &W, Some(json!({"type": "meeting", "notes": "calendly abc", "direction": "in"}))).await;
        assert_eq!(st, StatusCode::CREATED);
        let (_, d) = call(&app, "GET", &format!("/deals/{deal}"), &OWNER, None).await;
        assert_eq!((d["stage"].as_str(), d["next_step"].as_str().map(|s| s.starts_with("prep the demo"))), (Some("demo"), Some(true)), "{d}");
        let (_, touches) = call(&app, "GET", &format!("/touches?contact_id={nina}"), &OWNER, None).await;
        assert!(touches.as_array().unwrap().iter().any(|t| t["source"] == "booking" && t["status"] == "planned" && t["assignee"] == "amux-gtm"), "{touches}");

        // The human boundary: a worker cannot sign; the owner needs the closing fields.
        let (st, r) = call(&app, "PATCH", &format!("/deals/{deal}"), &W, Some(json!({"stage": "won", "amount": 12000, "mrr_usd": 1000, "close_date": "2026-12-20"}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_deal_owner_stage")));
        let (st, r) = call(&app, "PATCH", &format!("/deals/{deal}"), &OWNER, Some(json!({"stage": "won", "amount": 12000}))).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::CONFLICT, Some("crm_deal_won_incomplete")));
        let (_, d) = call(&app, "GET", &format!("/deals/{deal}"), &OWNER, None).await;
        assert_eq!((d["stage"].as_str(), d["amount"].as_f64()), (Some("demo"), None), "a refused move writes nothing");
        let (st, _) = call(&app, "PATCH", &format!("/deals/{deal}"), &OWNER, Some(json!({"stage": "won", "amount": 12000, "close_date": "2026-12-20"}))).await;
        assert_eq!(st, StatusCode::OK);

        let (_, h) = call(&app, "GET", &format!("/deals/{deal}/stages"), &OWNER, None).await;
        let path: Vec<&str> = h["stages"].as_array().unwrap().iter().map(|x| x["to_stage"].as_str().unwrap()).collect();
        assert_eq!(path, vec!["lead", "qualification", "demo", "won"]);
        let moves: Vec<String> = events(&state, "crm.deal.stage").iter().map(|e| e["to"].as_str().unwrap().to_string()).collect();
        assert_eq!(moves, vec!["qualification", "demo", "won"], "each move is an event");
        assert_eq!(events(&state, "crm.reply.classified").len(), 1);

        let (_, f) = call(&app, "GET", "/funnel", &OWNER, None).await;
        assert_eq!((f["contract"].as_str(), f["measured"].as_bool(), f["n_considered"].as_i64()), (Some("crm.funnel.v1"), Some(true), Some(1)));
        let g = &f["groups"][0];
        let counts: Vec<i64> = STEPS.iter().map(|k| g[*k].as_i64().unwrap()).collect();
        assert_eq!(counts, vec![1, 1, 1, 1, 1, 1, 0], "{g}");
        assert_eq!((g["key"].as_str(), g["mrr_usd"].as_f64(), g["won_amount_usd"].as_f64()), (Some(seq.as_str()), Some(0.0), Some(12000.0)));
        assert_eq!(g["conversion"]["won_per_enrolled"].as_f64(), Some(1.0));
        let (_, f) = call(&app, "GET", "/funnel?group=cohort", &OWNER, None).await;
        assert_eq!(f["groups"][0]["key"], "ip-check-2026-12");
        // Split by the signal that put her on the list; her interested reply is a lead.
        let (_, f) = call(&app, "GET", "/funnel?group=signal", &OWNER, None).await;
        let g = &f["groups"][0];
        assert_eq!((g["key"].as_str(), g["interested"].as_i64(), g["contacts_per_lead"].as_f64()), (Some("hiring"), Some(1), Some(1.0)), "{g}");

        // Lost later: still demoed and won in the history, now counted lost.
        call(&app, "PATCH", &format!("/deals/{deal}"), &OWNER, Some(json!({"stage": "lost", "lost_reason": "no_budget"}))).await;
        let (_, f) = call(&app, "GET", "/funnel", &OWNER, None).await;
        assert_eq!((f["groups"][0]["demoed"].as_i64(), f["groups"][0]["lost"].as_i64()), (Some(1), Some(1)));
    }

    #[tokio::test]
    async fn each_intent_makes_its_move() {
        let (app, state) = app().await;
        let mut ids = vec![];
        for n in ["Jon Bell", "Maya Ortiz", "Sam Reed", "Leah Wu"] {
            let (_, p) = call(&app, "POST", "/contacts", &OWNER, Some(json!({"name": n, "email": format!("{}@x.io", n.split(' ').next().unwrap().to_lowercase())}))).await;
            ids.push(p["id"].as_str().unwrap().to_string());
        }
        let (_, s) = call(&app, "POST", "/sequences", &W, Some(json!({"name": "s", "stop_on_reply": false, "steps": [{"channel": "linkedin", "action": "dm"}, {"day": 3, "channel": "email", "action": "email"}]}))).await;
        let seq = s["id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/sequences/{seq}/enroll"), &W, Some(json!({"contact_ids": ids.clone()}))).await;

        let ix = reply(&state, &ids[0], "not for us").await;
        let (_, v) = call(&app, "POST", &format!("/replies/{ix}/intent"), &W, Some(json!({"intent": "not_interested", "why": "they said no", "do_not_contact": true}))).await;
        assert_eq!(v["deal"]["to"], "lost", "{v}");
        let (_, p) = call(&app, "GET", &format!("/contacts/{}", ids[0]), &OWNER, None).await;
        assert_eq!(p["status"], "do_not_contact");
        let (_, t) = call(&app, "GET", &format!("/touches?contact_id={}", ids[0]), &OWNER, None).await;
        assert!(t.as_array().unwrap().iter().all(|x| x["status"] == "skipped"), "their sequence stopped: {t}");

        let ix = reply(&state, &ids[1], "ping me in january").await;
        call(&app, "POST", &format!("/replies/{ix}/intent"), &W, Some(json!({"intent": "book_later", "follow_up_date": "2027-01-10"}))).await;
        let fu: String = state.store.read().unwrap().query_row("SELECT follow_up_date FROM crm_interactions WHERE id=?1", [&ix], |r| r.get(0)).unwrap();
        assert_eq!(fu, "2027-01-10");

        let ix = reply(&state, &ids[2], "we already use another tool").await;
        let (_, v) = call(&app, "POST", &format!("/replies/{ix}/intent"), &W, Some(json!({"intent": "objection", "why": "uses another tool"}))).await;
        assert_eq!(v["deal"]["next_step"], "answer their objection: uses another tool");

        let ix = reply(&state, &ids[3], "talk to my colleague Ana").await;
        let (st, _) = call(&app, "POST", &format!("/replies/{ix}/intent"), &W, Some(json!({"intent": "referral"}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "a referral names someone");
        let (_, v) = call(&app, "POST", &format!("/replies/{ix}/intent"), &W, Some(json!({"intent": "referral", "why": "owns the media library", "referral": {"name": "Ana Silva", "email": "Ana@X.io"}}))).await;
        let rid = v["referral_contact_id"].as_str().unwrap();
        let (_, r) = call(&app, "GET", &format!("/contacts/{rid}"), &OWNER, None).await;
        assert_eq!((r["email"].as_str(), r["source"].as_str()), (Some("ana@x.io"), Some(format!("referral:{}", ids[3]).as_str())));
    }

    #[tokio::test]
    async fn cold_outreach_skips_customers_competitors_the_owners_deals_bad_addresses_and_a_busy_account() {
        let (app, state) = app().await;
        let acct = |name: &'static str, tags: Value| { let app = app.clone(); async move {
            let (_, a) = call(&app, "POST", "/accounts", &OWNER, Some(json!({"name": name, "tags": tags}))).await;
            a["id"].as_str().unwrap().to_string() } };
        let (small, rival, signed) = (acct("Small Co", json!([])).await, acct("Rival", json!(["competitor"])).await, acct("Signed", json!([])).await);
        let person = |name: &'static str, account: String| { let app = app.clone(); async move {
            let (_, p) = call(&app, "POST", "/contacts", &OWNER, Some(json!({"name": name, "email": format!("{}@small.io", name.to_lowercase()), "account_id": account,
                // A LinkedIn DM is approved only with a profile to send it to (AF-1701).
                "linkedin": format!("https://www.linkedin.com/in/{}-small", name.to_lowercase())}))).await;
            p["id"].as_str().unwrap().to_string() } };
        let (a, b, r, c) = (person("Ann", small.clone()).await, person("Bea", small.clone()).await, person("Rex", rival).await, person("Cal", signed.clone()).await);
        call(&app, "POST", "/deals", &OWNER, Some(json!({"title": "Signed", "account_id": signed, "stage": "won", "amount": 1, "mrr_usd": 1, "close_date": "2026-11-01"}))).await;
        let touch = |c: &str, ch: &'static str, ac: &'static str| { let app = app.clone(); let c = c.to_string(); async move {
            call(&app, "POST", "/touches", &W, Some(json!({"contact_id": c, "channel": ch, "action": ac, "body": "hi"}))).await } };
        assert_eq!(touch(&r, "linkedin", "dm").await.1["code"], "crm_touch_competitor");
        assert_eq!(touch(&c, "linkedin", "dm").await.1["code"], "crm_touch_customer");

        // Ann is reached; Bea at the same small company waits a week.
        let (st, t) = touch(&a, "linkedin", "dm").await;
        assert_eq!(st, StatusCode::CREATED, "{t}");
        let id = t["id"].as_str().unwrap().to_string();
        call(&app, "POST", &format!("/touches/{id}/approve"), &OWNER, None).await;
        call(&app, "POST", &format!("/touches/{id}/done"), &W, Some(json!({"result": "sent"}))).await;
        assert_eq!(touch(&b, "linkedin", "dm").await.1["code"], "crm_touch_account_cooldown");
        // A like is no outreach: it runs on its own and holds nothing.
        let (_, l) = call(&app, "POST", "/touches", &W, Some(json!({"contact_id": b, "channel": "linkedin", "action": "like"}))).await;
        let (st, _) = call(&app, "POST", &format!("/touches/{}/done", l["id"].as_str().unwrap()), &W, Some(json!({"result": "liked"}))).await;
        assert_eq!(st, StatusCode::OK, "a like needs no approval");

        // The owner's own deal at the company keeps workers out, even beside a
        // worker's deal there that was opened first (land review F1).
        call(&app, "POST", "/deals", &OWNER, Some(json!({"title": "A worker's", "account_id": small, "owner": "worker-1"}))).await;
        call(&app, "POST", "/deals", &OWNER, Some(json!({"title": "Owner's", "account_id": small, "owner": "owner"}))).await;
        assert_eq!(touch(&a, "x", "dm").await.1["code"], "crm_touch_owner_deal");

        // An address that failed its check holds email only.
        let (bad, _) = (person("Dee", String::new()).await, ());
        let b2 = bad.clone();
        state.store.write_async(move |conn| {
            conn.execute("UPDATE crm_contacts SET email_check=?2 WHERE id=?1", rusqlite::params![&b2, email_verdict("dee@nowhere.example", Some(false)).to_string()])?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        assert_eq!(touch(&bad, "email", "email").await.1["code"], "crm_touch_address_unverified");
        assert_eq!(touch(&bad, "linkedin", "dm").await.0, StatusCode::CREATED);
    }
}
