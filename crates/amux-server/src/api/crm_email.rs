//! A CRM touch sent through the email API (gtm-engine, 2026-11-30).
//!
//! `/api/email/send` and `/api/email/reply` take `crm_touch_id`. When that
//! email actually leaves (sent at once, or released from the approval hold,
//! now or at its scheduled time), the touch is marked done the way the CRM's
//! own sender marks one (`crm_agent::record_done`): `done_at`, an outbound
//! interaction (so `/api/crm/funnel` counts the person as contacted), its
//! sequence's next step planned, and `crm.touch.done` emitted. A send that is
//! refused, rejected or discarded never reaches this, so it marks nothing.
//!
//! The approval release has no `AppState` (it is also called by the scheduled
//! send job), so the store comes on `EmailCtx::crm_store`, falling back to the
//! one the router installs. Without either, a send is logged as unlinked
//! rather than silently dropped.
//!
//! An email naming a touch the owner already approved, to that person with
//! the approved words, and due today or earlier, is not held a second time
//! ([`approved_touch_release`]); a touch dated later stays held, so its send
//! time is still the owner's to schedule.
//!
//! Log verdicts: crm_touch_email_released_by_touch_approval, crm_touch_email_held,
//! crm_touch_done_by_email, crm_touch_approved_by_email_release,
//! crm_touch_email_not_approved,
//! crm_touch_email_already_done, crm_touch_email_unknown,
//! crm_touch_email_unlinked.

use serde_json::{json, Value};
use std::sync::OnceLock;

static STORE: OnceLock<crate::db::SharedStore> = OnceLock::new();

/// The CRM store this process registered, for readers outside this file
/// (recipient_history.rs via email.rs, AF-1812).
pub(crate) fn store() -> Option<crate::db::SharedStore> {
    STORE.get().cloned()
}

pub fn install_store(store: crate::db::SharedStore) {
    if STORE.set(store).is_err() {
        tracing::debug!("crm_email store already installed; keeping the first");
    }
}

/// The `crm_touch_id` a request names, trimmed; empty when none.
pub fn touch_of(body: &Value) -> String {
    body.get("crm_touch_id").and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// Before anything is sent or held: the touch must exist, be an email touch,
/// and not be done already. `Err` is the refusal body (nothing was sent).
pub fn check(store: Option<&crate::db::SharedStore>, id: &str) -> Result<(), Value> {
    if id.is_empty() {
        return Ok(());
    }
    let Some(store) = store.or_else(|| STORE.get()) else { return Ok(()) };
    let Ok(conn) = store.read() else { return Ok(()) };
    let own: Option<String> = conn
        .query_row("SELECT mailbox FROM crm_touches WHERE id=?1 AND deleted IS NULL AND status='approved' AND channel='email' AND mailbox<>'' AND COALESCE(sequence,'')=''", [id], |r| r.get(0))
        .ok();
    if let Some(from) = own {
        tracing::info!(target: "amux::crm", touch = %id, mailbox = %from, measured = true, n_considered = 1, verdict = "crm_touch_sent_by_crm",
            "a worker's send was refused: the owner picked the address and the CRM sends this email itself");
        return Err(json!({ "error": format!("the owner approved CRM touch {id} to go from {from}, and the CRM sends it itself; nothing more was sent"), "code": "crm_touch_sent_by_crm" }));
    }
    let row: Option<(String, String)> = conn
        .query_row("SELECT status, channel FROM crm_touches WHERE id=?1 AND deleted IS NULL", [id], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok();
    match row {
        None => Err(json!({ "error": format!("no CRM touch {id}; nothing was sent"), "code": "crm_touch_unknown" })),
        Some((_, ch)) if ch != "email" => Err(json!({
            "error": format!("CRM touch {id} is a {ch} touch, not an email; nothing was sent"), "code": "crm_touch_not_email" })),
        Some((st, _)) if st == "done" => Err(json!({
            "error": format!("CRM touch {id} is already done; nothing was sent"), "code": "crm_touch_already_done" })),
        _ => Ok(()),
    }
}

/// The owner already approved this touch in the CRM, so its email needs no
/// second approval (gtm-campaigns, 2026-12-04: six approved touches sat an
/// hour behind a second hold each). Only when the email is the touch the
/// owner read: the touch is approved and an email, every outside recipient is
/// the touch's person, and the words are the approved body (whitespace and the
/// unsubscribe footer aside; a leading `Subject:` line in the touch is the
/// subject, not the body). Anything else is held as before, and the log says
/// which part differed.
pub fn approved_touch_release(store: Option<&crate::db::SharedStore>, id: &str, externals: &[String], message: &str) -> Option<String> {
    if id.is_empty() || externals.is_empty() {
        return None;
    }
    let store = store.or_else(|| STORE.get())?;
    let conn = store.read().ok()?;
    let row: Option<(String, String, String, String, String)> = conn
        .query_row(
            "SELECT t.status, t.channel, t.body, COALESCE(c.email,''), t.due_date FROM crm_touches t LEFT JOIN crm_contacts c ON c.id=t.contact_id \
             WHERE t.id=?1 AND t.deleted IS NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok();
    let (status, channel, approved, person, due) = row?;
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let why = match release_mismatch(&status, &channel, &approved, &person, externals, message)
        .or_else(|| not_due(&due, &today))
    {
        None => {
            tracing::info!(target: "amux::crm", touch = %id, measured = true, n_considered = 1, verdict = "crm_touch_email_released_by_touch_approval",
                "the owner approved this CRM touch; its email goes out without a second approval");
            return Some(format!("owner-approved CRM touch {id}"));
        }
        Some(why) => why,
    };
    tracing::info!(target: "amux::crm", touch = %id, why, measured = true, n_considered = 1, verdict = "crm_touch_email_held",
        "an email for a CRM touch is held for approval: it is not the touch the owner approved");
    None
}

/// A touch dated after `today` is held, so the owner can still pick its send
/// time when approving the draft (Outbound's scheduled send); releasing it now
/// would send it early.
fn not_due(due: &str, today: &str) -> Option<&'static str> {
    let d = due.trim();
    (!d.is_empty() && d.get(..10).unwrap_or(d) > today).then_some("touch_not_due_yet")
}

/// Why an email is not the approved touch, or None when it is.
fn release_mismatch(status: &str, channel: &str, approved: &str, person: &str, externals: &[String], message: &str) -> Option<&'static str> {
    if status != "approved" {
        return Some("touch_not_approved");
    }
    if channel != "email" {
        return Some("touch_not_email");
    }
    let person = person.trim().to_ascii_lowercase();
    let addr = |e: &str| e.rsplit('<').next().unwrap_or(e).trim_end_matches('>').trim().to_ascii_lowercase();
    if person.is_empty() || externals.iter().any(|e| addr(e) != person) {
        return Some("recipient_not_the_touch_person");
    }
    let words = |t: &str| -> String {
        let t = t.replace(UNSUBSCRIBE_FOOTER, "");
        let t = t.trim_start();
        let t = match t.split_once('\n') {
            Some((first, rest)) if first.trim_start().to_ascii_lowercase().starts_with("subject:") => rest,
            _ => t,
        };
        t.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    if words(approved).is_empty() || words(approved) != words(message) {
        return Some("body_not_the_approved_words");
    }
    None
}

/// The email for touch `id` left. Marks it done, records the outbound
/// interaction, plans the next step and emits crm.touch.done. `approved_by`
/// names the person who released it from the email approval hold: that IS the
/// owner approving this touch, so a touch still drafted in the CRM is approved
/// by them first. A send that was never held needs the touch approved in the
/// CRM already.
///
/// `from` is the inbox it left from. A touch with no inbox yet (one a worker
/// sent through the email API rather than the CRM's pool sender) records it,
/// so the touch, the sequence's Progress, the Outbound feed and the send log
/// name the same inbox, and the inbox's daily cap counts the send.
pub async fn sent(store: Option<&crate::db::SharedStore>, id: &str, endpoint: &str, res: &Value, approved_by: Option<&str>, from: &str) {
    if id.is_empty() {
        return;
    }
    let Some(store) = store.or_else(|| STORE.get()).cloned() else {
        tracing::warn!(target: "amux::crm", touch = %id, measured = false, n_considered = 0, verdict = "crm_touch_email_unlinked",
            "an email for a CRM touch went out, but no CRM store is installed here; the touch was not marked done");
        return;
    };
    let gid = res.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    let thread = res.get("thread_id").and_then(Value::as_str).unwrap_or("").to_string();
    let subject = res.get("subject").and_then(Value::as_str).unwrap_or("").to_string();
    let result = format!("sent by email ({endpoint}{})", if gid.is_empty() { String::new() } else { format!(", gmail {gid}") });
    let tid = id.to_string();
    let from_addr = crate::integrations::email::parse_addresses(from).into_iter().next().unwrap_or_default().trim().to_lowercase();
    let approver = approved_by.map(|a| if a.trim().is_empty() { "owner".to_string() } else { a.trim().to_string() });
    let out = std::sync::Arc::new(std::sync::Mutex::new(None::<Result<Value, &'static str>>));
    let w = out.clone();
    let r = store
        .write_async(move |c| {
            let status: Option<String> = c
                .query_row("SELECT status FROM crm_touches WHERE id=?1 AND deleted IS NULL", [&tid], |r| r.get(0))
                .ok();
            if status.as_deref() == Some("done") {
                *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Err("already_done"));
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            if let Some(by) = &approver {
                let n = c.execute(
                    "UPDATE crm_touches SET status='approved', approved_by=?2, approved_at=?3, updated=?3 WHERE id=?1 AND deleted IS NULL AND status IN ('planned','drafted')",
                    rusqlite::params![&tid, by, crate::api::crm_accounts::now_secs()],
                )?;
                if n > 0 {
                    tracing::info!(target: "amux::crm", touch = %tid, approved_by = %by, measured = true, n_considered = 1, verdict = "crm_touch_approved_by_email_release",
                        "the owner released this touch's email from the approval hold, which approves the touch");
                }
            }
            if !thread.is_empty() {
                c.execute("UPDATE crm_touches SET sent_thread=?2, sent_subject=COALESCE(NULLIF(?3,''), sent_subject) WHERE id=?1",
                    rusqlite::params![&tid, &thread, &subject])?;
            }
            if !from_addr.is_empty() {
                let n = c.execute("UPDATE crm_touches SET mailbox=?2 WHERE id=?1 AND mailbox=''", rusqlite::params![&tid, &from_addr])?;
                if n > 0 {
                    tracing::info!(target: "amux::crm", touch = %tid, mailbox = %from_addr, measured = true, n_considered = 1, verdict = "crm_touch_mailbox_from_send",
                        "a touch sent through the email API records the inbox it left from");
                }
            }
            let r = crate::api::crm_agent::record_done(c, &tid, false, &result, "")?;
            let applied = r.is_ok();
            let events = match &r {
                Ok(t) => {
                    use amux_core::revision::MutationKind::Updated;
                    let (contact, account) = (t["contact_id"].as_str().unwrap_or(""), t["account_id"].as_str().unwrap_or(""));
                    let owner = if contact.is_empty() { crate::api::crm_accounts::ev("crm_account", account, Updated) } else { crate::api::crm_accounts::ev("crm_contact", contact, Updated) };
                    vec![crate::api::crm_accounts::ev("crm_touch", &tid, Updated), owner]
                }
                Err(_) => vec![],
            };
            *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(r);
            Ok(crate::db::WriteOutcome { applied, events })
        })
        .await;
    if let Err(e) = r {
        tracing::warn!(target: "amux::crm", touch = %id, error = %e, measured = false, n_considered = 1, verdict = "crm_touch_email_unlinked",
            "an email for a CRM touch went out, but the touch could not be marked done");
        return;
    }
    let taken = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    match taken {
        Some(Ok(mut t)) => {
            t["done_by"] = json!(format!("email/{endpoint}"));
            tracing::info!(target: "amux::crm", touch = %id, endpoint, measured = true, n_considered = 1, verdict = "crm_touch_done_by_email",
                "an email for a CRM touch went out; the touch is done and its next step planned");
            let idem = format!("crm.touch.done:{}", ulid::Ulid::new());
            crate::api::session_verbs::emit_event_store(&store, "crm", "crm.touch.done", Some(t), Some(idem), "crm").await;
        }
        Some(Err("already_done")) => tracing::info!(target: "amux::crm", touch = %id, measured = true, n_considered = 1, verdict = "crm_touch_email_already_done",
            "an email for a CRM touch went out, and the touch was already done; nothing changed"),
        Some(Err("not_approved")) => tracing::warn!(target: "amux::crm", touch = %id, measured = true, n_considered = 1, verdict = "crm_touch_email_not_approved",
            "an email for a CRM touch went out, but the owner never approved the touch in the CRM; it stays open. Approve the touch, then mark it done"),
        _ => tracing::warn!(target: "amux::crm", touch = %id, measured = true, n_considered = 1, verdict = "crm_touch_email_unknown",
            "an email named a CRM touch that does not exist; nothing was marked"),
    }
}

/// The footer the CRM sender's pool inboxes add (owner, 2026-12-02: mailto
/// unsubscribe, no public link). A reply saying so is honoured by
/// crm_outbound::on_reply. Email from the owner's own mailbox through
/// /api/email carries no footer (owner, 2026-12-04).
pub const UNSUBSCRIBE_FOOTER: &str = "Reply unsubscribe to stop these emails";

/// `body` with the unsubscribe footer after a blank line, once.
pub fn with_unsubscribe_footer(body: &str) -> String {
    if body.contains(UNSUBSCRIBE_FOOTER) {
        return body.to_string();
    }
    tracing::info!(target: "amux::crm", measured = true, n_considered = 1, verdict = "crm_unsubscribe_footer_added",
        "a CRM email carries the reply-to-unsubscribe footer");
    format!("{}\n\n{}", body.trim_end(), UNSUBSCRIBE_FOOTER)
}

/// `List-Unsubscribe: <mailto:MAILBOX?subject=unsubscribe>` for a CRM touch;
/// none for ordinary email.
pub fn unsubscribe_headers(touch: &str, mailbox: &str) -> Vec<(String, String)> {
    if touch.trim().is_empty() || mailbox.trim().is_empty() {
        return vec![];
    }
    vec![("List-Unsubscribe".to_string(), format!("<mailto:{}?subject=unsubscribe>", mailbox.trim()))]
}

#[cfg(test)]
mod unsubscribe_tests {
    use super::*;

    #[test]
    fn an_approved_touch_releases_only_its_own_words_to_its_own_person() {
        let ext = vec!["Ana Li <Ana@Acme.io>".to_string()];
        let msg = with_unsubscribe_footer("Hi Ana,\n\nquick  question.\n");
        let ok = |st: &str, ch: &str, body: &str, person: &str, ext: &[String], m: &str| release_mismatch(st, ch, body, person, ext, m);
        assert_eq!(ok("approved", "email", "Subject: hello\nHi Ana,\nquick question.", "ana@acme.io", &ext, &msg), None);
        assert_eq!(ok("drafted", "email", "Hi Ana, quick question.", "ana@acme.io", &ext, &msg), Some("touch_not_approved"));
        assert_eq!(ok("approved", "linkedin", "Hi Ana, quick question.", "ana@acme.io", &ext, &msg), Some("touch_not_email"));
        assert_eq!(ok("approved", "email", "Hi Ana, quick question.", "bo@acme.io", &ext, &msg), Some("recipient_not_the_touch_person"));
        let two = vec!["ana@acme.io".to_string(), "bo@acme.io".to_string()];
        assert_eq!(ok("approved", "email", "Hi Ana, quick question.", "ana@acme.io", &two, &msg), Some("recipient_not_the_touch_person"));
        assert_eq!(ok("approved", "email", "Hi Ana, a different question.", "ana@acme.io", &ext, &msg), Some("body_not_the_approved_words"));
        assert_eq!(ok("approved", "email", "", "ana@acme.io", &ext, ""), Some("body_not_the_approved_words"));
        assert_eq!(not_due("", "2026-12-04"), None, "no date: due now");
        assert_eq!(not_due("2026-12-04", "2026-12-04"), None, "due today");
        assert_eq!(not_due("2026-12-03", "2026-12-04"), None, "overdue");
        assert_eq!(not_due("2026-12-05", "2026-12-04"), Some("touch_not_due_yet"), "a later date stays held for a scheduled send");
    }

    #[test]
    fn a_crm_email_gets_the_footer_once_and_the_mailto_header() {
        let b = with_unsubscribe_footer("Hi Ana,\n\nquick question.\n");
        assert!(b.ends_with("quick question.\n\nReply unsubscribe to stop these emails"), "{b}");
        assert_eq!(with_unsubscribe_footer(&b), b, "added once");
        assert_eq!(
            unsubscribe_headers("touch-1", "owner@mixpeek.com"),
            vec![("List-Unsubscribe".to_string(), "<mailto:owner@mixpeek.com?subject=unsubscribe>".to_string())]
        );
        assert!(unsubscribe_headers("", "owner@mixpeek.com").is_empty(), "ordinary email gets no header");
    }
}
