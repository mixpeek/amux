//! New inbox mail as `email.received` events, so a subscription can wake a
//! worker when a particular email arrives (owner, 2026-11-12: "if I wanna wake
//! a worker and do work when a particular activity happens in email").
//!
//! Every 15 s, each connected Gmail account's inbox (the last day, newest 25)
//! is LISTED: one `messages.list` call, 5 quota units. Only ids this process
//! has not seen are then read (metadata), so a quiet inbox costs one list per
//! tick. The first tick after a start reads every listed id, as every tick
//! did before (owner, 2026-12-09: replies should land "like instantly"; the
//! old 60 s full read cost 130 units a minute per inbox, this costs 20 when
//! nothing arrives). Gmail push needs a Pub/Sub topic, which is paid
//! infrastructure; this stays inside the per-user quota of 15,000 units a
//! minute with room to spare.
//!
//! A message is one event, keyed `email:<account>:<gmail id>` so a re-read
//! never fires twice. The first read of an account only records when watching
//! began: mail already in the inbox is history, not news. The event carries
//! the envelope and the snippet (account, from, from_address, from_domain, to,
//! cc, subject, snippet, thread_id, message_id, labels, unread, bulk); the
//! body stays in Gmail. When a tick wrote any event, the CRM's capture
//! (`crm_agent::capture_now`) runs at once, so a contact's reply reaches the
//! CRM, stops their sequence and refreshes the views in the same tick rather
//! than on the CRM watch's 2-minute pass.
//!
//! Off with AMUX_EMAIL_EVENTS_SECS=0, and in an isolated (e2e) server.
//! Verdicts: email_events_emitted, email_events_seeded, email_events_read_failed,
//! email_events_state_unsaved, email_events_crm_capture.

use super::registry::ids;
use crate::api::AppState;
use crate::integrations::email::GmailClient;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const JOB: &str = ids::EMAIL_EVENTS;
const DEFAULT_SECS: i64 = 15;
const WINDOW: usize = 25;

/// The ids each account's last list returned, this process only.
#[derive(Default)]
struct Seen {
    ids: Mutex<HashMap<String, HashSet<String>>>,
    /// The mailbox's `historyId` at the last tick, per account.
    history: Mutex<HashMap<String, String>>,
}

/// Whether the mailbox changed since the last tick. The first look only takes note.
fn moved(history: &mut HashMap<String, String>, account: &str, at: &str) -> bool {
    history.insert(account.to_string(), at.to_string()).is_some_and(|before| before != at)
}

/// The listed ids (`[{id}]`) to read: every one when this process has not
/// listed the account yet, else only those the last list did not return.
pub(crate) fn unseen(listed: &[Value], seen: Option<&HashSet<String>>) -> Vec<Value> {
    listed
        .iter()
        .filter(|m| m["id"].as_str().is_some_and(|id| !id.is_empty() && seen.is_none_or(|s| !s.contains(id))))
        .cloned()
        .collect()
}

/// What counts as seen after this tick: every listed id except one that was
/// to be read and was not (a dropped metadata fetch is read again next tick).
pub(crate) fn seen_after(listed: &[Value], wanted: &[Value], read: &[Value]) -> HashSet<String> {
    let got: HashSet<&str> = read.iter().filter_map(|m| m["gmail_id"].as_str()).collect();
    let missed: HashSet<&str> = wanted.iter().filter_map(|m| m["id"].as_str()).filter(|id| !got.contains(id)).collect();
    listed.iter().filter_map(|m| m["id"].as_str()).filter(|id| !missed.contains(id)).map(str::to_string).collect()
}

fn state_path(home: &Path) -> PathBuf {
    home.join("email-events.json")
}

/// When watching began, per account, in ms since the epoch.
fn load_since(home: &Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(state_path(home))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("since_ms").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

fn save_since(home: &Path, since: &serde_json::Map<String, Value>) -> Result<(), String> {
    let tmp = state_path(home).with_extension("json.tmp");
    std::fs::write(&tmp, json!({"since_ms": since}).to_string()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, state_path(home)).map_err(|e| e.to_string())
}

/// The messages to announce: those that arrived at or after watching began.
/// Pure, so the cut is tested without Gmail.
pub(crate) fn fresh(messages: &[Value], since_ms: i64) -> Vec<&Value> {
    messages
        .iter()
        .filter(|m| m["internal_date"].as_i64().unwrap_or(0) >= since_ms && m["gmail_id"].as_str().is_some_and(|s| !s.is_empty()))
        .collect()
}

/// The bare address and its domain from a From header ("Alan <alan@acme.com>").
pub(crate) fn sender_parts(from: &str) -> (String, String) {
    let addr = match (from.rfind('<'), from.rfind('>')) {
        (Some(a), Some(b)) if b > a => &from[a + 1..b],
        _ => from,
    }
    .trim()
    .to_ascii_lowercase();
    let domain = addr.rsplit_once('@').map(|(_, d)| d.to_string()).unwrap_or_default();
    (addr, domain)
}

/// The event body for one inbox message (a summary from `inbox_messages`).
pub(crate) fn event_data(account: &str, m: &Value) -> Value {
    let (from_address, from_domain) = sender_parts(m["from"].as_str().unwrap_or(""));
    json!({
        "account": account,
        "from": m["from"],
        "from_address": from_address,
        "from_domain": from_domain,
        "to": m["to"],
        "cc": m["cc"],
        "subject": m["subject"],
        "snippet": m["body"],
        "thread_id": m["thread_id"],
        "message_id": m["message_id"],
        "gmail_id": m["gmail_id"],
        "labels": m["labels"],
        "unread": !m["read"].as_bool().unwrap_or(false),
        "bulk": m["bulk"].as_bool().unwrap_or(false),
        "date": m["date"],
    })
}

async fn tick(state: &AppState, client: &GmailClient, seen: &Seen) {
    let home = crate::config::amux_home();
    let mut since = load_since(&home);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let (mut emitted, mut seeded, mut changed) = (0usize, 0usize, false);
    for account in client.connected_accounts() {
        let Some(start) = since.get(&account).and_then(Value::as_i64) else {
            since.insert(account.clone(), json!(now_ms));
            seeded += 1;
            changed = true;
            tracing::info!(target: "amux::email_events", account = %account, measured = true, n_considered = 1,
                verdict = "email_events_seeded", "watching this inbox from now; mail already there does not fire");
            continue;
        };
        // The open Email tab refreshes when this number moves (api/live.rs), so mail read
        // or filed on a phone shows too, and a quiet mailbox makes no page ask for anything.
        match tokio::time::timeout(std::time::Duration::from_secs(20), client.history_id(&account)).await {
            Ok(Ok(at)) => {
                if moved(&mut seen.history.lock().unwrap_or_else(std::sync::PoisonError::into_inner), &account, &at) {
                    crate::api::live::touch("email");
                }
            }
            Ok(Err(e)) => tracing::debug!(target: "amux::email_events", account = %account, error = %e, measured = false,
                verdict = "email_history_unread", "whether the mailbox changed is not known; the inbox is still listed"),
            Err(_) => tracing::debug!(target: "amux::email_events", account = %account, error = "timed out after 20s", measured = false,
                verdict = "email_history_unread", "whether the mailbox changed is not known; the inbox is still listed"),
        }
        let q = format!("in:inbox after:{}", chrono::Utc::now().timestamp() - 86_400);
        let listed = match tokio::time::timeout(std::time::Duration::from_secs(20), client.list_ids(&account, &q, WINDOW, None)).await {
            Ok(Ok(v)) => v["messages"].as_array().cloned().unwrap_or_default(),
            // A parked grant (AF-1742) was skipped without calling Google; its
            // loss and hourly probe are already logged as google_grant_*.
            Ok(Err(e)) if e.starts_with(crate::integrations::google_grant::PARKED_PREFIX) => {
                tracing::debug!(target: "amux::email_events", account = %account, verdict = "email_events_grant_parked",
                    "inbox skipped: its Google grant is parked until the hourly probe or a reconnect");
                continue;
            }
            Ok(Err(e)) => {
                tracing::warn!(target: "amux::email_events", account = %account, error = %e, measured = false,
                    verdict = "email_events_read_failed", "the inbox could not be read; no email events this tick");
                continue;
            }
            Err(_) => {
                tracing::warn!(target: "amux::email_events", account = %account, error = "timed out after 20s", measured = false,
                    verdict = "email_events_read_failed", "the inbox could not be read; no email events this tick");
                continue;
            }
        };
        let wanted = {
            let g = seen.ids.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            unseen(&listed, g.get(&account))
        };
        let messages = if wanted.is_empty() {
            vec![]
        } else {
            match tokio::time::timeout(std::time::Duration::from_secs(20), client.summaries(&account, &wanted)).await {
                Ok(v) => v,
                Err(_) => {
                    tracing::warn!(target: "amux::email_events", account = %account, error = "metadata timed out after 20s", measured = false,
                        verdict = "email_events_read_failed", "new inbox mail could not be read; it is read again next tick");
                    continue;
                }
            }
        };
        seen.ids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(account.clone(), seen_after(&listed, &wanted, &messages));
        for m in fresh(&messages, start) {
            let id = m["gmail_id"].as_str().unwrap_or("");
            crate::api::session_verbs::emit_event_store(
                &state.store,
                "",
                "email.received",
                Some(event_data(&account, m)),
                Some(format!("email:{account}:{id}")),
                "email",
            )
            .await;
            emitted += 1;
        }
        tracing::debug!(target: "amux::email_events", account = %account, measured = true, n_considered = listed.len(),
            read = wanted.len(), "inbox listed");
    }
    if changed {
        if let Err(e) = save_since(&home, &since) {
            tracing::warn!(target: "amux::email_events", error = %e, verdict = "email_events_state_unsaved",
                "the watch start was not saved; the next tick seeds the account again");
        }
    }
    if emitted > 0 || seeded > 0 {
        tracing::info!(target: "amux::email_events", emitted, seeded, measured = true, n_considered = emitted,
            verdict = "email_events_emitted", "new inbox mail written as email.received events (already-seen mail is ignored by its key)");
    }
    if emitted > 0 && crate::runtime_jobs::crm_watch::enabled() {
        let t0 = std::time::Instant::now();
        let replied = crate::api::crm_agent::capture_now(state).await;
        tracing::info!(target: "amux::email_events", emitted, replied, ms = t0.elapsed().as_millis() as u64, measured = true, n_considered = emitted,
            verdict = "email_events_crm_capture", "new mail attached to people in the CRM in the same tick it was read");
    }
}

fn every() -> i64 {
    crate::config::env_i64(&super::per_job_disable_var(JOB), DEFAULT_SECS)
}

pub fn spawn(state: AppState) -> super::PeriodicTask {
    let secs = every().max(1) as u64;
    let client = std::sync::Arc::new(GmailClient::new_default());
    let seen: std::sync::Arc<Seen> = std::sync::Arc::new(Seen::default());
    super::spawn_periodic(JOB, secs, move || {
        let (state, client, seen) = (state.clone(), client.clone(), seen.clone());
        async move {
            let off = every() <= 0 || std::env::var("AMUX_ISOLATED").is_ok_and(|v| v == "1");
            if !off {
                tick(&state, &client, &seen).await;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_mail_that_arrived_after_watching_began_is_news() {
        let msgs = vec![
            json!({"gmail_id": "old", "internal_date": 1_000}),
            json!({"gmail_id": "new", "internal_date": 2_000}),
            json!({"gmail_id": "", "internal_date": 3_000}),
        ];
        let ids: Vec<&str> = fresh(&msgs, 2_000).iter().map(|m| m["gmail_id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["new"]);
    }

    #[test]
    fn the_email_tab_is_told_only_when_the_mailbox_moved() {
        let mut h = HashMap::new();
        assert!(!moved(&mut h, "a", "10"), "the first look is not a change");
        assert!(!moved(&mut h, "a", "10"));
        assert!(moved(&mut h, "a", "11"));
        assert!(!moved(&mut h, "b", "11"), "each mailbox has its own number");
    }

    #[test]
    fn a_quiet_inbox_reads_nothing_and_a_dropped_read_is_tried_again() {
        let listed = vec![json!({"id": "a"}), json!({"id": "b"}), json!({"id": "c"})];
        // The first list after a start reads everything, as every tick used to.
        assert_eq!(unseen(&listed, None).len(), 3);
        let seen: HashSet<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        assert!(unseen(&listed, Some(&seen)).is_empty(), "nothing new: no metadata read at all");
        let more = vec![json!({"id": "d"}), json!({"id": "e"}), json!({"id": "a"})];
        let wanted = unseen(&more, Some(&seen));
        assert_eq!(wanted.iter().map(|m| m["id"].as_str().unwrap()).collect::<Vec<_>>(), vec!["d", "e"]);
        // "e" could not be read: it stays unseen, so the next tick reads it.
        let after = seen_after(&more, &wanted, &[json!({"gmail_id": "d"})]);
        assert!(after.contains("d") && after.contains("a") && !after.contains("e"), "{after:?}");
        assert_eq!(unseen(&more, Some(&after)).len(), 1);
    }

    #[test]
    fn the_event_carries_the_envelope_a_filter_matches_on() {
        // The shape inbox_messages returns (integrations/email.rs), field for field.
        let m = json!({"gmail_id": "g1", "message_id": "<m1@acme.com>", "thread_id": "t1",
            "from": "Alan Smith <Alan@Acme.com>", "to": "owner@mixpeek.com", "cc": "",
            "subject": "Invoice 42", "body": "please pay", "read": false, "date": "Thu",
            "labels": ["INBOX", "UNREAD"], "bulk": false, "internal_date": 5});
        let d = event_data("owner@mixpeek.com", &m);
        assert_eq!(d["from_address"], "alan@acme.com");
        assert_eq!(d["from_domain"], "acme.com");
        assert_eq!(d["subject"], "Invoice 42");
        assert_eq!(d["snippet"], "please pay");
        assert_eq!(d["message_id"], "<m1@acme.com>");
        assert_eq!(d["unread"], true);
        assert_eq!(d["bulk"], false);
        assert_eq!(sender_parts("bob@x.io"), ("bob@x.io".into(), "x.io".into()));
    }

    #[test]
    fn the_catalog_declares_exactly_the_fields_the_event_carries() {
        let d = event_data("a@b.c", &json!({}));
        let mut carried: Vec<&str> = d.as_object().unwrap().keys().map(String::as_str).collect();
        let mut declared: Vec<&str> = crate::api::event_subs::DECLARED_FIELDS
            .iter()
            .find(|(t, _)| *t == "email.received")
            .map(|(_, f)| f.to_vec())
            .unwrap();
        carried.sort();
        declared.sort();
        assert_eq!(carried, declared, "a filter on a field the event lacks never matches");
    }
}
