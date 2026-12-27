//! `email.held`, `email.sent` and `email.refused`: what happened to an email a worker or a person sent
//! (docs/design/pipeline-placement.md, "Any work is a pipeline"). Every way out of here writes one row to the
//! send ledger (`integrations::email::email_log`), so this reads that one file on from where it stopped, and no
//! sender has to remember to report. `email.received` is the other half (runtime_jobs/email_events.rs).
//!
//! What a row means is `email::row_delivered`'s to say. The event carries who it went to and its subject, never
//! its body. The same row read twice is one event: its key is the row's hash. The first look of a server's life
//! goes back ten minutes, which covers a restart and does not replay a year.

use crate::api::session_verbs::emit_event_store;
use crate::api::AppState;
use crate::integrations::email::{email_log_path, row_delivered};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

const FIRST_LOOK_S: i64 = 600;
/// The most read in one pass; the rest waits for the next.
const READ_MAX: u64 = 4 * 1024 * 1024;

/// Whole lines after `from`, and where the next look starts. A half-written last line is left for later. A file
/// that is shorter than before was replaced, and is read from its start.
pub(crate) fn new_lines(path: &Path, from: u64) -> std::io::Result<(Vec<String>, u64)> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let from = if from > len { 0 } else { from };
    f.seek(SeekFrom::Start(from))?;
    let mut b = Vec::new();
    f.take(READ_MAX).read_to_end(&mut b)?;
    let end = b.iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1);
    let lines = String::from_utf8_lossy(&b[..end]).lines().filter(|l| !l.trim().is_empty()).map(String::from).collect();
    Ok((lines, from + end as u64))
}

/// The event a ledger row is, or None for a row that is not an email's fate.
pub(crate) fn event_of(row: &Value) -> Option<(&'static str, Value)> {
    let kind = match row_delivered(row) {
        (true, _) => "email.sent",
        (false, "parked") => "email.held",
        (false, "refused" | "rejected") => "email.refused",
        _ => return None,
    };
    let text = |k: &str| match &row[k] {
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
        v => v.as_str().unwrap_or("").to_string(),
    };
    Some((kind, json!({"to": text("to"), "cc": text("cc"), "from": text("from"), "subject": text("subject"), "approval_id": row["approval_id"],
        "message_id": row["message_id"], "approved": row["approved"], "why": if kind == "email.sent" { String::new() } else { format!("{}{}", text("reason"), text("blocked")) }})))
}

pub(crate) async fn tick(state: &AppState, home: &Path) {
    static AT: Mutex<Option<u64>> = Mutex::new(None);
    let path = email_log_path(home);
    let from = AT.lock().ok().and_then(|g| *g);
    let read = tokio::task::spawn_blocking(move || {
        // A long ledger's first look starts near its end; older rows are left out by their time below.
        let start = from.unwrap_or_else(|| std::fs::metadata(&path).map_or(0, |m| m.len().saturating_sub(READ_MAX / 2)));
        new_lines(&path, start)
    }).await;
    let (lines, next) = match read {
        Ok(Ok(v)) => v,
        // No ledger yet: nothing has been sent from here.
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return,
        other => {
            tracing::warn!(error = ?other.err(), measured = false, n_considered = 0, verdict = "email_ledger_unread", "the send ledger could not be read; no email events this pass");
            return;
        }
    };
    let oldest = chrono::Utc::now().timestamp() - FIRST_LOOK_S;
    let mut n = 0;
    for l in &lines {
        // A first look can begin inside a row.
        let Ok(row) = serde_json::from_str::<Value>(l) else { continue };
        let at = row["ts"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map_or(0, |t| t.timestamp());
        if from.is_none() && at < oldest {
            continue;
        }
        let Some((kind, data)) = event_of(&row) else { continue };
        let key = format!("email-ledger:{}", hex::encode(&Sha256::digest(l.as_bytes())[..12]));
        emit_event_store(&state.store, row["session"].as_str().unwrap_or(""), kind, Some(data), Some(key), "email").await;
        n += 1;
    }
    if let Ok(mut g) = AT.lock() {
        *g = Some(next);
    }
    if n > 0 {
        tracing::info!(emitted = n, measured = true, n_considered = lines.len(), verdict = "email_ledger_events", "what happened to sent mail was written as events");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_fate_is_its_own_event_and_no_body_is_carried() {
        let base = json!({"endpoint": "send", "to": "boss@acme.example", "subject": "November", "session": "books", "body": "private words"});
        let with = |more: Value| { let mut b = base.clone(); b.as_object_mut().unwrap().extend(more.as_object().unwrap().clone()); event_of(&b) };
        let (k, d) = with(json!({"via": "gmail", "message_id": "<1@x>"})).unwrap();
        assert_eq!((k, d["to"].as_str(), d["message_id"].as_str()), ("email.sent", Some("boss@acme.example"), Some("<1@x>")));
        assert!(!d.to_string().contains("private words"));
        assert_eq!(with(json!({"blocked": "external_needs_approval", "approval_id": "apr_1"})).unwrap().0, "email.held");
        assert_eq!(with(json!({"via": "refused", "refused": true, "reason": "no account"})).unwrap().0, "email.refused", "a refusal carries a via and is still not a departure");
        assert!(with(json!({})).is_none(), "a row that says nothing is not made into news");
        assert_eq!(event_of(&json!({"to": ["a@x", "b@x"], "via": "gmail"})).unwrap().1["to"], "a@x, b@x");
    }

    #[test]
    fn only_whole_new_lines_are_read_and_a_replaced_file_starts_over() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("l");
        std::fs::write(&p, "{\"a\":1}\n{\"b\":").unwrap();
        let (l, at) = new_lines(&p, 0).unwrap();
        assert_eq!((l.len(), at), (1, 8), "the half-written one waits");
        std::fs::write(&p, "{\"a\":1}\n{\"b\":2}\n").unwrap();
        assert_eq!(new_lines(&p, at).unwrap(), (vec!["{\"b\":2}".to_string()], 16));
        assert_eq!(new_lines(&p, 16).unwrap().0.len(), 0);
        std::fs::write(&p, "{\"c\":3}\n").unwrap();
        assert_eq!(new_lines(&p, 16).unwrap().0, ["{\"c\":3}"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_sent_email_reaches_whoever_waits_for_it_once() {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::api::standing_approvals::tests::test_state();
        let old = (chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339();
        crate::integrations::email::email_log(tmp.path(), json!({"ts": old, "session": "books", "to": "x@x", "via": "gmail"}));
        crate::integrations::email::email_log(tmp.path(), json!({"session": "books", "to": "boss@acme.example", "via": "gmail"}));
        tick(&st, tmp.path()).await;
        tick(&st, tmp.path()).await;
        let got = st.store.read_async(|c| Ok(c.query_row("SELECT COUNT(*), MAX(session) FROM session_events WHERE type='email.sent'", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?)).await.unwrap();
        assert_eq!(got, (1, "books".to_string()), "last week's mail is not news, and a second look repeats nothing");
    }
}
