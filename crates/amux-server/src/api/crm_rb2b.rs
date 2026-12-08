//! RB2B intake (owner, 11-30, via mixpeek-ops-server, MSG-121582): website
//! visitors RB2B identifies become CRM people and enter the RB2B sequence,
//! replacing Instantly.
//!
//! `POST /api/crm/intake/rb2b {sequence_id, rows: [...], assignee?}`. A row is
//! the ops ledger's shape: `email`, `full_name`, `domain`, `linkedin`, `icp`,
//! `outcome`, `sender` (the Instantly mailbox that already wrote to them),
//! `first_seen_at`, and the drafts `subject`, `body`, `linkedin_note`,
//! `linkedin_dm`. For each row, ICP rows first:
//! - one person per email or LinkedIn URL: an existing person is matched, not
//!   duplicated;
//! - tagged `rb2b` (and `icp` when the row says so), source `rb2b`;
//! - the drafts are carried on the person (`external.drafts`) and used once by
//!   the step they fit (first email, connect note, DM; crm_outbound::plan_step);
//! - `sender` is kept as the person's mailbox (`external.mailbox`), so they
//!   keep hearing from the inbox that already wrote to them (crm_mailboxes::pick);
//! - a person already emailed (outcome sent or emailed, or `emailed: true`)
//!   enters at the first step that is not email;
//! - enrollment refuses a person who finished a sequence, replied, bounced or
//!   unsubscribed, a later RB2B visit included (crm_outbound::enroll_people).
//!
//! Log verdict: crm_rb2b_intake (created, matched, enrolled, skipped).

use super::crm_accounts::{ev, now_secs};
use super::AppState;
use crate::db::board_store::next_issue_id;
use crate::db::WriteOutcome;
use amux_core::revision::MutationKind;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new().route("/intake/rb2b", axum::routing::post(intake))
}

/// A LinkedIn profile URL in one comparable form: no scheme, no www, no
/// trailing slash or query, lower case.
pub fn linkedin_key(url: &str) -> String {
    let u = url.trim().to_lowercase();
    let u = u.split(['?', '#']).next().unwrap_or("");
    let u = u.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.");
    u.trim_end_matches('/').to_string()
}

fn s(row: &Value, k: &str) -> String {
    row.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1" | "icp" | "a" | "b"),
        Value::Number(n) => n.as_f64().unwrap_or(0.0) > 0.0,
        _ => false,
    }
}

/// The person this row is, by email or LinkedIn URL.
pub(crate) fn find(conn: &rusqlite::Connection, email: &str, li: &str) -> Option<String> {
    if !email.is_empty() {
        if let Ok(id) = conn.query_row("SELECT id FROM crm_contacts WHERE lower(email)=lower(?1) AND deleted IS NULL", [email], |r| r.get::<_, String>(0)) {
            return Some(id);
        }
    }
    if li.is_empty() {
        return None;
    }
    let mut st = conn.prepare("SELECT id, linkedin FROM crm_contacts WHERE linkedin<>'' AND deleted IS NULL").ok()?;
    let found = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .ok()?
        .flatten()
        .find(|(_, l)| linkedin_key(l) == li)
        .map(|(id, _)| id);
    found
}

/// Ingest rows into the sequence. Pure over a connection so the test drives it.
pub fn ingest(conn: &rusqlite::Connection, seq: &str, rows: &[Value], by: &str) -> rusqlite::Result<Value> {
    let mut rows: Vec<&Value> = rows.iter().collect();
    rows.sort_by_key(|r| !truthy(r.get("icp").unwrap_or(&Value::Null)));
    let (mut created, mut matched, mut enrolled, mut skipped) = (0usize, 0usize, Vec::new(), Vec::new());
    for row in rows {
        let email = s(row, "email").to_lowercase();
        let li_raw = s(row, "linkedin");
        let li = linkedin_key(&li_raw);
        if email.is_empty() && li.is_empty() {
            skipped.push(json!({ "row": s(row, "full_name"), "verdict": "no_address" }));
            continue;
        }
        let now = now_secs();
        let id = match find(conn, &email, &li) {
            Some(id) => {
                matched += 1;
                if !li_raw.is_empty() {
                    conn.execute("UPDATE crm_contacts SET linkedin=?2, updated=?3 WHERE id=?1 AND linkedin=''", rusqlite::params![&id, &li_raw, now])?;
                }
                if !email.is_empty() {
                    conn.execute("UPDATE crm_contacts SET email=?2, updated=?3 WHERE id=?1 AND email=''", rusqlite::params![&id, &email, now])?;
                }
                id
            }
            None => {
                let id = next_issue_id(conn, "PPL")?;
                let name = Some(s(row, "full_name")).filter(|n| !n.is_empty()).unwrap_or_else(|| email.clone());
                conn.execute(
                    "INSERT INTO crm_contacts (id,name,company,email,linkedin,created,updated,source,external) VALUES (?1,?2,?3,?4,?5,?6,?6,'rb2b','{}')",
                    rusqlite::params![&id, &name, &s(row, "domain"), &email, &li_raw, now],
                )?;
                created += 1;
                id
            }
        };
        conn.execute("UPDATE crm_contacts SET source='rb2b' WHERE id=?1 AND source=''", [&id])?;
        for t in ["rb2b"].into_iter().chain(truthy(row.get("icp").unwrap_or(&Value::Null)).then_some("icp")) {
            conn.execute("INSERT OR IGNORE INTO crm_tags (contact_id, tag) VALUES (?1, ?2)", [&id, t])?;
        }
        // Drafts and the mailbox ride on the person; a later visit refreshes
        // only what it carries.
        let cur: String = conn.query_row("SELECT external FROM crm_contacts WHERE id=?1", [&id], |r| r.get(0)).unwrap_or_else(|_| "{}".into());
        let mut ext: Map<String, Value> = serde_json::from_str(&cur).ok().and_then(|v: Value| v.as_object().cloned()).unwrap_or_default();
        let mut drafts = ext.get("drafts").and_then(Value::as_object).cloned().unwrap_or_default();
        let (subject, body) = (s(row, "subject"), s(row, "body"));
        if !body.is_empty() {
            drafts.insert("email".into(), json!(if subject.is_empty() { body.clone() } else { format!("Subject: {subject}\n\n{body}") }));
        }
        for (k, f) in [("connect", "linkedin_note"), ("dm", "linkedin_dm")] {
            let v = s(row, f);
            if !v.is_empty() {
                drafts.insert(k.into(), json!(v));
            }
        }
        ext.insert("drafts".into(), Value::Object(drafts));
        let sender = s(row, "sender").to_lowercase();
        if !sender.is_empty() && !ext.contains_key("mailbox") {
            ext.insert("mailbox".into(), json!(sender));
        }
        ext.insert("rb2b".into(), json!({ "first_seen_at": s(row, "first_seen_at"), "domain": s(row, "domain"), "outcome": s(row, "outcome") }));
        conn.execute("UPDATE crm_contacts SET external=?2, updated=?3 WHERE id=?1", rusqlite::params![&id, Value::Object(ext).to_string(), now])?;

        let outcome = s(row, "outcome").to_lowercase();
        // Whole words only: "presented" or "consented" is not "sent" (land review F1).
        let emailed = row.get("emailed").map(truthy).unwrap_or(false)
            || outcome.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| matches!(w, "sent" | "emailed" | "delivered"));
        let skip: Vec<String> = if emailed { vec!["email".into()] } else { vec![] };
        let out = super::crm_outbound::enroll_people_skipping(conn, seq, std::slice::from_ref(&id), by, "rb2b", "rb2b", &skip)?;
        let Some(out) = out else {
            return Ok(json!({ "error": "no such sequence", "code": "no_sequence" }));
        };
        for e in out["enrolled"].as_array().cloned().unwrap_or_default() {
            enrolled.push(e);
        }
        for k in out["skipped"].as_array().cloned().unwrap_or_default() {
            skipped.push(k);
        }
    }
    tracing::info!(target: "amux::crm", sequence = %seq, created, matched, enrolled = enrolled.len(), skipped = skipped.len(),
        measured = true, n_considered = created + matched, verdict = "crm_rb2b_intake", "RB2B visitors taken into the CRM");
    Ok(json!({ "ok": true, "created": created, "matched": matched, "enrolled": enrolled, "skipped": skipped }))
}

async fn intake(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let seq = body.get("sequence_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let rows = body.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
    if seq.is_empty() || rows.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "send sequence_id and rows" }))).into_response();
    }
    let by = format!("worker:{}", super::crm_accounts::source_of(&json!({}), &headers));
    let out: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let v = ingest(conn, &seq, &rows, &by)?;
            *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(v);
            Ok(WriteOutcome { applied: true, events: vec![ev("crm_contact", "rb2b", MutationKind::Updated)] })
        })
        .await;
    if let Err(e) = res {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response();
    }
    let v = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take().unwrap_or(Value::Null);
    if v.get("code").and_then(Value::as_str) == Some("no_sequence") {
        return (StatusCode::NOT_FOUND, Json(v)).into_response();
    }
    super::crm_approvals::sync(&state).await;
    Json(v).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::standing_approvals::tests::{call, test_state};
    use axum::Router;

    fn w<T>(state: &AppState, f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static) -> T
    where
        T: Send + 'static,
    {
        let out = Arc::new(Mutex::new(None));
        let o = out.clone();
        let rt = tokio::runtime::Handle::current();
        let store = state.store.clone();
        tokio::task::block_in_place(|| {
            rt.block_on(store.write_async(move |c| {
                *o.lock().unwrap() = Some(f(c)?);
                Ok(WriteOutcome { applied: true, events: vec![] })
            }))
        })
        .unwrap();
        let v = out.lock().unwrap().take().unwrap();
        v
    }

    fn touches(state: &AppState, contact: &str) -> Vec<(i64, String, String, String, String)> {
        let conn = state.store.read().unwrap();
        let mut st = conn.prepare("SELECT step, channel, action, status, body FROM crm_touches WHERE contact_id=?1 ORDER BY step, id").unwrap();
        let out = st.query_map([contact], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().flatten().collect();
        out
    }

    // Owner, 11-30 (via mixpeek-ops-server, MSG-121582): RB2B -> email rotation
    // -> LinkedIn connect -> DM after accept, one sequence across channels, any
    // reply stops every channel, and exhausted, replied, bounced or
    // unsubscribed people never come back, a later visit included. Mailboxes
    // stubbed: the pool is two addresses made ready by hand, nothing sends.
    #[tokio::test(flavor = "multi_thread")]
    async fn rb2b_visitors_enter_the_sequence_and_a_reply_or_exhaustion_keeps_them_out() {
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app: Router = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(crate::api::crm_agent::routes())
            .merge(crate::api::crm_outbound::routes()).merge(routes()).with_state(state.clone());
        let ops = [("x-amux-session", "ops")];
        let (st, sq) = call(&app, "POST", "/sequences", &ops, Some(json!({"name": "rb2b", "assignee": "gtm-engine",
            "mailboxes": ["ethan@usemixpeek.com", "ethan@runmixpeek.com"], "steps": [
                {"day": 0, "channel": "email", "action": "email"},
                {"day": 0, "channel": "linkedin", "action": "connect"},
                {"day": 1, "channel": "linkedin", "action": "dm", "after": "accepted"}]}))).await;
        assert_eq!(st, StatusCode::CREATED, "{sq}");
        let seq = sq["id"].as_str().unwrap().to_string();
        // Already warmed in Instantly: ready now.
        w(&state, |c| c.execute("UPDATE crm_mailboxes SET status='active', daily_cap=20, warmup_started='2026-10-12'", []));

        let rows = json!([
            {"email": "cy@gamma.io", "full_name": "Cy Three", "icp": false, "outcome": "held", "subject": "Hi", "body": "Saw your visit."},
            {"email": "ada@acme.io", "full_name": "Ada One", "linkedin": "https://www.linkedin.com/in/ada-one/", "icp": true, "outcome": "held",
             "sender": "ethan@runmixpeek.com", "subject": "Your visit", "body": "Thanks for looking at video search.",
             "linkedin_note": "Hi Ada, thanks for the visit.", "linkedin_dm": "Thanks for connecting, Ada."},
            {"email": "bo@beta.io", "full_name": "Bo Two", "linkedin": "linkedin.com/in/bo-two", "icp": true, "outcome": "emailed",
             "sender": "ethan@usemixpeek.com", "linkedin_note": "Hi Bo, following my email.", "linkedin_dm": "Thanks Bo."},
            {"full_name": "Ada again", "linkedin": "http://linkedin.com/in/ADA-ONE", "icp": true},
            {"email": "di@delta.io", "full_name": "Di Four", "linkedin": "linkedin.com/in/di-four", "outcome": "presented", "body": "Hello Di."}
        ]);
        let (st, r) = call(&app, "POST", "/intake/rb2b", &ops, Some(json!({"sequence_id": seq, "rows": rows}))).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert_eq!((r["created"].as_u64(), r["matched"].as_u64()), (Some(4), Some(1)), "Ada's second row is matched by LinkedIn: {r}");
        let id_of = |email: &str| -> String {
            state.store.read().unwrap().query_row("SELECT id FROM crm_contacts WHERE email=?1", [email], |r| r.get(0)).unwrap()
        };
        let (ada, bo, cy) = (id_of("ada@acme.io"), id_of("bo@beta.io"), id_of("cy@gamma.io"));
        assert_eq!(r["enrolled"][0]["contact_id"], ada.as_str(), "ICP rows first: {r}");

        // Ada starts at the email, drafted from her ledger row.
        let t = touches(&state, &ada);
        assert_eq!((t[0].0, t[0].1.as_str(), t[0].3.as_str()), (1, "email", "drafted"), "{t:?}");
        assert_eq!(t[0].4, "Subject: Your visit\n\nThanks for looking at video search.");
        // Bo was already emailed by Instantly: he starts at the connect, with his note.
        let t = touches(&state, &bo);
        assert_eq!((t[0].0, t[0].2.as_str(), t[0].4.as_str()), (2, "connect", "Hi Bo, following my email."), "{t:?}");

        // "presented" is not "sent": Di starts at the email (land review F1).
        let t = touches(&state, &id_of("di@delta.io"));
        assert_eq!((t[0].0, t[0].1.as_str()), (1, "email"), "{t:?}");

        // Ada keeps the mailbox Instantly used for her, though both are ready.
        let tid: String = state.store.read().unwrap().query_row("SELECT id FROM crm_touches WHERE contact_id=?1 AND channel='email'", [&ada], |r| r.get(0)).unwrap();
        let picked = w(&state, move |c| Ok(crate::api::crm_mailboxes::pick(c, &tid)));
        assert_eq!(picked, Ok(Some("ethan@runmixpeek.com".to_string())));

        // Bo: connect sent, accepted, then the DM is planned with his carried DM.
        let owner = [("authorization", "Bearer owner-secret")];
        let connect: String = state.store.read().unwrap().query_row("SELECT id FROM crm_touches WHERE contact_id=?1 AND action='connect'", [&bo], |r| r.get(0)).unwrap();
        call(&app, "POST", &format!("/touches/{connect}/approve"), &owner, None).await;
        call(&app, "POST", &format!("/touches/{connect}/done"), &ops, Some(json!({"result": "sent"}))).await;
        let (st, a) = call(&app, "POST", &format!("/touches/{connect}/accepted"), &ops, None).await;
        assert_eq!(st, StatusCode::OK, "{a}");
        let t = touches(&state, &bo);
        assert!(t.iter().any(|x| x.2 == "dm" && x.4 == "Thanks Bo."), "the DM uses the carried text: {t:?}");

        // Ada replies: every open touch of hers stops, on every channel.
        let a2 = ada.clone();
        w(&state, move |c| crate::api::crm_outbound::on_reply(c, &a2, "thanks, interested"));
        assert!(touches(&state, &ada).iter().all(|x| x.3 == "skipped"), "{:?}", touches(&state, &ada));
        // Cy's sequence ends with no reply: exhausted.
        let (s2, c2) = (seq.clone(), cy.clone());
        w(&state, move |c| c.execute("UPDATE crm_enrollments SET status='finished' WHERE sequence_id=?1 AND contact_id=?2", [&s2, &c2]));

        // A later RB2B visit, into a new sequence: neither comes back.
        let (_, sq2) = call(&app, "POST", "/sequences", &ops, Some(json!({"name": "rb2b again", "steps": [{"day": 0, "channel": "email", "action": "email"}]}))).await;
        let seq2 = sq2["id"].as_str().unwrap().to_string();
        let (_, r) = call(&app, "POST", "/intake/rb2b", &ops, Some(json!({"sequence_id": seq2, "rows": [
            {"email": "ada@acme.io", "full_name": "Ada One", "body": "again"}, {"email": "cy@gamma.io", "full_name": "Cy Three", "body": "again"}]}))).await;
        let verdicts: Vec<&str> = r["skipped"].as_array().unwrap().iter().filter_map(|s| s["verdict"].as_str()).collect();
        assert_eq!(verdicts, vec!["crm_enroll_refused_replied", "crm_enroll_refused_exhausted"], "{r}");
        assert!(r["enrolled"].as_array().unwrap().is_empty(), "{r}");
    }
}
