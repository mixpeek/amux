//! The signup-welcome rule: one narrow, owner-set exception to the external
//! email hold (owner, 2026-12-11 11:49 via amux-orchestrator: "Mixpeek signup
//! welcome emails from mixpeek-ops-server must send automatically, not be held
//! for his approval").
//!
//! A `POST /api/email/send` skips the hold under this rule only when ALL of:
//!
//! - the body says `"rule": "signup_welcome"`;
//! - the sending worker has `AMUX_EMAIL_WELCOME_AUTO=1` (scoped, worker >
//!   group > global; the owner sets it in the Scope tab). The process env
//!   (server.env) wins over every scope, so `AMUX_EMAIL_WELCOME_AUTO=0` there
//!   is the kill switch for every worker at once;
//! - it is from `AMUX_EMAIL_WELCOME_FROM` (default info@mixpeek.com);
//! - it has exactly one external recipient, in `to`, and no external cc;
//! - that recipient was never welcomed before (one welcome per address,
//!   kept in `<AMUX_HOME>/email-welcome.jsonl`);
//! - fewer than `AMUX_EMAIL_WELCOME_DAILY_CAP` (default 10) welcomes went
//!   out in the last 24 hours, so a bug cannot mass-mail.
//!
//! Anything else is held exactly as before, with the same 403
//! `approval_required`, and the reason the rule did not apply is logged
//! (`verdict=email_welcome_rule_not_applied`). A welcome under the rule still
//! goes through the link check and the already-sent check, and is written to
//! `/api/email/log` with its session like every send.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const RULE: &str = "signup_welcome";
pub const ON_KEY: &str = "AMUX_EMAIL_WELCOME_AUTO";
pub const FROM_KEY: &str = "AMUX_EMAIL_WELCOME_FROM";
pub const CAP_KEY: &str = "AMUX_EMAIL_WELCOME_DAILY_CAP";
const DEFAULT_FROM: &str = "info@mixpeek.com";
const DEFAULT_CAP: usize = 10;

fn scoped(home: &Path, worker: &str, key: &str) -> Option<String> {
    crate::environment::resolve_in(home, crate::environment::Scope::Lane(worker), key, crate::environment::process(key).as_deref())
        .map(|r| r.value.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn ledger(home: &Path) -> PathBuf {
    home.join("email-welcome.jsonl")
}

fn sent_rows(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(ledger(home))
        .map(|s| s.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
        .unwrap_or_default()
}

/// Why the rule applies to this send (`Ok`), or why it does not (`Err`).
/// Pure apart from reading the scope and the ledger; `now` is unix seconds.
pub fn check(home: &Path, worker: &str, from: &str, to: &str, externals: &[String], now: i64) -> Result<String, String> {
    if scoped(home, worker, ON_KEY).as_deref() != Some("1") {
        return Err(format!("{ON_KEY} is not 1 for {worker}"));
    }
    let want_from = scoped(home, worker, FROM_KEY).unwrap_or_else(|| DEFAULT_FROM.into());
    if !from.trim().eq_ignore_ascii_case(&want_from) {
        return Err(format!("from {from} is not {want_from}"));
    }
    let recipient = to.trim().to_ascii_lowercase();
    if externals.len() != 1 || recipient.contains(',') || externals[0].trim().to_ascii_lowercase() != recipient {
        return Err("a welcome goes to exactly one external recipient, in `to`, with no external cc".into());
    }
    let rows = sent_rows(home);
    if rows.iter().any(|r| r["to"].as_str() == Some(recipient.as_str())) {
        return Err(format!("{recipient} was already welcomed"));
    }
    let cap = scoped(home, worker, CAP_KEY).and_then(|v| v.parse::<usize>().ok()).unwrap_or(DEFAULT_CAP);
    let today = rows.iter().filter(|r| now - r["at"].as_i64().unwrap_or(0) < 86_400).count();
    if today >= cap {
        return Err(format!("the daily cap is reached ({today} of {cap} in 24 h)"));
    }
    Ok(recipient)
}

/// Record a welcome that went out, so the same address is never welcomed twice.
pub fn record(home: &Path, worker: &str, recipient: &str, now: i64) {
    use std::io::Write;
    let line = json!({"to": recipient, "at": now, "session": worker}).to_string() + "\n";
    let wrote = std::fs::OpenOptions::new().create(true).append(true).open(ledger(home)).and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = wrote {
        tracing::warn!(worker, recipient, error = %e, measured = true, n_considered = 1,
            verdict = "email_welcome_ledger_write_failed", "a welcome went out but could not be recorded");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home_with(worker_env: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("sessions")).unwrap();
        std::fs::write(d.path().join("sessions").join("ops.env"), worker_env).unwrap();
        d
    }

    #[test]
    fn only_a_switched_on_worker_from_the_set_address_to_one_new_recipient_passes() {
        if std::env::var(ON_KEY).is_ok() {
            return; // the process env decides here; nothing to assert
        }
        let d = home_with("AMUX_EMAIL_WELCOME_AUTO=1\n");
        let h = d.path();
        let one = vec!["new@acme.io".to_string()];
        assert_eq!(check(h, "ops", "info@mixpeek.com", "new@acme.io", &one, 1000), Ok("new@acme.io".into()));
        assert!(check(h, "ops", "ethan@mixpeek.com", "new@acme.io", &one, 1000).unwrap_err().contains("is not info@mixpeek.com"));
        assert!(check(h, "ops", "info@mixpeek.com", "new@acme.io, b@x.io", &["new@acme.io".into(), "b@x.io".into()], 1000).is_err());
        let off = home_with("");
        assert!(check(off.path(), "ops", "info@mixpeek.com", "new@acme.io", &one, 1000).unwrap_err().contains("is not 1"));
        // One welcome per address.
        record(h, "ops", "new@acme.io", 1000);
        assert!(check(h, "ops", "info@mixpeek.com", "New@Acme.io", &["New@Acme.io".into()], 1001).unwrap_err().contains("already welcomed"));
    }

    #[test]
    fn the_daily_cap_stops_a_runaway_sender() {
        if std::env::var(ON_KEY).is_ok() || std::env::var(CAP_KEY).is_ok() {
            return;
        }
        let d = home_with("AMUX_EMAIL_WELCOME_AUTO=1\nAMUX_EMAIL_WELCOME_DAILY_CAP=2\n");
        let h = d.path();
        record(h, "ops", "a@x.io", 10_000);
        record(h, "ops", "b@x.io", 10_001);
        let err = check(h, "ops", "info@mixpeek.com", "c@x.io", &["c@x.io".into()], 10_002).unwrap_err();
        assert!(err.contains("daily cap"), "{err}");
        // A day later the window has moved on.
        assert!(check(h, "ops", "info@mixpeek.com", "c@x.io", &["c@x.io".into()], 10_002 + 86_400).is_ok());
    }
}
