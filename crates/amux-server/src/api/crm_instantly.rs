//! Moving off Instantly (owner, 2026-12-02: "We need to fully replace
//! instantly, get rid of it entirely"). What Instantly knows about the people
//! it wrote to comes into the CRM once, so amux carries on from it: nobody it
//! bounced, nobody who replied and nobody it finished a sequence with is
//! written to again, and each person stays with the inbox that already wrote
//! to them.
//!
//!   POST /api/crm/import/instantly  {campaigns: [...], leads: [...]}
//!
//! The body is Instantly's own API shapes: `campaigns` from GET /api/v2/campaigns
//! (id, name, status, sequences, campaign_schedule, daily_limit, email_list) and
//! `leads` from POST /api/v2/leads/list (id, email, first_name, last_name,
//! company_name, company_domain, campaign, status, status_summary.lastStep,
//! timestamp_last_contact, email_reply_count, timestamp_last_reply,
//! lt_interest_status). The caller fetches them with its own key; amux keeps
//! no Instantly credential.
//!
//! For each Instantly campaign: one amux campaign (`source` instantly:<id>,
//! status done, its mailboxes, schedule and daily limit) and one sequence with
//! its email steps. For each lead: the person (matched by email, else made;
//! tag `instantly`), and when Instantly wrote to them, a done email touch from
//! the inbox that sent it (`source` instantly:<lead id>), dated when it went,
//! and that inbox kept as theirs. Their enrollment in the campaign's sequence
//! reads `finished` (Instantly completed them), `replied` (with the reply as an
//! inbound email on their timeline), or `stopped` (contacted, not finished).
//! Instantly's bounce and unsubscribe set `bounced_at` and `unsubscribed_at`.
//! crm_outbound::done_with then refuses enrolling any of them again.
//!
//! Running it twice changes nothing the first run made (every row is keyed by
//! its Instantly id). Verdict: crm_instantly_imported, with the counts.

use super::crm_accounts::{ev, now_secs, source_of};
use super::{internal, AppState};
use crate::db::board_store::next_issue_id;
use crate::db::WriteOutcome;
use amux_core::revision::MutationKind;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new().route("/import/instantly", post(import_route))
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// Seconds since the epoch from Instantly's RFC 3339 timestamps.
fn ts(v: &Value, k: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(v.get(k)?.as_str()?).ok().map(|d| d.timestamp())
}

/// Instantly's HTML body as the plain text amux sends.
pub(crate) fn plain(html: &str) -> String {
    let t = html.replace("<br>", "\n").replace("<br/>", "\n").replace("<br />", "\n").replace("</p>", "\n\n").replace("</div>", "\n");
    let mut out = String::new();
    let mut inside = false;
    for ch in t.chars() {
        match ch {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside => out.push(c),
            _ => {}
        }
    }
    let out = super::crm_agent::unescape_html(&out);
    out.lines().map(str::trim_end).collect::<Vec<_>>().join("\n").split("\n\n\n").collect::<Vec<_>>().join("\n\n").trim().to_string()
}

/// `{{firstName}}` and friends as amux template fields.
fn template(t: &str) -> String {
    [("{{firstName}}", "{first_name}"), ("{{first_name}}", "{first_name}"), ("{{companyName}}", "{company}"), ("{{company_name}}", "{company}")]
        .iter()
        .fold(t.to_string(), |acc, (a, b)| acc.replace(a, b))
}

/// An Instantly schedule as an amux one: its first window.
fn schedule(c: &Value) -> String {
    let Some(w) = c.pointer("/campaign_schedule/schedules/0") else { return String::new() };
    let h = |k: &str| w.pointer(&format!("/timing/{k}")).and_then(Value::as_str).and_then(|t| t.split(':').next()).and_then(|x| x.parse::<u32>().ok());
    let (Some(a), Some(b)) = (h("from"), h("to")) else { return String::new() };
    let days: Vec<String> = (0..7).filter(|d| w.pointer(&format!("/days/{d}")).and_then(Value::as_bool).unwrap_or(false)).map(|d| d.to_string()).collect();
    json!({ "hours": format!("{a}-{b}"), "days": days.join(","), "tz": s(w, "timezone") }).to_string()
}

/// The amux campaign and sequence for an Instantly campaign, made once.
fn campaign(conn: &rusqlite::Connection, c: &Value, by: &str, made: &mut usize) -> rusqlite::Result<(String, String)> {
    let iid = s(c, "id");
    let key = format!("instantly:{iid}");
    if let Ok(found) = conn.query_row(
        "SELECT c.id, COALESCE((SELECT s.id FROM crm_sequences s WHERE s.campaign_id=c.id AND s.source=?1 LIMIT 1),'') FROM crm_campaigns c WHERE c.source=?1",
        [&key],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    ) {
        return Ok(found);
    }
    let now = now_secs();
    let name = format!("Instantly: {}", s(c, "name"));
    let mailboxes: Vec<String> = c.get("email_list").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_lowercase).collect()).unwrap_or_default();
    let status_n = c.get("status").and_then(Value::as_i64).unwrap_or(0);
    let notes = format!("Imported from Instantly campaign {iid} (Instantly status {status_n}) by {by}.");
    let id = next_issue_id(conn, "CMP")?;
    conn.execute(
        "INSERT INTO crm_campaigns (id,name,goal,use_case,icp,asset_url,mailboxes,starts,ends,status,owner,notes,source,created,updated,schedule,daily_limit) \
         VALUES (?1,?2,'','','','',?3,'','','done','',?4,?5,?6,?6,?7,?8)",
        rusqlite::params![&id, &name, json!(mailboxes).to_string(), &notes, &key, now, schedule(c), c.get("daily_limit").and_then(Value::as_i64).unwrap_or(0)],
    )?;
    let mut steps = Vec::new();
    for st in c.pointer("/sequences/0/steps").and_then(Value::as_array).cloned().unwrap_or_default() {
        let v = st.pointer("/variants/0").cloned().unwrap_or(json!({}));
        let (subject, body) = (template(&plain(&s(&v, "subject"))), template(&plain(&s(&v, "body"))));
        let text = if subject.is_empty() { body } else { format!("Subject: {subject}\n\n{body}") };
        steps.push(json!({ "day": st.get("delay").and_then(Value::as_i64).unwrap_or(0), "channel": "email", "action": "email", "template": text }));
    }
    let seq = next_issue_id(conn, "SEQ")?;
    conn.execute(
        "INSERT INTO crm_sequences (id,name,goal,steps,stop_on_reply,assignee,source,created,updated,campaign_id) VALUES (?1,?2,'',?3,1,'',?4,?5,?5,?6)",
        rusqlite::params![&seq, &name, Value::Array(steps).to_string(), &key, now, &id],
    )?;
    *made += 1;
    Ok((id, seq))
}

#[derive(Default, Debug)]
pub(crate) struct Counts {
    pub campaigns: usize,
    pub people_made: usize,
    pub people_matched: usize,
    pub contacted: usize,
    pub replied: usize,
    pub finished: usize,
    pub bounced: usize,
    pub unsubscribed: usize,
    pub skipped: usize,
}

/// Import Instantly's campaigns and leads. Pure over a connection.
pub(crate) fn import(conn: &rusqlite::Connection, campaigns: &[Value], leads: &[Value], by: &str) -> rusqlite::Result<Counts> {
    let mut n = Counts::default();
    let mut ids: HashMap<String, (String, String)> = HashMap::new();
    for c in campaigns {
        if !s(c, "id").is_empty() {
            let pair = campaign(conn, c, by, &mut n.campaigns)?;
            ids.insert(s(c, "id"), pair);
        }
    }
    for l in leads {
        let email = s(l, "email").to_lowercase();
        let lid = s(l, "id");
        if email.is_empty() || !email.contains('@') || !super::crm_close::safe_address(&email) || lid.is_empty() {
            n.skipped += 1;
            continue;
        }
        let now = now_secs();
        let contact = match super::crm_rb2b::find(conn, &email, "") {
            Some(id) => {
                n.people_matched += 1;
                id
            }
            None => {
                let id = next_issue_id(conn, "PPL")?;
                let name = format!("{} {}", s(l, "first_name"), s(l, "last_name")).trim().to_string();
                let name = if name.is_empty() { email.clone() } else { name };
                conn.execute(
                    "INSERT INTO crm_contacts (id,name,company,email,created,updated,source,external) VALUES (?1,?2,?3,?4,?5,?5,'instantly','{}')",
                    rusqlite::params![&id, &name, &s(l, "company_name"), &email, now],
                )?;
                n.people_made += 1;
                id
            }
        };
        conn.execute("INSERT OR IGNORE INTO crm_tags (contact_id, tag) VALUES (?1, 'instantly')", [&contact])?;
        let sender = l.pointer("/status_summary/lastStep/from").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
        let cur: String = conn.query_row("SELECT external FROM crm_contacts WHERE id=?1", [&contact], |r| r.get(0)).unwrap_or_else(|_| "{}".into());
        let mut ext: Map<String, Value> = serde_json::from_str(&cur).ok().and_then(|v: Value| v.as_object().cloned()).unwrap_or_default();
        if !sender.is_empty() && !ext.contains_key("mailbox") {
            ext.insert("mailbox".into(), json!(sender));
        }
        ext.insert("instantly".into(), json!({ "lead_id": lid, "campaign": s(l, "campaign"), "status": l.get("status"),
            "interest": l.get("lt_interest_status"), "opens": l.get("email_open_count"), "replies": l.get("email_reply_count") }));
        conn.execute("UPDATE crm_contacts SET external=?2, updated=?3 WHERE id=?1", rusqlite::params![&contact, Value::Object(ext).to_string(), now])?;
        let status = l.get("status").and_then(Value::as_i64).unwrap_or(0);
        match status {
            -1 => {
                n.bounced += conn.execute("UPDATE crm_contacts SET bounced_at=?2 WHERE id=?1 AND bounced_at IS NULL", rusqlite::params![&contact, ts(l, "timestamp_updated").unwrap_or(now)])?;
            }
            -2 => {
                n.unsubscribed += conn.execute("UPDATE crm_contacts SET unsubscribed_at=?2 WHERE id=?1 AND unsubscribed_at IS NULL", rusqlite::params![&contact, ts(l, "timestamp_updated").unwrap_or(now)])?;
            }
            _ => {}
        }
        // What Instantly sent them, as a done touch from that inbox.
        let key = format!("instantly:{lid}");
        let contacted_at = ts(l, "timestamp_last_contact");
        let seq = ids.get(&s(l, "campaign")).map(|p| p.1.clone()).unwrap_or_default();
        if let Some(at) = contacted_at {
            let had: bool = conn.query_row("SELECT 1 FROM crm_touches WHERE source=?1 AND contact_id=?2", [&key, &contact], |_| Ok(true)).unwrap_or(false);
            if !had {
                let tid = next_issue_id(conn, "TCH")?;
                let day = chrono::DateTime::from_timestamp(at, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
                let step = l.pointer("/status_summary/lastStep/stepID").and_then(Value::as_str).and_then(|x| x.split('_').nth(1)).and_then(|x| x.parse::<i64>().ok()).map(|x| x + 1).unwrap_or(1);
                conn.execute(
                    "INSERT INTO crm_touches (id,contact_id,channel,action,body,due_date,assignee,status,sequence,step,source,created,updated,done_at,approved_by,approved_at,mailbox,result) \
                     VALUES (?1,?2,'email','email',?3,?4,'','done',?5,?6,?7,?8,?8,?8,'instantly',?8,?9,?10)",
                    rusqlite::params![&tid, &contact, "(sent by Instantly)", &day, &seq, step, &key, at, &sender, format!("sent by Instantly from {sender}")],
                )?;
                n.contacted += 1;
            }
        }
        // The reply, on their timeline.
        let replied = l.get("email_reply_count").and_then(Value::as_i64).unwrap_or(0) > 0;
        if replied {
            let mid = format!("instantly-reply:{lid}");
            let had: bool = conn.query_row("SELECT 1 FROM crm_interactions WHERE message_id=?1", [&mid], |_| Ok(true)).unwrap_or(false);
            if !had {
                let at = ts(l, "timestamp_last_reply").unwrap_or(now);
                let day = chrono::DateTime::from_timestamp(at, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
                let iid = ulid::Ulid::new().to_string();
                conn.execute(
                    "INSERT INTO crm_interactions (id,contact_id,date,type,notes,created,updated,direction,subject,message_id) VALUES (?1,?2,?3,'email',?4,?5,?5,'in','',?6)",
                    rusqlite::params![&iid, &contact, &day, "Replied to an Instantly campaign (the reply is in that inbox)", at, &mid],
                )?;
            }
        }
        // Their enrollment in the campaign's sequence says how it ended.
        if !seq.is_empty() && (contacted_at.is_some() || replied) {
            let st = if replied { "replied" } else if status == 3 { "finished" } else { "stopped" };
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO crm_enrollments (sequence_id,contact_id,status,step,enrolled_by,created,updated,cohort,signal) VALUES (?1,?2,?3,0,?4,?5,?5,'instantly','')",
                rusqlite::params![&seq, &contact, st, by, ts(l, "timestamp_created").unwrap_or(now)],
            )?;
            if inserted > 0 {
                match st {
                    "replied" => n.replied += 1,
                    "finished" => n.finished += 1,
                    _ => {}
                }
            }
        }
    }
    Ok(n)
}

async fn import_route(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let campaigns = body.get("campaigns").and_then(Value::as_array).cloned().unwrap_or_default();
    let leads = body.get("leads").and_then(Value::as_array).cloned().unwrap_or_default();
    if campaigns.is_empty() && leads.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "send campaigns and leads as Instantly's API returns them" }))).into_response();
    }
    let by = source_of(&body, &headers);
    let out: Arc<Mutex<Option<Counts>>> = Arc::new(Mutex::new(None));
    let w = out.clone();
    let n_leads = leads.len();
    let res = state
        .store
        .write_async(move |conn| {
            let n = import(conn, &campaigns, &leads, &by)?;
            let applied = n.campaigns + n.people_made + n.contacted + n.replied + n.finished + n.bounced + n.unsubscribed > 0 || n.people_matched > 0;
            *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(n);
            Ok(WriteOutcome { applied, events: if applied { vec![ev("crm_contact", "", MutationKind::Updated), ev("crm_campaign", "", MutationKind::Created)] } else { vec![] } })
        })
        .await;
    if let Err(e) = res {
        return internal(e);
    }
    let n = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take().unwrap_or_default();
    tracing::info!(target: "amux::crm", campaigns = n.campaigns, people_made = n.people_made, people_matched = n.people_matched, contacted = n.contacted,
        replied = n.replied, finished = n.finished, bounced = n.bounced, unsubscribed = n.unsubscribed, skipped = n.skipped,
        measured = true, n_considered = n_leads, verdict = "crm_instantly_imported", "Instantly's campaigns and leads were brought into the CRM");
    Json(json!({ "ok": true, "campaigns": n.campaigns, "people_made": n.people_made, "people_matched": n.people_matched, "contacted": n.contacted,
        "replied": n.replied, "finished": n.finished, "bounced": n.bounced, "unsubscribed": n.unsubscribed, "skipped": n.skipped, "n_considered": n_leads }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> rusqlite::Connection {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate::apply_all(&mut c).unwrap();
        c
    }

    #[test]
    fn instantly_history_comes_in_once_and_keeps_its_people_out_of_new_sequences() {
        let c = db();
        let camp = json!({ "id": "cmp-1", "name": "nab-2026-preshow", "status": 3, "daily_limit": 50, "email_list": ["ethan@usemixpeek.com"],
            "campaign_schedule": { "schedules": [{ "timing": { "from": "09:00", "to": "16:00" }, "days": { "1": true, "2": true, "3": true, "4": true, "5": true }, "timezone": "America/Detroit" }] },
            "sequences": [{ "steps": [
                { "type": "email", "delay": 0, "variants": [{ "subject": "quick one", "body": "<p>Hi {{firstName}},</p><p>a note &amp; a link</p>" }] },
                { "type": "email", "delay": 3, "variants": [{ "subject": "", "body": "<p>Bump</p>" }] } ] }] });
        let sent = |id: &str, email: &str, status: i64, replies: i64| json!({ "id": id, "email": email, "first_name": "Ada", "last_name": "L", "company_name": "Acme",
            "campaign": "cmp-1", "status": status, "email_reply_count": replies, "timestamp_created": "2026-04-01T10:00:00Z",
            "timestamp_updated": "2026-04-05T10:00:00Z", "timestamp_last_contact": "2026-04-02T15:00:00Z", "timestamp_last_reply": "2026-04-03T09:00:00Z",
            "status_summary": { "lastStep": { "from": "ethan@usemixpeek.com", "stepID": "0_1_0" } } });
        let leads = vec![
            sent("l1", "ada@acme.io", 3, 0),
            sent("l2", "bo@acme.io", 1, 1),
            sent("l3", "cy@acme.io", -1, 0),
            json!({ "id": "l4", "email": "dee@acme.io", "status": 1 }),
            json!({ "id": "l5", "email": "", "status": 1 }),
            json!({ "id": "l6", "email": "a>\r\nDATA\r\n@x.io", "status": 1 }),
        ];
        let n = import(&c, std::slice::from_ref(&camp), &leads, "worker:t").unwrap();
        assert_eq!((n.campaigns, n.people_made, n.contacted, n.replied, n.finished, n.bounced, n.skipped), (1, 4, 3, 1, 1, 1, 2), "{n:?}");
        // The campaign carries Instantly's schedule and limit; the sequence its steps as text.
        let (status, sched, limit): (String, String, i64) = c.query_row("SELECT status, schedule, daily_limit FROM crm_campaigns WHERE source='instantly:cmp-1'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((status.as_str(), limit), ("done", 50));
        let sched: Value = serde_json::from_str(&sched).unwrap();
        assert_eq!(sched, json!({ "hours": "9-16", "days": "1,2,3,4,5", "tz": "America/Detroit" }));
        let steps: String = c.query_row("SELECT steps FROM crm_sequences WHERE source='instantly:cmp-1'", [], |r| r.get(0)).unwrap();
        let steps: Value = serde_json::from_str(&steps).unwrap();
        assert_eq!(steps[0]["template"], json!("Subject: quick one\n\nHi {first_name},\n\na note & a link"));
        assert_eq!(steps[1]["day"], json!(3));
        // Each person keeps the inbox that wrote to them, and the send is on record.
        let ada: String = c.query_row("SELECT id FROM crm_contacts WHERE email='ada@acme.io'", [], |r| r.get(0)).unwrap();
        let ext: String = c.query_row("SELECT external FROM crm_contacts WHERE id=?1", [&ada], |r| r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&ext).unwrap()["mailbox"], json!("ethan@usemixpeek.com"));
        let (mb, step): (String, i64) = c.query_row("SELECT mailbox, step FROM crm_touches WHERE contact_id=?1 AND status='done'", [&ada], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((mb.as_str(), step), ("ethan@usemixpeek.com", 2));
        // Finished, replied and bounced are never enrolled again; the uncontacted one can be.
        let who = |e: &str| -> String { c.query_row("SELECT id FROM crm_contacts WHERE email=?1", [e], |r| r.get(0)).unwrap() };
        assert_eq!(crate::api::crm_outbound::done_with(&c, &ada).map(|x| x.0), Some("crm_enroll_refused_exhausted"));
        assert_eq!(crate::api::crm_outbound::done_with(&c, &who("bo@acme.io")).map(|x| x.0), Some("crm_enroll_refused_replied"));
        assert_eq!(crate::api::crm_outbound::done_with(&c, &who("cy@acme.io")).map(|x| x.0), Some("crm_enroll_refused_bounced"));
        assert_eq!(crate::api::crm_outbound::done_with(&c, &who("dee@acme.io")), None);
        // Twice is once.
        let again = import(&c, &[camp], &leads, "worker:t").unwrap();
        assert_eq!((again.campaigns, again.people_made, again.contacted, again.replied, again.finished, again.bounced), (0, 0, 0, 0, 0, 0), "{again:?}");
        let touches: i64 = c.query_row("SELECT COUNT(*) FROM crm_touches", [], |r| r.get(0)).unwrap();
        assert_eq!(touches, 3);
    }
}
