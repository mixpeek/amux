//! What amux knows about each Google grant beyond the token itself (AF-1742).
//!
//! hello@amux.io's refresh token died with `invalid_grant` ("Bad Request") and
//! sat that way for 22 days. Two things made that worse than it had to be:
//!
//! 1. Every reader kept presenting the dead token. The email events reader
//!    asked Google once a minute (68 failures in one log file), gcal on every
//!    list, the canary every five minutes. A dead grant does not come back by
//!    being asked again; only a reconnect (or a transient Google fault) heals
//!    it. So once a grant is rejected, readers skip it and ONE probe an hour
//!    checks whether it recovered ([`before_refresh`], verdict
//!    `google_grant_probe`).
//! 2. Google's error carries nothing that says WHY (Testing-mode 7-day expiry,
//!    password change, account restore, admin policy). amux kept no consent
//!    time, no granted scopes and no mint count, so there was nothing to
//!    reason from. [`minted`] and [`refresh_ok`] / [`refresh_failed`] keep
//!    those, and the connectors accounts rollup shows them
//!    ([`public_record`]).
//!
//! The record never holds a token. A dead grant is keyed by a 16-hex
//! SHA-256 prefix of its refresh token, so an independent grant for the same
//! address (a legacy Gmail-only grant beside the Google one) is not parked by
//! the other's death, and a reconnect, which brings a new refresh token, is
//! never parked at all.
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

/// How often a parked (rejected) grant is tried again, unless
/// `AMUX_GOOGLE_GRANT_PROBE_S` (seconds, server.env or the Scope tab) says otherwise.
pub(crate) const PROBE_EVERY_S: f64 = 3600.0;

fn probe_every(home: &Path) -> f64 {
    crate::api::settings::effective_env(home, "AMUX_GOOGLE_GRANT_PROBE_S")
        .and_then(|v| v.trim().trim_matches('"').parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(PROBE_EVERY_S)
}
const STATE_FILE: &str = "connectors/google-grant-state.json";
/// Errors that mean the refresh token itself is dead, not that the call failed.
/// The same set connectors.rs treats as a dead grant, `invalid_auth` included.
const DEAD_GRANT_ERRORS: &[&str] = &["invalid_grant", "invalid_refresh_token", "token_revoked", "token_expired", "invalid_auth"];
/// Prefix of the error a skipped refresh returns. Contains `invalid_grant` on
/// purpose: every caller that classifies a dead mailbox greps for it.
pub(crate) const PARKED_PREFIX: &str = "google_grant_parked:";

/// One writer at a time inside this process: every update is read-modify-write.
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Stable, non-reversible name for a refresh token. Never the token.
pub(crate) fn fingerprint(refresh_token: &str) -> String {
    hex::encode(Sha256::digest(refresh_token.as_bytes()))[..16].to_string()
}

fn load(home: &Path) -> Map<String, Value> {
    crate::integrations::secure_store::read_json::<Value>(&home.join(STATE_FILE))
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save(home: &Path, all: &Map<String, Value>) {
    if let Err(error) = crate::integrations::secure_store::write(
        &home.join(STATE_FILE),
        Value::Object(all.clone()).to_string().as_bytes(),
    ) {
        tracing::warn!(%error, verdict = "google_grant_state_not_saved",
            "the Google grant record was not written; back-off and history may be lost");
    }
}

/// Run `f` on one account's record and persist it.
fn update<R>(home: &Path, account: &str, now: f64, f: impl FnOnce(&mut Map<String, Value>) -> R) -> R {
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut all = load(home);
    let rec = all
        .entry(account.to_string())
        .or_insert_with(|| json!({"first_seen_at": now}));
    if !rec.is_object() {
        *rec = json!({"first_seen_at": now});
    }
    // Always an object after the reset above; the else keeps this panic-free.
    let Some(obj) = rec.as_object_mut() else {
        return f(&mut Map::new());
    };
    let out = f(obj);
    save(home, &all);
    out
}

fn record(home: &Path, account: &str) -> Value {
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    load(home).get(account).cloned().unwrap_or(Value::Null)
}

/// What a reader may do with this refresh token now.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Gate {
    /// The grant is not known dead: refresh as usual.
    Allow,
    /// Known dead, and an hour has passed since the last try: try once.
    Probe { since: f64 },
    /// Known dead and tried within the hour: do not call Google.
    Skip { since: f64, next_probe_in: f64 },
}

/// The pure rule behind [`before_refresh`]: a parked token is tried again once
/// `every` seconds have passed since its last try.
pub(crate) fn gate_for(rec: &Value, fp: &str, now: f64, every: f64) -> Gate {
    let Some(dead) = rec.get("dead").and_then(|d| d.get(fp)) else {
        return Gate::Allow;
    };
    let since = dead["since"].as_f64().unwrap_or(now);
    let last = dead["last_probe_at"].as_f64().unwrap_or(since);
    let waited = now - last;
    if waited >= every {
        Gate::Probe { since }
    } else {
        Gate::Skip { since, next_probe_in: every - waited }
    }
}

/// Ask before presenting `refresh_token` to Google. A `Probe` answer is
/// recorded as taken (so a second reader in the same hour skips) and logged
/// as verdict `google_grant_probe`.
pub(crate) fn before_refresh(home: &Path, account: &str, refresh_token: &str, now: f64) -> Gate {
    let fp = fingerprint(refresh_token);
    let gate = gate_for(&record(home, account), &fp, now, probe_every(home));
    if let Gate::Probe { since } = gate {
        update(home, account, now, |rec| {
            if let Some(dead) = rec.get_mut("dead").and_then(|d| d.get_mut(&fp)) {
                dead["last_probe_at"] = json!(now);
            }
        });
        tracing::info!(account, age_days = (now - since) / 86_400.0, measured = true, n_considered = 1,
            verdict = "google_grant_probe",
            "a rejected Google grant gets its hourly retry; readers skip it in between");
    }
    gate
}

/// The error a reader returns when it skipped a parked grant.
pub(crate) fn parked_error(account: &str, since: f64, next_probe_in: f64, now: f64) -> String {
    format!(
        "{PARKED_PREFIX} token refresh skipped for {account}: Google rejected this grant (invalid_grant) {:.1} days ago; next probe in {} min. Reconnect: POST /api/connectors/google/auth?account={account}",
        (now - since) / 86_400.0,
        (next_probe_in / 60.0).ceil() as u64
    )
}

/// The provider's own words from an error reply, never anything else.
fn provider_error(status: u16, body: &Value, now: f64) -> Value {
    let s = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_string);
    json!({
        "error": s("error"),
        "error_description": s("error_description"),
        "error_subtype": s("error_subtype"),
        "http": status,
        "at": now,
    })
}

/// Google refused a refresh. Records the error, and when the error says the
/// token is dead, parks that token (verdict `google_grant_lost` the first time).
pub(crate) fn refresh_failed(home: &Path, account: &str, refresh_token: &str, status: u16, body: &Value, now: f64) {
    let fp = fingerprint(refresh_token);
    let err = provider_error(status, body, now);
    let dead = err["error"].as_str().is_some_and(|e| DEAD_GRANT_ERRORS.contains(&e));
    let (newly_lost, consent_at, last_ok) = update(home, account, now, |rec| {
        rec.insert("last_refresh_error".into(), err.clone());
        if !dead {
            return (false, None, None);
        }
        let parked = rec.entry("dead").or_insert_with(|| json!({}));
        if !parked.is_object() {
            *parked = json!({});
        }
        let fresh = parked.get(&fp).is_none();
        if fresh {
            parked[&fp] = json!({"since": now, "last_probe_at": now});
        }
        (fresh, rec.get("consent_at").and_then(Value::as_f64), rec.get("last_refresh_ok_at").and_then(Value::as_f64))
    });
    if newly_lost {
        tracing::warn!(account,
            provider_error = err["error"].as_str().unwrap_or(""),
            provider_description = err["error_description"].as_str().unwrap_or(""),
            provider_subtype = err["error_subtype"].as_str().unwrap_or(""),
            age_days = 0.0,
            grant_age_days = consent_at.map(|c| (now - c) / 86_400.0).unwrap_or(-1.0),
            last_ok_age_days = last_ok.map(|t| (now - t) / 86_400.0).unwrap_or(-1.0),
            measured = consent_at.is_some(), n_considered = 1,
            verdict = "google_grant_lost",
            "Google rejected a stored grant; readers now try it once an hour until it is reconnected");
    }
}

/// A refresh succeeded: the token is alive, whatever was recorded before.
pub(crate) fn refresh_ok(home: &Path, account: &str, refresh_token: &str, response: &Value, now: f64) {
    let fp = fingerprint(refresh_token);
    let healed = update(home, account, now, |rec| {
        rec.insert("last_refresh_ok_at".into(), json!(now));
        if let Some(scope) = response.get("scope").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            rec.insert("granted_scopes".into(), json!(scope));
        }
        rec.get_mut("dead")
            .and_then(Value::as_object_mut)
            .and_then(|d| d.remove(&fp))
            .and_then(|d| d["since"].as_f64())
    });
    if let Some(since) = healed {
        tracing::info!(account, age_days = (now - since) / 86_400.0, measured = true, n_considered = 1,
            verdict = "google_grant_recovered", "a parked Google grant refreshed again; readers use it normally");
    }
}

/// A consent (authorization-code exchange) produced a grant. Records the
/// consent time and scopes, counts the refresh token, and unparks the account.
pub(crate) fn minted(home: &Path, account: &str, response: &Value, now: f64) {
    let carries_refresh = response
        .get("refresh_token")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty());
    let count = update(home, account, now, |rec| {
        rec.insert("consent_at".into(), json!(now));
        if let Some(scope) = response.get("scope").and_then(Value::as_str) {
            rec.insert("granted_scopes".into(), json!(scope));
        }
        let n = rec.get("refresh_tokens_minted").and_then(Value::as_u64).unwrap_or(0) + u64::from(carries_refresh);
        rec.insert("refresh_tokens_minted".into(), json!(n));
        rec.remove("dead");
        n
    });
    tracing::info!(account, refresh_tokens_minted = count, carries_refresh, measured = true, n_considered = 1,
        verdict = "google_grant_minted", "a Google consent stored a grant; its consent time and scopes are recorded");
}

/// The record as the accounts rollup shows it. No token, no fingerprint.
pub(crate) fn public_record(home: &Path, account: &str, now: f64) -> Value {
    let rec = record(home, account);
    if rec.is_null() {
        return json!({"measured": false, "why_unmeasured": "no refresh or consent recorded for this account since AF-1742 (2026-12-09)"});
    }
    let parked: Vec<&Value> = rec.get("dead").and_then(Value::as_object).map(|d| d.values().collect()).unwrap_or_default();
    let since = parked.iter().filter_map(|d| d["since"].as_f64()).reduce(f64::min);
    let every = probe_every(home);
    let next_probe = parked.iter().filter_map(|d| d["last_probe_at"].as_f64()).reduce(f64::min).map(|t| t + every);
    json!({
        "measured": true,
        "consent_at": rec.get("consent_at"),
        "consent_age_days": rec.get("consent_at").and_then(Value::as_f64).map(|c| (now - c) / 86_400.0),
        "granted_scopes": rec.get("granted_scopes"),
        "refresh_tokens_minted": rec.get("refresh_tokens_minted").and_then(Value::as_u64).unwrap_or(0),
        "counted_since": rec.get("first_seen_at"),
        "last_refresh_ok_at": rec.get("last_refresh_ok_at"),
        "last_refresh_error": rec.get("last_refresh_error"),
        "parked_since": since,
        "next_probe_at": next_probe,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEAD: &str = "dead-refresh-fixture";

    fn lost(home: &Path, now: f64) {
        refresh_failed(home, "a@example.com", DEAD, 400,
            &json!({"error": "invalid_grant", "error_description": "Bad Request", "error_subtype": "invalid_rapt"}), now);
    }

    #[test]
    fn backoff_skips_a_rejected_grant_within_the_hour_and_probes_after() {
        let home = tempfile::tempdir().unwrap();
        let t0 = 1_000_000.0;
        assert_eq!(before_refresh(home.path(), "a@example.com", DEAD, t0), Gate::Allow);
        lost(home.path(), t0);
        assert!(matches!(before_refresh(home.path(), "a@example.com", DEAD, t0 + 60.0), Gate::Skip { .. }));
        assert!(matches!(before_refresh(home.path(), "a@example.com", DEAD, t0 + PROBE_EVERY_S - 1.0), Gate::Skip { .. }));
        assert_eq!(before_refresh(home.path(), "a@example.com", DEAD, t0 + PROBE_EVERY_S), Gate::Probe { since: t0 });
        // The probe was taken: a second reader in the same hour skips.
        assert!(matches!(before_refresh(home.path(), "a@example.com", DEAD, t0 + PROBE_EVERY_S + 5.0), Gate::Skip { .. }));
        // A different refresh token for the same address is not parked.
        assert_eq!(before_refresh(home.path(), "a@example.com", "other-grant", t0 + 60.0), Gate::Allow);
    }

    #[test]
    fn backoff_parks_every_error_connectors_treats_as_a_dead_grant() {
        for e in ["invalid_grant", "invalid_refresh_token", "token_revoked", "token_expired", "invalid_auth"] {
            let home = tempfile::tempdir().unwrap();
            refresh_failed(home.path(), "a@example.com", DEAD, 400, &json!({"error": e}), 10.0);
            assert!(matches!(before_refresh(home.path(), "a@example.com", DEAD, 20.0), Gate::Skip { .. }), "{e} must park the grant");
        }
    }

    #[test]
    fn backoff_ignores_errors_that_do_not_kill_the_grant() {
        let home = tempfile::tempdir().unwrap();
        refresh_failed(home.path(), "a@example.com", DEAD, 500, &json!({"error": "internal_failure"}), 10.0);
        assert_eq!(before_refresh(home.path(), "a@example.com", DEAD, 20.0), Gate::Allow);
    }

    #[test]
    fn backoff_clears_when_a_refresh_succeeds_or_the_owner_reconnects() {
        let home = tempfile::tempdir().unwrap();
        lost(home.path(), 100.0);
        refresh_ok(home.path(), "a@example.com", DEAD, &json!({"access_token": "x"}), 200.0);
        assert_eq!(before_refresh(home.path(), "a@example.com", DEAD, 201.0), Gate::Allow);
        lost(home.path(), 300.0);
        minted(home.path(), "a@example.com", &json!({"refresh_token": "fresh", "scope": "s"}), 400.0);
        assert_eq!(before_refresh(home.path(), "a@example.com", DEAD, 401.0), Gate::Allow);
    }

    #[test]
    fn records_consent_scopes_mint_count_and_the_providers_error_without_tokens() {
        let home = tempfile::tempdir().unwrap();
        let resp = json!({"access_token": "acc-secret", "refresh_token": "ref-secret",
            "scope": "https://www.googleapis.com/auth/gmail.modify openid"});
        minted(home.path(), "a@example.com", &resp, 1000.0);
        minted(home.path(), "a@example.com", &json!({"access_token": "acc2", "scope": "openid"}), 1100.0);
        minted(home.path(), "a@example.com", &resp, 1200.0);
        lost(home.path(), 1300.0);
        let r = public_record(home.path(), "a@example.com", 1300.0 + 86_400.0);
        assert_eq!(r["measured"], true);
        assert_eq!(r["consent_at"], json!(1200.0));
        assert_eq!(r["granted_scopes"], json!("https://www.googleapis.com/auth/gmail.modify openid"));
        assert_eq!(r["refresh_tokens_minted"], json!(2), "only consents that returned a refresh token count");
        assert_eq!(r["last_refresh_error"]["error"], json!("invalid_grant"));
        assert_eq!(r["last_refresh_error"]["error_description"], json!("Bad Request"));
        assert_eq!(r["last_refresh_error"]["error_subtype"], json!("invalid_rapt"));
        assert_eq!(r["parked_since"], json!(1300.0));
        let stored = std::fs::read_to_string(home.path().join(STATE_FILE)).unwrap_or_default()
            + &r.to_string();
        for secret in ["acc-secret", "ref-secret", DEAD, &fingerprint("ref-secret")] {
            assert!(!r.to_string().contains(secret), "public record leaked {secret}");
            if secret != fingerprint("ref-secret") {
                assert!(!stored.contains(secret), "state leaked {secret}");
            }
        }
        refresh_ok(home.path(), "a@example.com", DEAD, &json!({"access_token": "x", "scope": "openid"}), 1400.0);
        let r = public_record(home.path(), "a@example.com", 1400.0);
        assert_eq!(r["last_refresh_ok_at"], json!(1400.0));
        assert_eq!(r["granted_scopes"], json!("openid"));
        assert!(r["parked_since"].is_null());
        assert_eq!(public_record(home.path(), "nobody@example.com", 0.0)["measured"], false);
    }

    #[test]
    fn a_parked_error_still_reads_as_a_dead_grant_to_existing_classifiers() {
        let e = parked_error("a@example.com", 0.0, 1800.0, 86_400.0);
        assert!(e.starts_with(PARKED_PREFIX) && e.contains("invalid_grant") && e.contains("30 min"), "{e}");
    }
}
