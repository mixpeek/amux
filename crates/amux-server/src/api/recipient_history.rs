//! What one person was already sent, on every channel (AF-1812).
//!
//! Owner, 2026-12-11 16:55: "make amux check what was already SENT, on every
//! channel, before a worker drafts, parks or reports an outbound touch as
//! pending, so nothing goes out twice." Specimen PPL-13500: a LinkedIn connect
//! with a note on 12-09, an email on 12-10 and a follow-up on 12-11. The email
//! guard (email_prior.rs) saw only the email ledger, so nothing put the
//! LinkedIn note and the earlier email beside the draft.
//!
//! `sends` resolves the recipients a draft names (email addresses, a LinkedIn
//! or X URL, a handle, a phone number) to CRM contacts, then gathers, for the
//! last `days`:
//!
//! - delivered email to any of their addresses (the send ledger);
//! - outbound requests (LinkedIn, X, iMessage, WhatsApp, Slack) that were sent
//!   to them, by recipient, by target URL or through one of their CRM touches;
//! - CRM touches done or approved for them.
//!
//! `near_duplicate` names the sends a new draft repeats: the same channel and
//! the same action to the same person inside the window.

use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;

/// Hours in which the same channel and action to the same person is a repeat.
pub const WINDOW_H: f64 = 72.0;
/// Days of history a held draft carries.
pub const DAYS: i64 = 30;
const CAP: usize = 30;

/// A recipient string, normalised for matching: a lowercased address out of
/// `Name <a@b>`, a URL or handle without scheme, `www.`, `@` or trailing `/`,
/// or a phone number's digits.
pub fn ident(raw: &str) -> String {
    let s = crate::api::email_prior::address(raw);
    if s.contains('@') && !s.starts_with('@') {
        return s;
    }
    let digits: String = s.chars().filter(char::is_ascii_digit).collect();
    if digits.len() >= 7 && s.chars().all(|c| c.is_ascii_digit() || " +-().".contains(c)) {
        return digits;
    }
    s.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.")
        .trim_start_matches('@').trim_end_matches('/').to_string()
}

/// The last path segment of a profile URL or a bare handle: `linkedin.com/in/joel-o` -> `joel-o`.
fn handle(id: &str) -> String {
    id.rsplit('/').find(|p| !p.is_empty()).unwrap_or(id).to_string()
}

/// CRM contacts any of `idents` names: (id, name, emails, every identifier
/// the contact is reached by: addresses, profile handles, phone digits).
fn contacts(conn: &Connection, idents: &[String]) -> Vec<(String, String, Vec<String>, Vec<String>)> {
    let mut out: Vec<(String, String, Vec<String>, Vec<String>)> = Vec::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, COALESCE(name,''), COALESCE(email,''), COALESCE(linkedin,''), COALESCE(twitter,''), COALESCE(phone,'')
           FROM crm_contacts WHERE COALESCE(deleted,0)=0",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
            r.get::<_, String>(4)?, r.get::<_, String>(5)?))
    }) else {
        return out;
    };
    let handles: Vec<String> = idents.iter().filter(|i| !i.contains('@') || i.starts_with('@')).map(|i| handle(i)).collect();
    for (id, name, email, linkedin, twitter, phone) in rows.flatten() {
        let emails: Vec<String> = email.split([',', ';', ' ']).map(ident).filter(|e| e.contains('@')).collect();
        let hit = emails.iter().any(|e| idents.contains(e))
            || [&linkedin, &twitter].iter().any(|u| !u.trim().is_empty() && handles.contains(&handle(&ident(u))))
            || (!phone.trim().is_empty() && idents.contains(&ident(&phone)));
        if hit {
            let mut all = emails.clone();
            for u in [&linkedin, &twitter] {
                if !u.trim().is_empty() {
                    all.push(handle(&ident(u)));
                }
            }
            if !phone.trim().is_empty() {
                all.push(ident(&phone));
            }
            out.push((id, name, emails, all));
        }
    }
    out
}

/// Every send to the people `recipients` names in the last `days`, newest
/// first, across channels. `measured` says whether the CRM could be read; an
/// email-only answer with `measured: false` is not "nothing elsewhere".
pub fn sends(home: &Path, conn: Option<&Connection>, recipients: &[String], days: i64) -> Value {
    let idents: Vec<String> = recipients.iter().map(|r| ident(r)).filter(|r| !r.is_empty()).collect();
    let since = chrono::Utc::now().timestamp() - days * 86_400;
    let mut rows: Vec<(i64, Value)> = Vec::new();
    let found = conn.map(|c| contacts(c, &idents)).unwrap_or_default();
    let mut emails: Vec<String> = idents.iter().filter(|i| i.contains('@') && !i.starts_with('@')).cloned().collect();
    for (_, _, e, _) in &found {
        emails.extend(e.iter().cloned());
    }
    // Everything this person is reached by: what the draft named plus what
    // their CRM record holds, so an iMessage to their phone and an email to
    // their address are the same person's history.
    let mut known: Vec<String> = idents.iter().flat_map(|i| [i.clone(), handle(i)]).collect();
    for (_, _, _, all) in &found {
        known.extend(all.iter().cloned());
    }
    emails.sort();
    emails.dedup();
    for r in crate::api::email_prior::sent_to(home, &emails, days) {
        let at = r.get("ts").and_then(Value::as_str)
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp()).unwrap_or(0);
        rows.push((at, json!({"channel": "email", "action": r["endpoint"], "at": r["ts"], "state": "sent",
            "to": r["to"], "subject": r["subject"], "ref": r["approval_id"], "by": r["session"], "text": r["body_preview"]})));
    }
    if let Some(c) = conn {
        let ids: Vec<String> = found.iter().map(|(id, ..)| id.clone()).collect();
        let excerpt = |t: &str| t.chars().take(300).collect::<String>();
        for id in &ids {
            if let Ok(mut st) = c.prepare(
                "SELECT id, channel, action, status, COALESCE(done_at, approved_at, updated), COALESCE(assignee,''), COALESCE(target_url,''), COALESCE(body,'')
                   FROM crm_touches WHERE contact_id=?1 AND status IN ('done','approved') AND COALESCE(deleted,0)=0
                    AND COALESCE(done_at, approved_at, updated) >= ?2",
            ) {
                let it = st.query_map(rusqlite::params![id, since], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, String>(7)?))
                });
                for (tid, ch, act, status, at, by, url, body) in it.into_iter().flatten().flatten() {
                    rows.push((at, json!({"channel": ch, "action": act, "at": at, "state": status, "contact": id,
                        "ref": format!("TCH-{tid}"), "by": by, "to": url, "text": excerpt(&body)})));
                }
            }
        }
        if let Ok(mut st) = c.prepare(
            "SELECT o.id, o.channel, o.action, o.state, COALESCE(o.done_at, o.decided_at, o.created_at), o.worker,
                    COALESCE(o.recipient,''), COALESCE(o.target_url,''), COALESCE(t.contact_id,''), COALESCE(o.body,'')
               FROM outbound_requests o LEFT JOIN crm_touches t ON t.id = o.crm_touch
              WHERE o.state IN ('sent','approved','scheduled') AND COALESCE(o.done_at, o.decided_at, o.created_at) >= ?1",
        ) {
            let it = st.query_map([since], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?, r.get::<_, String>(9)?))
            });
            for (oid, ch, act, state, at, by, to, url, contact, body) in it.into_iter().flatten().flatten() {
                let reached = |w: &str| !w.is_empty() && { let i = ident(w); known.contains(&i) || known.contains(&handle(&i)) };
                if ids.contains(&contact) || reached(&to) || reached(&url) {
                    rows.push((at, json!({"channel": ch, "action": act, "at": at, "state": state, "contact": contact,
                        "ref": format!("OUT-{oid}"), "by": by, "to": if to.is_empty() { url } else { to }, "text": excerpt(&body)})));
                }
            }
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    let n = rows.len();
    let list: Vec<Value> = rows.into_iter().take(CAP).map(|(_, v)| v).collect();
    json!({
        "measured": conn.is_some(),
        "why_unmeasured": if conn.is_some() { Value::Null } else { json!("the CRM could not be read, so only email is listed") },
        "contacts": found.iter().map(|(id, name, ..)| json!({"id": id, "name": name})).collect::<Vec<_>>(),
        "days": days,
        "n_considered": n,
        "sends": list,
    })
}

/// Actions a person gets once: a second one is a repeat whatever it says.
const ONE_SHOT: &[&str] = &["connect", "invite", "follow"];
/// Word overlap (Jaccard) at which two messages say the same thing.
const SAME_WORDS: f64 = 0.7;

fn words(t: &str) -> std::collections::BTreeSet<String> {
    t.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
}

/// Whether two texts say the same thing: most of their words are shared.
pub fn same_words(a: &str, b: &str) -> bool {
    let (x, y) = (words(a), words(b));
    if x.is_empty() || y.is_empty() {
        return false;
    }
    x.intersection(&y).count() as f64 / x.union(&y).count() as f64 >= SAME_WORDS
}

/// The sends in `history` a new draft repeats: the same channel and action
/// inside `window_h` hours of `now`, and either an action a person gets once
/// (a connect, an invite, a follow) or the same words. A different message
/// on the same channel is a conversation, not a repeat (an approved "See you
/// at 3" does not make "See you at 4" one). A request still held is not
/// listed: asking for it again returns that same request (outbound.rs).
pub fn near_duplicate(history: &Value, channel: &str, action: &str, text: &str, window_h: f64, now: i64) -> Vec<Value> {
    let cutoff = now - (window_h * 3600.0) as i64;
    history["sends"].as_array().cloned().unwrap_or_default().into_iter()
        .filter(|s| s["channel"].as_str() == Some(channel) && s["action"].as_str() == Some(action))
        .filter(|s| ONE_SHOT.contains(&action) || same_words(text, s["text"].as_str().unwrap_or("")))
        .filter(|s| {
            let at = s["at"].as_i64().or_else(|| s["at"].as_str()
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp())).unwrap_or(0);
            at >= cutoff
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE crm_contacts (id TEXT, name TEXT, email TEXT, linkedin TEXT, twitter TEXT, phone TEXT, deleted INTEGER);
             CREATE TABLE crm_touches (id INTEGER, contact_id TEXT, channel TEXT, action TEXT, status TEXT, done_at INTEGER,
               approved_at INTEGER, updated INTEGER, assignee TEXT, target_url TEXT, deleted INTEGER, body TEXT);
             CREATE TABLE outbound_requests (id INTEGER, worker TEXT, channel TEXT, action TEXT, state TEXT, recipient TEXT,
               target_url TEXT, crm_touch INTEGER, created_at INTEGER, decided_at INTEGER, done_at INTEGER, body TEXT);",
        ).unwrap();
        c
    }

    #[test]
    fn one_person_is_found_by_address_profile_or_phone_and_every_channel_is_listed() {
        let home = tempfile::tempdir().unwrap();
        let c = db();
        let now = chrono::Utc::now().timestamp();
        c.execute("INSERT INTO crm_contacts VALUES ('PPL-13500','Joel O','Joel@Example.com','https://www.linkedin.com/in/joel-o/','','+1 (555) 010-2000',0)", []).unwrap();
        c.execute("INSERT INTO crm_contacts VALUES ('PPL-2','Other','other@example.com','','','',0)", []).unwrap();
        c.execute("INSERT INTO crm_touches VALUES (845,'PPL-13500','linkedin','connect','done',?1,NULL,?1,'gtm-campaigns','',0,'Hi Joel')", [now - 2 * 86400]).unwrap();
        c.execute("INSERT INTO crm_touches VALUES (846,'PPL-2','linkedin','connect','done',?1,NULL,?1,'gtm','',0,'hi')", [now - 3600]).unwrap();
        c.execute("INSERT INTO outbound_requests VALUES (77,'gtm','imessage','message','sent','15550102000','',NULL,?1,?1,?1,'text')", [now - 7200]).unwrap();
        c.execute("INSERT INTO outbound_requests VALUES (78,'gtm','x','reply','sent','@someone','',NULL,?1,?1,?1,'text')", [now - 7200]).unwrap();
        crate::integrations::email::email_log(home.path(), json!({"endpoint": "send", "via": "gmail", "approved": true,
            "approval_id": "apr_e7311e71075a99e6", "to": "joel@example.com", "subject": "Hello", "session": "gtm-campaigns"}));
        for who in ["Joel <joel@example.com>", "linkedin.com/in/joel-o", "+1 555 010 2000"] {
            let h = sends(home.path(), Some(&c), &[who.to_string()], DAYS);
            let chans: Vec<&str> = h["sends"].as_array().unwrap().iter().map(|s| s["channel"].as_str().unwrap()).collect();
            assert!(chans.contains(&"linkedin") && chans.contains(&"email") && chans.contains(&"imessage"), "{who}: {h}");
            assert!(!h.to_string().contains("PPL-2") && !h.to_string().contains("OUT-78"), "another person's sends: {h}");
            assert_eq!(h["measured"], json!(true));
        }
        let unread = sends(home.path(), None, &["joel@example.com".into()], DAYS);
        assert_eq!(unread["measured"], json!(false), "no CRM read is said, never read as nothing elsewhere");
    }

    #[test]
    fn a_repeat_is_the_same_channel_and_action_inside_the_window() {
        let now = 1_800_000_000i64;
        let h = json!({"sends": [
            {"channel": "linkedin", "action": "connect", "at": now - 3600},
            {"channel": "email", "action": "send", "at": "2027-01-15T07:00:00Z"},
            {"channel": "imessage", "action": "message", "at": now - 10 * 86400, "text": "Following up on the deck"},
        ]});
        assert_eq!(near_duplicate(&h, "linkedin", "connect", "", WINDOW_H, now).len(), 1, "a second connect is a repeat");
        assert!(near_duplicate(&h, "linkedin", "message", "", WINDOW_H, now).is_empty(), "another action is not a repeat");
        assert!(near_duplicate(&h, "imessage", "message", "Following up on the deck", WINDOW_H, now).is_empty(), "outside the window");
        let chat = json!({"sends": [{"channel": "imessage", "action": "message", "at": now - 600, "text": "See you at 3"}]});
        assert!(near_duplicate(&chat, "imessage", "message", "Running late, 10 minutes", WINDOW_H, now).is_empty(),
            "another message in a conversation is not a repeat");
        assert_eq!(near_duplicate(&chat, "imessage", "message", "see you at 3!", WINDOW_H, now).len(), 1, "the same words are");
    }
}
