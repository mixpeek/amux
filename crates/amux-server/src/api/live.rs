//! Live views: tell every open dashboard which of its views a write changed.
//!
//! Owner, 2026-12-08 (MSG-133820), on the Outbound tab: "Make it so all
//! screens real time update. For example this should update without me
//! refreshing." The tab refreshed on a 30 s timer and nothing else, because no
//! write behind it said anything: outbound_requests, crm_touches, social_queue
//! and bridge_outbound all committed with `events: vec![]`, and a held email is
//! a FILE, which the store never sees.
//!
//! ONE SIGNAL, TWO SOURCES. A view subscribes to a KEY (`outbound`, `social`,
//! `calls`, ...), and the SSE stream turns keys into the existing
//! `{"type":"invalidate","keys":[...]}` event the client already parses.
//! - Database writes need no call site at all. The writer connection carries an
//!   SQLite update hook (db::writer_loop) that names every table a transaction
//!   touched; [`keys_for_table`] maps a table to the views that read it, and the
//!   keys are published only after the transaction commits. So the ~80 write
//!   sites on these tables, in handlers and in background senders alike, are
//!   covered by one table, and a new write site is covered without anyone
//!   remembering to add an event.
//! - Writes outside the database (the held-email files in
//!   api/email_approval.rs) call [`touch`] themselves.
//!
//! A key carries no data, so a scoped member's stream gets it too: it says
//! "refetch", and the refetch is filtered at the read boundary like any other.
//!
//! Log signal: every published key is counted per key, and [`stats`] is joined
//! into `/api/debug/sse` as `live_invalidates`, beside the stream's own gauges.
//! The client counts the refreshes it ran (`verdict=live_view_refreshed`).

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

/// Every key this server publishes, for the docs and the lagged-client path:
/// a client that missed keys is told all of them.
pub const KEYS: &[&str] = &["outbound", "social", "calls", "schedules", "calendar", "journal", "crm"];

/// The views a write to `table` changes. Empty for every table no view reads.
///
/// The Outbound feed (api/outbound_feed.rs) is a projection over five tables
/// plus the email-approval files; each is listed here so a write from any
/// path, a worker's POST or a sender's state change, reaches the open tab.
pub fn keys_for_table(table: &str) -> &'static [&'static str] {
    match table {
        "outbound_requests" | "bridge_outbound" | "_amux_approval_cards" => &["outbound"],
        "crm_touches" => &["outbound", "crm"],
        "social_queue" => &["outbound", "social"],
        "social_slots" | "social_posts" | "social_accounts" | "social_account_checks" => &["social"],
        "calls" => &["calls"],
        "schedules" | "schedule_runs" | "schedule_audit" => &["schedules"],
        "cal_events" => &["calendar"],
        "journal_entries" => &["journal"],
        t if t.starts_with("crm_") => &["crm"],
        _ => &[],
    }
}

/// The broadcast every SSE connection subscribes to. One key per message.
pub fn channel() -> &'static tokio::sync::broadcast::Sender<&'static str> {
    static TX: OnceLock<tokio::sync::broadcast::Sender<&'static str>> = OnceLock::new();
    TX.get_or_init(|| tokio::sync::broadcast::channel(1024).0)
}

fn counts() -> &'static Mutex<BTreeMap<&'static str, u64>> {
    static C: OnceLock<Mutex<BTreeMap<&'static str, u64>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Publish that `key`'s view changed. Cheap and never blocks: with no stream
/// attached the send fails and only the counter moves.
pub fn touch(key: &'static str) {
    if let Ok(mut c) = counts().lock() {
        *c.entry(key).or_insert(0) += 1;
    }
    // An Err only means no dashboard holds a stream right now: nothing to tell.
    if channel().send(key).is_err() {
        tracing::trace!(target: "amux::live", key, verdict = "live_invalidate_unheard", "no open dashboard to tell");
    }
}

/// Per-key publish counts since this process started (volatile, like the rest
/// of /api/debug/sse). `None` when the counter could not be read, so a zero is
/// never confused with an unread counter.
pub fn stats() -> Option<BTreeMap<&'static str, u64>> {
    counts().lock().ok().map(|c| c.clone())
}

/// The invalidate event for a set of keys, in the shape app.js parses.
pub fn invalidate_payload(keys: &[&str]) -> String {
    format!(
        "{{\"type\":\"invalidate\",\"keys\":{}}}",
        serde_json::to_string(keys).unwrap_or_else(|_| "[]".into())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_outbound_source_table_names_the_outbound_view() {
        for t in ["outbound_requests", "crm_touches", "social_queue", "bridge_outbound", "_amux_approval_cards"] {
            assert!(keys_for_table(t).contains(&"outbound"), "{t} feeds the Outbound tab");
        }
        assert!(keys_for_table("crm_contacts").contains(&"crm"));
        assert!(keys_for_table("_amux_state_events").is_empty(), "a table no view reads publishes nothing");
        for t in ["outbound_requests", "crm_touches", "social_queue", "calls", "schedules", "cal_events", "journal_entries", "crm_deals"] {
            for k in keys_for_table(t) {
                assert!(KEYS.contains(k), "{k} is listed in KEYS");
            }
        }
    }

    #[test]
    fn the_payload_is_the_invalidate_shape_the_client_parses() {
        assert_eq!(invalidate_payload(&["outbound", "social"]), r#"{"type":"invalidate","keys":["outbound","social"]}"#);
    }
}
