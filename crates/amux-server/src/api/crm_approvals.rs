//! Drafted CRM touches on the owner's Needs-you approvals screen (owner, via
//! mixpeek-ops-server, 2026-11-30: 94 drafted touches showed in the CRM tab's
//! Outbound review and nowhere else, because CRM touches filed no approval card).
//!
//! Drafts are asked about in BATCHES: one card per worker and campaign (or
//! sequence, for one outside a campaign), kind `crm`, item `<assignee>|<group>`.
//! Approve on the card approves every draft still in the batch through the
//! CRM's own approve route (each keeps its own checks: a paused campaign, a
//! mailbox cap, an opt-out); Reject declines them with the owner's note, which
//! their worker reads. A batch whose drafts were all approved or declined
//! elsewhere (the CRM tab) closes its card; new drafts after a decision file a
//! new card. [`sync`] runs after every draft, approve and decline, and on the
//! crm-watch tick as a backstop.
//!
//! A touch in a sequence is not asked one by one (owner, 2026-12-09: "click
//! approve for the sequence and all go out"): a sequence whose drafts no
//! approval covers files ONE card, item `seq:<SEQ-id>`, whose Approve approves
//! the sequence at the version the card shows (api/crm_seq_approval.rs) and
//! whose Reject declines the drafts waiting on it. Only touches with no
//! sequence, and ones the owner held, are batched as before.
//!
//! Log verdicts: crm_approval_card_filed, crm_approval_card_updated,
//! crm_approval_card_closed, crm_approval_batch_decided,
//! crm_approval_card_superseded.

use super::approval_cards::{self, Ask};
use super::AppState;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

pub const KIND: &str = "crm";

/// One batch of drafts: who drafted them and for which campaign or sequence.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    pub key: String,
    pub assignee: String,
    pub group: String,
    pub label: String,
    pub touches: Vec<String>,
    pub people: usize,
    pub channels: Vec<String>,
}

/// Every batch with drafted outward touches, largest first.
pub fn batches(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<Batch>> {
    let mut st = conn.prepare(
        "SELECT t.id, t.assignee, t.sequence, COALESCE(s.campaign_id,''), COALESCE(s.name,''), COALESCE(c.name,''), \
         t.channel, t.action FROM crm_touches t \
         LEFT JOIN crm_sequences s ON s.id=t.sequence LEFT JOIN crm_campaigns c ON c.id=s.campaign_id AND c.deleted IS NULL \
         WHERE t.deleted IS NULL AND t.status='drafted' \
         AND (s.id IS NULL OR s.deleted IS NOT NULL OR t.seq_hold=1) ORDER BY t.id")?;
    type Row = (String, String, String, String, String, String, String, String);
    let rows: Vec<Row> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?
        .filter_map(Result::ok)
        .collect();
    let mut out: Vec<Batch> = Vec::new();
    for (id, assignee, seq, campaign, seq_name, camp_name, channel, action) in rows {
        if !super::crm_outbound::outward(&action) {
            continue;
        }
        let assignee = if assignee.trim().is_empty() { "unassigned".to_string() } else { assignee };
        let (group, label) = if !campaign.is_empty() {
            (campaign.clone(), if camp_name.is_empty() { campaign.clone() } else { format!("campaign {camp_name}") })
        } else if !seq.is_empty() {
            (seq.clone(), if seq_name.is_empty() { seq.clone() } else { format!("sequence {seq_name}") })
        } else {
            ("single".to_string(), "single touches".to_string())
        };
        let key = format!("{assignee}|{group}");
        let i = match out.iter().position(|b| b.key == key) {
            Some(i) => i,
            None => {
                out.push(Batch { key, assignee, group, label, touches: vec![], people: 0, channels: vec![] });
                out.len() - 1
            }
        };
        let b = &mut out[i];
        b.touches.push(id);
        if !b.channels.contains(&channel) {
            b.channels.push(channel);
        }
    }
    for b in &mut out {
        let mut people: Vec<String> = conn
            .prepare(&format!("SELECT DISTINCT contact_id FROM crm_touches WHERE id IN ({})", placeholders(b.touches.len())))?
            .query_map(rusqlite::params_from_iter(b.touches.iter()), |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        people.retain(|p: &String| !p.is_empty());
        b.people = people.len();
    }
    out.sort_by(|a, b| b.touches.len().cmp(&a.touches.len()).then(a.key.cmp(&b.key)));
    Ok(out)
}

fn placeholders(n: usize) -> String {
    (1..=n.max(1)).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",")
}

fn title(b: &Batch) -> String {
    format!("Approve {} outreach draft{} from {} ({}, {} {})", b.touches.len(), if b.touches.len() == 1 { "" } else { "s" },
        b.assignee, b.label, b.people, if b.people == 1 { "person" } else { "people" })
}

fn ask(b: &Batch) -> Ask {
    Ask {
        kind: KIND,
        item_id: b.key.clone(),
        requester: b.assignee.clone(),
        title: title(b),
        question: format!("Send these {} drafted {} touches from {} for {}?", b.touches.len(), b.channels.join(" and "), b.assignee, b.label),
        unblocks: "Approve sends every draft in the batch through the CRM (each still checked for opt-outs, caps and a paused campaign); Reject declines them with your note, which the worker reads.".into(),
        desc: format!("Read each draft with its brief in the CRM tab, Outbound: /#view=crm&crm=outbound\n\nTouches: {}", b.touches.join(", ")),
        ask_type: "decision",
        expires_at: None,
        meta: json!({ "assignee": b.assignee, "group": b.group, "touches": b.touches }),
    }
}

/// Bring the cards in line with the drafts: file a card for a batch without
/// an open one, retitle one whose drafts changed, close one with none left.
/// Returns the board events to publish.
/// A sequence waiting for its one approval, as a card.
fn seq_ask(conn: &rusqlite::Connection, w: &super::crm_seq_approval::Waiting) -> Ask {
    let sum = super::crm_seq_approval::summary(conn, &w.seq).unwrap_or(Value::Null);
    let people = sum["audience"]["active"].as_i64().unwrap_or(0);
    let by_ch = sum["by_channel"].as_object().map(|o| o.iter().map(|(k, v)| format!("{} {k}", v.as_i64().unwrap_or(0))).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    let why = match w.state {
        "changed_since_approval" => " (changed since you approved it)".to_string(),
        "new_enrollees_pending" => format!(" ({} new people)", sum["audience"]["pending"].as_i64().unwrap_or(0)),
        _ => String::new(),
    };
    Ask {
        kind: KIND,
        item_id: format!("seq:{}", w.seq),
        requester: if w.assignee.is_empty() { "unassigned".into() } else { w.assignee.clone() },
        title: format!("Approve sequence {}{why}: {people} people, up to {by_ch}", w.name),
        question: format!("Approve sequence {} ({}) so every step goes out on schedule without asking per touch?", w.name, w.seq),
        unblocks: "Approve covers every step for the people enrolled now; the rails (opt-outs, bounces, caps, send window, replies, voice, Subject) still hold any touch that fails one. A later change to the steps, copy, mailboxes or assignee, or a new person, asks again. Reject declines the drafts waiting on it.".into(),
        desc: format!("The summary and Approve sequence are in the Outbound tab and on the sequence: /#view=crm&crm=sequences\n\nVersion {}; waiting drafts: {}", w.version, w.touches.join(", ")),
        ask_type: "decision",
        expires_at: None,
        meta: json!({ "sequence": w.seq, "version": w.version, "state": w.state, "touches": w.touches, "summary": sum }),
    }
}

pub fn sync_in(conn: &rusqlite::Connection, now: f64) -> rusqlite::Result<Vec<crate::db::PendingEvent>> {
    let mut events = Vec::new();
    let live = batches(conn)?;
    let seqs = super::crm_seq_approval::waiting(conn)?;
    for w in &seqs {
        let a = seq_ask(conn, w);
        match approval_cards::get_in(conn, KIND, &a.item_id)? {
            Some(l) if l.decided_at.is_none() => {
                if l.meta["version"] != a.meta["version"] || l.meta["touches"] != a.meta["touches"] || l.meta["state"] != a.meta["state"] {
                    conn.execute("UPDATE _amux_approval_cards SET meta=?2 WHERE approval_ref=?1",
                        rusqlite::params![approval_cards::approval_ref(KIND, &a.item_id), a.meta.to_string()])?;
                    if let Some(card) = &l.card_id {
                        conn.execute("UPDATE issues SET title=?2, ask_question=?3, updated=?4, rev=rev+1 WHERE id=?1",
                            rusqlite::params![card, a.title.chars().take(180).collect::<String>(), a.question.chars().take(300).collect::<String>(), now as i64])?;
                        events.push(task_event(card, amux_core::revision::MutationKind::Updated));
                    }
                    tracing::info!(target: "amux::crm", batch = %a.item_id, drafts = w.touches.len(), measured = true, n_considered = 1,
                        verdict = "crm_approval_card_updated", "a sequence waiting for approval changed; its card says so");
                }
            }
            _ => {
                if let Some(card) = approval_cards::file_in(conn, &a, now)? {
                    events.push(task_event(&card, amux_core::revision::MutationKind::Created));
                    tracing::info!(target: "amux::crm", batch = %a.item_id, card = %card, drafts = w.touches.len(), measured = true, n_considered = 1,
                        verdict = "crm_approval_card_filed", "a sequence waits on the owner as one Needs-you card");
                }
            }
        }
    }
    for b in &live {
        let link = approval_cards::get_in(conn, KIND, &b.key)?;
        match link {
            Some(l) if l.decided_at.is_none() => {
                let had: Vec<String> = l.meta["touches"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                if had != b.touches {
                    let a = ask(b);
                    conn.execute("UPDATE _amux_approval_cards SET meta=?2 WHERE approval_ref=?1",
                        rusqlite::params![approval_cards::approval_ref(KIND, &b.key), a.meta.to_string()])?;
                    if let Some(card) = &l.card_id {
                        conn.execute("UPDATE issues SET title=?2, ask_question=?3, updated=?4, rev=rev+1 WHERE id=?1",
                            rusqlite::params![card, a.title.chars().take(180).collect::<String>(), a.question.chars().take(300).collect::<String>(), now as i64])?;
                        events.push(task_event(card, amux_core::revision::MutationKind::Updated));
                    }
                    tracing::info!(target: "amux::crm", batch = %b.key, drafts = b.touches.len(), measured = true, n_considered = 1,
                        verdict = "crm_approval_card_updated", "a batch of drafts changed; its approval card says so");
                }
            }
            _ => {
                if let Some(card) = approval_cards::file_in(conn, &ask(b), now)? {
                    events.push(task_event(&card, amux_core::revision::MutationKind::Created));
                    tracing::info!(target: "amux::crm", batch = %b.key, card = %card, drafts = b.touches.len(), measured = true, n_considered = 1,
                        verdict = "crm_approval_card_filed", "drafted outreach waits on the owner as one Needs-you card");
                }
            }
        }
    }
    // Open cards whose batch has no drafts left were decided in the CRM tab.
    let open: Vec<(String, Value)> = conn
        .prepare("SELECT item_id, meta FROM _amux_approval_cards WHERE kind=?1 AND decided_at IS NULL")?
        .query_map([KIND], |r| Ok((r.get::<_, String>(0)?, serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or(Value::Null))))?
        .filter_map(Result::ok)
        .collect();
    for (key, meta) in open {
        if live.iter().any(|b| b.key == key) || seqs.iter().any(|w| format!("seq:{}", w.seq) == key) {
            continue;
        }
        let ids: Vec<String> = meta["touches"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
        // A sequence card closes as approved when its sequence now covers it.
        if let Some(seq) = key.strip_prefix("seq:") {
            let approved = super::crm_seq_approval::state_of(conn, seq).is_some_and(|s| s.0 == "approved");
            let decision = if approved { "approved" } else { "rejected" };
            let why = if approved { "the sequence was approved" } else { "no draft waits on this sequence any more" };
            if let Some(card) = approval_cards::resolve_in(conn, KIND, &key, decision, "the CRM", Some(why), None, None, now)? {
                events.push(task_event(&card, amux_core::revision::MutationKind::Updated));
                tracing::info!(target: "amux::crm", batch = %key, card = %card, decision, measured = true, n_considered = 1,
                    verdict = "crm_approval_card_closed", "a sequence's card closed: {why}");
            }
            continue;
        }
        // A per-batch card filed before sequences were approved as one: its
        // drafts now wait on their sequence's own card.
        let still: i64 = if ids.is_empty() { 0 } else {
            conn.query_row(&format!("SELECT COUNT(*) FROM crm_touches WHERE id IN ({}) AND status='drafted'", placeholders(ids.len())),
                rusqlite::params_from_iter(ids.iter()), |r| r.get(0))?
        };
        if still > 0 {
            if let Some(card) = approval_cards::resolve_in(conn, KIND, &key, "superseded", "the CRM", Some("its drafts are now approved as one sequence; see the sequence's own card"), None, None, now)? {
                events.push(task_event(&card, amux_core::revision::MutationKind::Updated));
                tracing::info!(target: "amux::crm", batch = %key, card = %card, measured = true, n_considered = 1,
                    verdict = "crm_approval_card_superseded", "a per-batch card gave way to its sequence's one approval");
            }
            continue;
        }
        let approved: i64 = if ids.is_empty() { 0 } else {
            conn.query_row(&format!("SELECT COUNT(*) FROM crm_touches WHERE id IN ({}) AND status IN ('approved','done')", placeholders(ids.len())),
                rusqlite::params_from_iter(ids.iter()), |r| r.get(0))?
        };
        let decision = if approved > 0 { "approved" } else { "rejected" };
        if let Some(card) = approval_cards::resolve_in(conn, KIND, &key, decision, "the CRM tab", Some("every draft in the batch was decided in the CRM"), None, None, now)? {
            events.push(task_event(&card, amux_core::revision::MutationKind::Updated));
            tracing::info!(target: "amux::crm", batch = %key, card = %card, decision, measured = true, n_considered = 1,
                verdict = "crm_approval_card_closed", "a batch's drafts were all decided; its card closed");
        }
    }
    Ok(events)
}

fn task_event(card: &str, m: amux_core::revision::MutationKind) -> crate::db::PendingEvent {
    crate::db::PendingEvent {
        entity_type: amux_core::revision::EntityType::Task,
        entity_id: card.to_string(),
        mutation: m,
        payload: Some(json!({ "id": card, "source": "approval:crm" })),
    }
}

/// [`sync_in`] in its own write. Never fails its caller; a failure is logged.
pub async fn sync(state: &AppState) {
    if !approval_cards::enabled() {
        return;
    }
    let res = state
        .store
        .write_async(|conn| {
            let events = sync_in(conn, crate::config::now_f64())?;
            Ok(crate::db::WriteOutcome { applied: !events.is_empty(), events })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(target: "amux::crm", error = %e, measured = false, n_considered = 0, verdict = "crm_approval_sync_failed",
            "the CRM's approval cards could not be brought in line with its drafts");
    }
}

/// Approve or Reject on a `crm` card: every draft still in the batch, through
/// the CRM's own routes.
pub async fn decide(state: &AppState, headers: &HeaderMap, key: &str, approve: bool, reason: Option<String>) -> Response {
    if let Some(seq) = key.strip_prefix("seq:") {
        return decide_sequence(state, headers, key, seq, approve, reason).await;
    }
    let touches: Vec<String> = {
        let conn = match state.store.read() {
            Ok(c) => c,
            Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": e.to_string() }))).into_response(),
        };
        batches(&conn).unwrap_or_default().into_iter().find(|b| b.key == key).map(|b| b.touches).unwrap_or_default()
    };
    let mut done = Vec::new();
    let mut refused = Vec::new();
    for id in &touches {
        let r = if approve {
            super::crm_agent::approve_one(state, headers, id).await
        } else {
            let note = reason.clone().filter(|r| !r.trim().is_empty()).unwrap_or_else(|| "declined from the approval card".into());
            super::crm_agent::decline_one(state, headers, id, &note).await
        };
        match r {
            Ok(()) => done.push(id.clone()),
            Err(why) => refused.push(json!({ "touch": id, "why": why })),
        }
    }
    let by = super::human_proof::proven(headers).map(|p| p.actor()).unwrap_or_else(|| "owner".into());
    let decision: &'static str = if approve { "approved" } else { "rejected" };
    // The card closes on the decision; drafts that were refused (a cap, an
    // opt-out) or that arrive later get a new card on the next sync.
    let (k, b, r) = (key.to_string(), by.clone(), reason.clone());
    let closed = state
        .store
        .write_async(move |conn| {
            let card = approval_cards::resolve_in(conn, KIND, &k, decision, &b, r.as_deref(), None, None, crate::config::now_f64())?;
            let events = card.iter().map(|c| task_event(c, amux_core::revision::MutationKind::Updated)).collect::<Vec<_>>();
            Ok(crate::db::WriteOutcome { applied: !events.is_empty(), events })
        })
        .await;
    if let Err(e) = closed {
        tracing::warn!(target: "amux::crm", batch = %key, error = %e, measured = false, n_considered = 1, verdict = "crm_approval_card_unresolved",
            "a batch was decided but its card could not be closed");
    }
    sync(state).await;
    tracing::info!(target: "amux::crm", batch = %key, decision, done = done.len(), refused = refused.len(), measured = true,
        n_considered = touches.len(), verdict = "crm_approval_batch_decided", "the owner decided a batch of drafts from its card");
    Json(json!({ "ok": true, "decision": decision, "batch": key, "done": done, "refused": refused })).into_response()
}

/// Approve on a sequence's card approves the sequence at the version the card
/// shows (a change since asks again: 409 with the new summary); Reject
/// declines the drafts waiting on it with the owner's note.
async fn decide_sequence(state: &AppState, headers: &HeaderMap, key: &str, seq: &str, approve: bool, reason: Option<String>) -> Response {
    let (seen, touches) = {
        let conn = match state.store.read() {
            Ok(c) => c,
            Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": e.to_string() }))).into_response(),
        };
        let seen = approval_cards::get_in(&conn, KIND, key).ok().flatten().and_then(|l| l.meta["version"].as_str().map(String::from)).unwrap_or_default();
        (seen, super::crm_seq_approval::waiting_for(&conn, seq))
    };
    if approve {
        let uri: axum::http::Uri = format!("/api/crm/sequences/{seq}/approve").parse().unwrap_or_default();
        let r = super::crm_seq_approval::approve(state, headers, &uri, seq, &seen, None).await;
        tracing::info!(target: "amux::crm", batch = %key, ok = r.status().is_success(), measured = true, n_considered = 1,
            verdict = "crm_approval_batch_decided", "the owner decided a sequence from its card");
        return r;
    }
    let mut done = Vec::new();
    let mut refused = Vec::new();
    let note = reason.clone().filter(|r| !r.trim().is_empty()).unwrap_or_else(|| "declined from the sequence's approval card".into());
    for id in &touches {
        match super::crm_agent::decline_one(state, headers, id, &note).await {
            Ok(()) => done.push(id.clone()),
            Err(why) => refused.push(json!({ "touch": id, "why": why })),
        }
    }
    let by = super::human_proof::proven(headers).map(|p| p.actor()).unwrap_or_else(|| "owner".into());
    let (k, r) = (key.to_string(), reason.clone());
    let closed = state
        .store
        .write_async(move |conn| {
            let card = approval_cards::resolve_in(conn, KIND, &k, "rejected", &by, r.as_deref(), None, None, crate::config::now_f64())?;
            let events = card.iter().map(|c| task_event(c, amux_core::revision::MutationKind::Updated)).collect::<Vec<_>>();
            Ok(crate::db::WriteOutcome { applied: !events.is_empty(), events })
        })
        .await;
    if let Err(e) = closed {
        tracing::warn!(target: "amux::crm", batch = %key, error = %e, measured = false, n_considered = 1, verdict = "crm_approval_card_unresolved",
            "a sequence's drafts were declined but its card could not be closed");
    }
    sync(state).await;
    tracing::info!(target: "amux::crm", batch = %key, decision = "rejected", done = done.len(), refused = refused.len(), measured = true,
        n_considered = touches.len(), verdict = "crm_approval_batch_decided", "the owner declined a sequence's waiting drafts from its card");
    Json(json!({ "ok": true, "decision": "rejected", "batch": key, "done": done, "refused": refused })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::standing_approvals::tests::{call, test_state};
    use axum::Router;

    async fn setup() -> (Router, AppState, String) {
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(crate::api::crm_agent::routes())
            .merge(crate::api::crm_outbound::routes()).with_state(state.clone());
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "gtm")];
        let (_, sq) = call(&app, "POST", "/sequences", &w, Some(json!({"name": "rb2b", "steps": [{"day": 0, "channel": "linkedin", "action": "connect"}]}))).await;
        let seq = sq["id"].as_str().unwrap().to_string();
        let mut ids = vec![];
        for (n, l) in [("Ada One", "linkedin.com/in/ada-one"), ("Bo Two", "linkedin.com/in/bo-two"), ("Cy Three", "linkedin.com/in/cy-three")] {
            let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": n, "linkedin": l}))).await;
            ids.push(p["id"].as_str().unwrap().to_string());
        }
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": ids, "assignee": "gtm"}))).await;
        for t in e["enrolled"].as_array().unwrap() {
            let id = t["touch_id"].as_str().unwrap();
            let (st, r) = call(&app, "PATCH", &format!("/touches/{id}"), &w, Some(json!({"body": "Hi, thanks for stopping by our site."}))).await;
            assert_eq!(st, StatusCode::OK, "draft {id}: {r}");
        }
        (app, state, seq)
    }

    fn open_cards(state: &AppState) -> Vec<(String, Option<String>, Value)> {
        let conn = state.store.read().unwrap();
        let mut st = conn.prepare("SELECT item_id, card_id, meta FROM _amux_approval_cards WHERE kind='crm' AND decided_at IS NULL").unwrap();
        let out = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or(Value::Null))))
            .unwrap().filter_map(Result::ok).collect();
        out
    }

    fn statuses(state: &AppState, seq: &str) -> Vec<String> {
        let conn = state.store.read().unwrap();
        let mut st = conn.prepare("SELECT status FROM crm_touches WHERE sequence=?1 ORDER BY id").unwrap();
        let out = st.query_map([seq], |r| r.get(0)).unwrap().filter_map(Result::ok).collect();
        out
    }

    // Owner (via mixpeek-ops-server), 2026-11-30: drafted CRM touches reach the
    // Needs-you approvals screen as ONE card per batch; Approve approves every
    // draft in it.
    #[tokio::test]
    async fn drafts_file_one_card_per_batch_and_its_approve_approves_them_all() {
        let (_app, state, seq) = setup().await;
        let cards = open_cards(&state);
        assert_eq!(cards.len(), 1, "three drafts, one sequence, one card: {cards:?}");
        let (key, card, meta) = cards[0].clone();
        // Owner, 2026-12-09: the card asks about the sequence, not its touches.
        assert_eq!(key, format!("seq:{seq}"));
        assert_eq!(meta["touches"].as_array().unwrap().len(), 3, "{meta}");
        assert!(meta["version"].as_str().is_some_and(|v| !v.is_empty()), "{meta}");
        assert!(card.is_some(), "a Needs-you card");
        let card = card.unwrap_or_default();
        let (status, title): (String, String) = state.store.read().unwrap()
            .query_row("SELECT status, title FROM issues WHERE id=?1", [&card], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(status, "needsyou");
        assert!(title.starts_with("Approve sequence rb2b: 3 people, up to 3 linkedin"), "{title}");

        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer owner-secret".parse().unwrap());
        let r = decide(&state, &h, &key, true, None).await;
        assert!(r.status().is_success());
        assert_eq!(statuses(&state, &seq), vec!["approved"; 3]);
        let by: String = state.store.read().unwrap().query_row("SELECT approved_by FROM crm_touches WHERE sequence=?1 LIMIT 1", [&seq], |r| r.get(0)).unwrap();
        assert!(by.starts_with(&format!("sequence:{seq}@")), "approved as the sequence: {by}");
        assert!(open_cards(&state).is_empty(), "the card closed on the decision");
        let status: String = state.store.read().unwrap().query_row("SELECT status FROM issues WHERE id=?1", [&card], |r| r.get(0)).unwrap();
        assert_eq!(status, "done");
    }

    // A batch decided in the CRM tab, one touch at a time, closes its card; a
    // Reject from the card declines every draft with the owner's note.
    #[tokio::test]
    async fn the_crm_tab_closes_the_card_and_reject_declines_with_the_note() {
        let (app, state, seq) = setup().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let ids: Vec<String> = open_cards(&state)[0].2["touches"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        call(&app, "POST", &format!("/touches/{}/approve", ids[0]), &owner, None).await;
        let left = open_cards(&state);
        assert_eq!(left[0].2["touches"].as_array().unwrap().len(), 2, "the card follows the drafts: {left:?}");
        assert!(left[0].1.is_some(), "a Needs-you card");

        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer owner-secret".parse().unwrap());
        let r = decide(&state, &h, &left[0].0, false, Some("too salesy".into())).await;
        assert!(r.status().is_success());
        // The card closes as the owner's decision with their note, not as the
        // CRM tab's by the last draft's own sync (land review F1).
        let (decision, reason): (String, Option<String>) = state.store.read().unwrap().query_row(
            "SELECT decision, reason FROM _amux_approval_cards WHERE approval_ref=?1", [format!("crm:{}", left[0].0)],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((decision.as_str(), reason.as_deref()), ("rejected", Some("too salesy")));
        assert_eq!(statuses(&state, &seq), vec!["approved", "skipped", "skipped"]);
        let note: String = state.store.read().unwrap().query_row("SELECT result FROM crm_touches WHERE id=?1", [&ids[1]], |r| r.get(0)).unwrap();
        assert_eq!(note, "too salesy");
        assert!(open_cards(&state).is_empty());

        // A new draft after the decision files a new card.
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Di Four", "linkedin": "linkedin.com/in/di-four"}))).await;
        let w = [("x-amux-session", "gtm")];
        let (_, e) = call(&app, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [p["id"]], "assignee": "gtm"}))).await;
        let t = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        call(&app, "PATCH", &format!("/touches/{t}"), &w, Some(json!({"body": "Hi Di, thanks for stopping by our site."}))).await;
        let cards = open_cards(&state);
        assert_eq!((cards.len(), cards[0].2["touches"].as_array().unwrap().len()), (1, 1), "{cards:?}");
    }

    // A touch with no sequence is still asked per item, in its worker's batch.
    #[tokio::test]
    async fn an_ad_hoc_touch_is_still_batched_per_item() {
        let (app, state, _seq) = setup().await;
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "gtm")];
        let (_, p) = call(&app, "POST", "/contacts", &owner, Some(json!({"name": "Di Four", "linkedin": "linkedin.com/in/di-four"}))).await;
        let (st, t) = call(&app, "POST", "/touches", &w, Some(json!({"contact_id": p["id"], "channel": "linkedin", "action": "dm", "body": "Hi Di"}))).await;
        assert!(st.is_success(), "{t}");
        sync(&state).await;
        let keys: Vec<String> = open_cards(&state).into_iter().map(|c| c.0).collect();
        assert!(keys.contains(&"gtm|single".to_string()), "{keys:?}");
        assert_eq!(keys.len(), 2, "the sequence's card and the ad-hoc batch: {keys:?}");
    }
}
