//! What was already sent to the people a held draft goes to.
//!
//! Owner, 2026-11-30: "emails are being sent a bunch of times without an
//! understanding of what was sent, this is going to get us flagged as spam.
//! You need to always check sent emails when you draft emails thru the
//! outbound flow. This should be amux harness rule."
//!
//! Measured over the 7 days before: 24 outside recipients got more than one
//! send (27 extra sends), nearly all replies on a thread that had just had one
//! (two on one thread 35 minutes apart, three within 12 minutes on another).
//! Each was approved on its own. The approval dedupe (`draft_key`) only
//! matches a draft that is still PENDING, so once the first copy went out the
//! second looked new to the worker and to the approver.
//!
//! So before a draft to an outside recipient is held, the hold path reads the
//! send ledger (`email-sent.jsonl`, every departed send amux made):
//!
//! - a send to the same recipient with the same subject (reply prefixes
//!   stripped) inside `AMUX_EMAIL_RESEND_WINDOW_H` (default 72) refuses the
//!   draft and names what went out, unless the caller passes `resend_reason`;
//! - every held draft carries the last 30 days of sends to its recipients, so
//!   the approver sees them beside the draft.
//!
//! Sends made outside amux (by hand in Gmail) are not in the ledger. The
//! worker's own read of the thread is still the check for those.

use serde_json::{json, Value};
use std::path::Path;

/// Default hours in which a same-subject resend to the same person is refused.
pub const RESEND_WINDOW_H: f64 = 72.0;
/// Days of history attached to a held draft.
pub const HISTORY_DAYS: i64 = 30;
const HISTORY_CAP: usize = 10;

/// Lowercased address out of `Name <a@b>` or `a@b`.
pub fn address(raw: &str) -> String {
    let s = raw.trim();
    let inner = match (s.rfind('<'), s.rfind('>')) {
        (Some(i), Some(j)) if j > i => &s[i + 1..j],
        _ => s,
    };
    inner.trim().trim_matches('"').to_lowercase()
}

/// The subject a thread keeps across replies: lowercased, with any run of
/// `re:`, `fwd:`, `fw:` and `[external]` tags stripped from the front.
pub fn thread_subject(subject: &str) -> String {
    let mut s = subject.trim().to_lowercase();
    loop {
        let before = s.len();
        for pre in ["re:", "fwd:", "fw:", "[external]"] {
            if let Some(rest) = s.strip_prefix(pre) {
                s = rest.trim_start().to_string();
            }
        }
        if s.len() == before {
            return s;
        }
    }
}

fn row_recipients(row: &Value) -> Vec<String> {
    ["to", "cc"]
        .iter()
        .filter_map(|k| row.get(*k).and_then(Value::as_str))
        .flat_map(|v| v.split(','))
        .map(address)
        .filter(|a| a.contains('@'))
        .collect()
}

fn row_epoch(row: &Value) -> Option<f64> {
    let ts = row.get("ts").and_then(Value::as_str)?;
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| t.timestamp_millis() as f64 / 1000.0)
}

/// Departed sends from the ledger, newest first, that reached any of
/// `recipients` within `days`. Each is trimmed to what a reader needs.
pub fn sent_to(home: &Path, recipients: &[String], days: i64) -> Vec<Value> {
    let want: Vec<String> = recipients.iter().map(|r| address(r)).collect();
    let log = crate::integrations::email::read_email_log(home, days, usize::MAX, "");
    let rows = log.get("log").and_then(Value::as_array).cloned().unwrap_or_default();
    rows.into_iter()
        .filter(|r| r.get("delivered").and_then(Value::as_bool) == Some(true))
        .filter(|r| row_recipients(r).iter().any(|a| want.contains(a)))
        .map(|r| {
            json!({
                "ts": r.get("ts").cloned().unwrap_or(Value::Null),
                "to": r.get("to").cloned().unwrap_or(Value::Null),
                "subject": r.get("subject").cloned().unwrap_or(Value::Null),
                "session": r.get("session").cloned().unwrap_or(Value::Null),
                "endpoint": r.get("endpoint").cloned().unwrap_or(Value::Null),
                "approval_id": r.get("approval_id").cloned().unwrap_or(Value::Null),
                "body_preview": r.get("body_preview").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// The sends in `history` on the same thread subject within `window_h` of `now`.
pub fn recent_same_thread(history: &[Value], subject: &str, window_h: f64, now: f64) -> Vec<Value> {
    let want = thread_subject(subject);
    if want.is_empty() {
        return Vec::new();
    }
    history
        .iter()
        .filter(|r| thread_subject(r.get("subject").and_then(Value::as_str).unwrap_or("")) == want)
        .filter(|r| row_epoch(r).is_some_and(|t| now - t <= window_h * 3600.0))
        .cloned()
        .collect()
}

/// What the hold path decides for one draft.
pub struct Prior {
    /// The last [`HISTORY_DAYS`] of sends to these recipients, capped, for the preview.
    pub history: Vec<Value>,
    /// Same-thread sends inside the resend window; non-empty refuses the draft
    /// unless the caller gave a reason.
    pub repeats: Vec<Value>,
    pub window_h: f64,
}

pub fn check(home: &Path, lane: &str, recipients: &[String], subject: &str) -> Prior {
    let window_h = crate::api::session_verbs::scoped_setting_in(home, lane, "AMUX_EMAIL_RESEND_WINDOW_H")
        .and_then(|v| v.trim().trim_matches('"').parse::<f64>().ok())
        .filter(|h| h.is_finite() && *h >= 0.0)
        .unwrap_or(RESEND_WINDOW_H);
    let all = sent_to(home, recipients, HISTORY_DAYS);
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let repeats = recent_same_thread(&all, subject, window_h, now);
    let history = all.into_iter().take(HISTORY_CAP).collect();
    Prior { history, repeats, window_h }
}

/// A reply answers a message the counterparty sent at `inbound_epoch`: our
/// sends before it were answered, so only sends at or after it still count
/// as repeats. gtm-engine, 2026-12-02: three prospects replied after our last
/// send and each response was refused as already sent.
pub fn answered_since(prior: &mut Prior, inbound_epoch: f64, lane: &str) {
    let before = prior.repeats.len();
    prior.repeats.retain(|r| row_epoch(r).is_none_or(|t| t >= inbound_epoch));
    let dropped = before - prior.repeats.len();
    if dropped > 0 {
        tracing::info!(session = %lane, n_considered = before, measured = true, answered = dropped,
            still_repeats = prior.repeats.len(), verdict = "email_reply_answers_new_inbound",
            "a reply answers an inbound newer than our earlier sends on the thread; those sends are not repeats");
    }
}

/// The refusal for a draft that repeats a recent send, or `None` to hold it.
pub fn refusal(prior: &Prior, lane: &str, endpoint: &str, subject: &str, resend_reason: &str) -> Option<Value> {
    if prior.repeats.is_empty() || !resend_reason.trim().is_empty() {
        if !prior.repeats.is_empty() {
            tracing::info!(session = %lane, endpoint, n_considered = prior.repeats.len(), measured = true,
                verdict = "email_resend_with_reason",
                "a draft repeats a recent send on its thread and gave a reason; parked as a repeat that only the owner can override (AF-1812)");
        }
        return None;
    }
    tracing::warn!(session = %lane, endpoint, n_considered = prior.repeats.len(), measured = true,
        window_h = prior.window_h, verdict = "email_already_sent_refused",
        "a draft to an outside recipient repeats a send on the same thread inside the resend window; refused before it reached the owner");
    Some(json!({
        "error": format!(
            "already sent on this thread in the last {} hours: {} send(s) to these recipients with subject \"{}\". Read what went out before drafting again",
            prior.window_h, prior.repeats.len(), thread_subject(subject)),
        "code": "email_already_sent",
        "already_sent": prior.repeats,
        "next": "If this is a deliberate follow-up, send it again with \"resend_reason\": \"<why another email now>\". That only parks it as a REPEAT: the owner sees the reason and the earlier sends on every channel, and it goes out only if the owner overrides it (AF-1812). Do not tell the owner it is waiting until you have parked it.",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger(home: &Path, rows: &[Value]) {
        let p = crate::integrations::email::email_log_path(home);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(p, text).unwrap();
    }

    fn ago(h: f64) -> String {
        (chrono::Utc::now() - chrono::Duration::milliseconds((h * 3_600_000.0) as i64))
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
    }

    #[test]
    fn subjects_and_addresses_normalize() {
        assert_eq!(thread_subject("RE: [EXTERNAL] Re: Following up"), "following up");
        assert_eq!(thread_subject("Fwd: FW: Pilot"), "pilot");
        assert_eq!(address("Ann Lee <Ann@Example.org>"), "ann@example.org");
        assert_eq!(address(" bob@example.org "), "bob@example.org");
    }

    #[test]
    fn a_reply_on_a_thread_that_just_had_one_is_refused_and_a_reason_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        ledger(dir.path(), &[
            // The send this draft repeats: same person, same thread, 35 minutes ago.
            json!({"ts": ago(0.6), "endpoint": "reply", "via": "gmail", "to": "Ann <ann@example.org>",
                   "subject": "Re: Pilot", "session": "gtm"}),
            // A different thread to the same person: history, not a repeat.
            json!({"ts": ago(30.0), "endpoint": "send", "via": "gmail", "to": "ann@example.org",
                   "subject": "Invoice", "session": "gtm"}),
            // Held, never departed: not a send.
            json!({"ts": ago(0.2), "endpoint": "reply", "blocked": "approval_required",
                   "to": "ann@example.org", "subject": "Re: Pilot", "session": "gtm"}),
            // Same thread, someone else.
            json!({"ts": ago(0.5), "endpoint": "reply", "via": "gmail", "to": "carl@example.org",
                   "subject": "Re: Pilot", "session": "gtm"}),
        ]);
        let prior = check(dir.path(), "gtm", &["ann@example.org".into()], "RE: Pilot");
        assert_eq!(prior.repeats.len(), 1, "{:?}", prior.repeats);
        assert_eq!(prior.history.len(), 2, "both departed sends to ann, not the held one or carl's");
        let refused = refusal(&prior, "gtm", "reply", "RE: Pilot", "").expect("refused");
        assert_eq!(refused["code"], "email_already_sent");
        assert_eq!(refused["already_sent"][0]["subject"], "Re: Pilot");
        assert!(refusal(&prior, "gtm", "reply", "RE: Pilot", "they asked for the deck").is_none(),
            "a stated reason holds it for the owner instead");
    }

    #[test]
    fn a_reply_to_an_inbound_newer_than_our_send_is_not_a_repeat() {
        // gtm-engine, 2026-12-02: we sent, the prospect replied, and our
        // answer to that reply was refused as already sent.
        let dir = tempfile::tempdir().unwrap();
        ledger(dir.path(), &[json!({"ts": ago(5.0), "endpoint": "reply", "via": "gmail",
            "to": "ann@example.org", "subject": "Re: Pilot", "session": "gtm"})]);
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;

        let mut prior = check(dir.path(), "gtm", &["ann@example.org".into()], "Re: Pilot");
        assert_eq!(prior.repeats.len(), 1);
        answered_since(&mut prior, now - 2.0 * 3600.0, "gtm");   // Ann replied 2 h ago
        assert!(prior.repeats.is_empty(), "our send 5 h ago was answered");
        assert!(refusal(&prior, "gtm", "reply", "Re: Pilot", "").is_none());
        assert_eq!(prior.history.len(), 1, "the earlier send still shows beside the draft");

        // Answering an OLDER inbound (her message from before our send) is still a repeat.
        let mut prior = check(dir.path(), "gtm", &["ann@example.org".into()], "Re: Pilot");
        answered_since(&mut prior, now - 9.0 * 3600.0, "gtm");
        assert_eq!(prior.repeats.len(), 1, "a reply to the message we already answered repeats our send");
        assert!(refusal(&prior, "gtm", "reply", "Re: Pilot", "").is_some());
    }

    #[test]
    fn a_same_thread_send_older_than_the_window_is_history_only() {
        let dir = tempfile::tempdir().unwrap();
        ledger(dir.path(), &[json!({"ts": ago(24.0 * 7.0), "endpoint": "reply", "via": "gmail",
            "to": "ann@example.org", "subject": "Re: Pilot", "session": "gtm"})]);
        let prior = check(dir.path(), "gtm", &["ann@example.org".into()], "Pilot");
        assert!(prior.repeats.is_empty());
        assert_eq!(prior.history.len(), 1, "the week-old send still shows beside the draft");
        assert!(refusal(&prior, "gtm", "send", "Pilot", "").is_none());
    }
}
