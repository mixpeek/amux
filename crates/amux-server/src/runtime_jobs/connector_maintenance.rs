//! Keep renewable credentials usable even when no worker or board job runs.
//!
//! Every pass refreshes each renewable grant that is about to expire
//! (`api::connectors::maintenance_pass`). A grant that can no longer be
//! refreshed needs the owner, so the pass then TELLS the owner
//! ([`reauth_alerts`]): two Gmail grants (personal-gmail, family-gmail) died with
//! invalid_grant around 2026-10-17 and stayed dead until the owner re-consented
//! by hand on 2026-11-08, because nothing reached him. The one signal was an
//! autofix board card.
use crate::api::alerts::AlertChannels;
use crate::api::connectors::ConnectorsCtx;
use crate::api::AppState;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
const JOB: &str = super::registry::ids::CONNECTOR_MAINTENANCE;
const TICK_SECS: u64 = 300;
/// Ages (days broken) at which the owner hears about a grant: once when it
/// breaks, then at 1, 3 and 7 days, then never again until it heals and breaks
/// anew (AF-1742). A daily reminder ran 32 times for hello@amux.io and every
/// copy sat unread; four well-spaced ones are the whole budget.
const ALERT_AT_DAYS: [f64; 4] = [0.0, 1.0, 3.0, 7.0];

/// How many alert stages a grant broken for `age_s` seconds has reached, if
/// that is more than the `sent` already delivered. The caller records the
/// returned count, so a pass that was down across two stages sends ONE alert.
pub(crate) fn alert_stage_due(age_s: f64, sent: u64) -> Option<u64> {
    let reached = ALERT_AT_DAYS.iter().filter(|d| age_s >= **d * 86_400.0).count() as u64;
    (reached > sent).then_some(reached)
}
/// The alert's closing line: every reminder still to come after `stage`, so
/// the first email does not promise silence while three more are due.
pub(crate) fn reminder_note(stage: u64) -> String {
    let rest: Vec<String> = ALERT_AT_DAYS
        .iter()
        .skip(stage as usize)
        .map(|d| format!("{d:.0}"))
        .collect();
    match rest.as_slice() {
        [] => String::new(),
        [one] => format!(" amux reminds you once more at {one} days broken, then stops."),
        [init @ .., last] => format!(" amux reminds you again at {} and {last} days broken, then stops.", init.join(", ")),
    }
}
const ALERTS_FILE: &str = "connectors/reauth-alerts.json";

pub fn spawn(state: AppState) -> super::PeriodicTask {
    let secs = std::env::var(super::per_job_disable_var(JOB))
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(TICK_SECS);
    let ctx = Arc::new(ConnectorsCtx {
        home: crate::api::session_verbs::home(),
        http: Arc::new(crate::integrations::email::ReqwestTransport::new()),
    });
    spawn_with(ctx, secs, Some(state))
}

/// Private process tests supply their own home and actual HTTP provider.
pub fn spawn_with(ctx: Arc<ConnectorsCtx>, secs: u64, state: Option<AppState>) -> super::PeriodicTask {
    super::spawn_periodic(JOB, secs.max(1), move || {
        let ctx = ctx.clone();
        let state = state.clone();
        async move {
            let report = crate::api::connectors::maintenance_pass(&ctx).await;
            if let Some(state) = state {
                reauth_alerts(&crate::api::alerts::RealChannels, &state, &ctx, &report, crate::config::now_f64()).await;
            }
        }
    })
}

fn enabled(home: &Path) -> bool {
    !crate::api::settings::effective_env(home, "AMUX_CONNECTOR_REAUTH_ALERT").is_some_and(|v| {
        matches!(v.trim().trim_matches('"').to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off")
    })
}

/// The family a reconnect goes through, from the rollup's `reconnect` hint
/// (`POST /api/connectors/<family>/auth?account=...`).
fn reconnect_family(entry: &Value) -> String {
    entry["reconnect"]
        .as_str()
        .and_then(|r| r.strip_prefix("POST /api/connectors/"))
        .and_then(|r| r.split('/').next())
        .filter(|f| !f.is_empty())
        .unwrap_or("google")
        .to_string()
}

/// The owner's one-tap link: the dashboard opens Connectors and offers the
/// reconnect for that account (`#reconnect=<family>:<account>` in app.js).
fn reconnect_hash(family: &str, account: &str) -> String {
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| if b.is_ascii_alphanumeric() || b"-_.@".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect()
    };
    format!("/#reconnect={}:{}", enc(family), enc(account))
}

/// Who shows the approval screen for a reconnect of `family`.
fn provider_label(family: &str) -> &'static str {
    match family {
        "google" => "Google",
        "instagram" => "Instagram",
        "linkedin" => "LinkedIn",
        "x" => "X",
        "slack" => "Slack",
        _ => "the provider",
    }
}

/// The social sweep's `warn` list (`api/social_oauth.rs` `sweep_in`) as reauth
/// entries: keyed `<platform>:<account>` for the alert record, with the bare
/// account kept for the reconnect link. A refresh that failed only because the
/// provider was unreachable is skipped: the next pass retries it, and an alert
/// would ask the owner to fix a network blip.
pub(crate) fn social_reauth_entries(social: &Value) -> Vec<Value> {
    social["warn"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| !w["problem"].as_str().unwrap_or("").contains("unreachable"))
        .filter_map(|w| {
            let platform = w["platform"].as_str().filter(|p| !p.is_empty())?;
            let account = w["account"].as_str().unwrap_or("");
            let bare = if account == "(default)" { "" } else { account };
            Some(json!({
                "account": format!("{platform}:{}", if bare.is_empty() { "default" } else { bare }),
                "reconnect_account": bare,
                "reconnect": w["reconnect"],
                "broken": [w["problem"]],
            }))
        })
        .collect()
}

fn load(home: &Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(home.join(ALERTS_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save(home: &Path, map: &serde_json::Map<String, Value>) {
    let path = home.join(ALERTS_FILE);
    if let Err(e) = crate::integrations::secure_store::write(&path, Value::Object(map.clone()).to_string().as_bytes()) {
        tracing::warn!(error = %e, verdict = "connector_reauth_alert_state_not_saved",
            "the reauth alert record was not written; the next pass may alert again");
    }
}

/// Tell the owner about every grant that can no longer be refreshed: once
/// when it breaks, again at 1, 3 and 7 days ([`alert_stage_due`]), and nothing
/// once it works again.
///
/// A candidate from the pass's report is CONFIRMED with an uncached rollup
/// before anyone is told. The report can read a cached verdict from before a
/// re-consent (2026-11-08: both accounts still read needs_reauth minutes after
/// the owner reconnected them), and an alert on that would be false.
pub(crate) async fn reauth_alerts(
    channels: &dyn AlertChannels,
    state: &AppState,
    ctx: &ConnectorsCtx,
    report: &Value,
    now: f64,
) -> Value {
    let home = ctx.home.as_path();
    if !enabled(home) {
        return json!({"measured": false, "why_unmeasured": "AMUX_CONNECTOR_REAUTH_ALERT is off"});
    }
    let mut record = load(home);
    let candidates = report["needs_reauth"].as_array().cloned().unwrap_or_default();
    let mut confirmed: Vec<Value> = if candidates.is_empty() {
        Vec::new()
    } else {
        let fresh = crate::api::connectors::accounts_rollup(&ctx.http, home, true).await;
        fresh["needs_reauth"].as_array().cloned().unwrap_or_default()
    };
    // The pass's social sweep read server.env and tried each refresh just now,
    // so its warnings need no second confirmation.
    confirmed.extend(social_reauth_entries(&report["social"]));
    let broken: Vec<(String, String)> = confirmed
        .iter()
        .filter_map(|e| e["account"].as_str().map(|a| (a.to_string(), reconnect_family(e))))
        .collect();
    let plan = plan_alerts(&mut record, &broken, now);
    let mut changed = plan.changed;
    for (account, since) in &plan.healed {
        tracing::info!(account = %account, broken_for_h = ((now - since) / 3600.0).round(), measured = true,
            n_considered = 1, verdict = "connector_reauth_healed", "a grant that needed the owner works again");
    }
    let mut sent = Vec::new();
    for entry in &confirmed {
        let Some(account) = entry["account"].as_str() else { continue };
        let family = reconnect_family(entry);
        let Some(&(_, stage)) = plan.due.iter().find(|(a, _)| a.as_str() == account) else { continue };
        let since = record.get(account).and_then(|p| p["since"].as_f64()).unwrap_or(now);
        // A social entry is keyed `<platform>:<account>` so it cannot collide
        // with a Google address; the reconnect itself names the bare account.
        let hash = reconnect_hash(&family, entry["reconnect_account"].as_str().unwrap_or(account));
        let services = entry["broken"].as_array().map(|b| {
            b.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")
        }).unwrap_or_default();
        let lasted = entry["last_ok_age_days"].as_f64().map(|d| format!(" It last refreshed {:.1} days ago.", d)).unwrap_or_default();
        let reminder = stage > 1;
        let next = reminder_note(stage);
        let subject = format!("amux: reconnect {account}");
        let push_text = format!(
            "{account} can no longer be refreshed ({services}). Workers using it fail until you approve once. Tap to reconnect."
        );
        let link = crate::api::static_files::public_links::public_url(home)
            .map(|b| format!("{}{hash}", b.trim_end_matches('/')));
        let body = format!(
            "{account} can no longer be refreshed by amux ({services}), so every worker that uses it fails until you approve it once.{lasted}{}\n\nReconnect:\n\n{}\n\nThat opens Connectors in amux and starts the reconnect; {} then asks you to approve.{next}",
            if reminder { format!(" It has been broken for {:.0} hours.", (now - since) / 3600.0) } else { String::new() },
            link.clone().unwrap_or_else(|| "open amux, go to Connectors, and press Reconnect beside this account (set AMUX_PUBLIC_URL in server.env to get a direct link here)".into()),
            provider_label(&family),
        );
        let push = crate::push::send_all(state, "amux", &push_text, "", "connector-reauth", &hash).await;
        let push = crate::api::alerts::push_delivery_verdict(&push);
        let (email_ok, email_detail) = match crate::api::alerts::owner_email_destination(home) {
            // The owner's inbox can be the broken account itself; it then cannot
            // carry this, and push is the channel that does.
            Some((to, _)) if to.eq_ignore_ascii_case(account) => (false, format!("not sent: {to} is the account that is broken")),
            Some((to, _)) => channels.email(&to, &subject, &body).await,
            None => (false, "no AMUX_OWNER_EMAIL and no connected Gmail account".into()),
        };
        let delivered = push.is_ok() || email_ok;
        let verdict = match (delivered, family.as_str()) {
            (true, "google") => "google_grant_alerted",
            (true, _) => "connector_reauth_alerted",
            (false, _) => "connector_reauth_alert_undelivered",
        };
        tracing::warn!(account = %account, family = %family, reminder, delivered, stage,
            age_days = (now - since) / 86_400.0,
            push = %match &push { Ok(()) => "sent".to_string(), Err(e) => format!("failed: {e}") },
            email = %email_detail, measured = true, n_considered = 1, verdict,
            "a grant needs the owner's re-approval");
        if delivered {
            record.insert(account.to_string(), json!({"since": since, "last_alert": now, "family": family,
                "alerts": stage}));
            changed = true;
            sent.push(json!({"account": account, "reminder": reminder, "stage": stage}));
        }
    }
    if changed {
        save(home, &record);
    }
    let healed: Vec<&String> = plan.healed.iter().map(|(a, _)| a).collect();
    json!({"measured": true, "n_considered": confirmed.len(), "candidates": candidates.len(), "alerted": sent, "healed": healed})
}

/// What one pass owes the owner, decided from the record alone.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct AlertPlan {
    /// Accounts that were broken and are not any more, with when they broke.
    pub healed: Vec<(String, f64)>,
    /// Accounts owed an alert now, with the stage count to record once sent.
    pub due: Vec<(String, u64)>,
    /// The record changed (a heal, or a newly broken account's clock started).
    pub changed: bool,
}

/// Update `record` for the accounts confirmed broken this pass (account,
/// family) and say who is owed an alert. Healed accounts are forgotten, so a
/// later break alerts again from stage one; a newly broken account starts its
/// clock now, delivered or not. One entry per account: the dedupe.
pub(crate) fn plan_alerts(
    record: &mut serde_json::Map<String, Value>,
    broken: &[(String, String)],
    now: f64,
) -> AlertPlan {
    let mut plan = AlertPlan::default();
    let names: std::collections::BTreeSet<&str> = broken.iter().map(|(a, _)| a.as_str()).collect();
    let gone: Vec<String> = record.keys().filter(|a| !names.contains(a.as_str())).cloned().collect();
    for account in gone {
        let since = record[&account]["since"].as_f64().unwrap_or(now);
        record.remove(&account);
        plan.healed.push((account, since));
        plan.changed = true;
    }
    for (account, family) in broken {
        if plan.due.iter().any(|(a, _)| a == account) {
            continue;
        }
        if !record.contains_key(account) {
            record.insert(account.clone(), json!({"since": now, "family": family, "alerts": 0}));
            plan.changed = true;
        }
        let since = record[account]["since"].as_f64().unwrap_or(now);
        let sent = record[account]["alerts"].as_u64().unwrap_or(0);
        if let Some(stage) = alert_stage_due(now - since, sent) {
            plan.due.push((account.clone(), stage));
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: f64 = 86_400.0;

    /// One pass: plan, then record every due alert as delivered (what
    /// `reauth_alerts` does on a delivered send). Returns the stages sent.
    fn pass(record: &mut serde_json::Map<String, Value>, broken: &[&str], now: f64) -> Vec<(String, u64)> {
        let broken: Vec<(String, String)> = broken.iter().map(|a| (a.to_string(), "google".to_string())).collect();
        let plan = plan_alerts(record, &broken, now);
        for (a, stage) in &plan.due {
            record.get_mut(a).unwrap()["alerts"] = json!(stage);
        }
        plan.due
    }

    #[test]
    fn alert_schedule_first_loss_then_one_three_and_seven_days_then_silence() {
        let mut rec = serde_json::Map::new();
        let t0 = 1_000_000.0;
        assert_eq!(pass(&mut rec, &["a@x.io"], t0), vec![("a@x.io".into(), 1)], "first loss alerts at once");
        // Every five-minute pass of the first day: nothing more.
        for k in 1..288 {
            assert!(pass(&mut rec, &["a@x.io"], t0 + k as f64 * 300.0).is_empty(), "re-alerted at pass {k}");
        }
        assert_eq!(pass(&mut rec, &["a@x.io"], t0 + DAY), vec![("a@x.io".into(), 2)], "day 1");
        assert!(pass(&mut rec, &["a@x.io"], t0 + 2.0 * DAY).is_empty(), "no day-2 alert");
        assert_eq!(pass(&mut rec, &["a@x.io"], t0 + 3.0 * DAY), vec![("a@x.io".into(), 3)], "day 3");
        assert!(pass(&mut rec, &["a@x.io"], t0 + 6.9 * DAY).is_empty());
        assert_eq!(pass(&mut rec, &["a@x.io"], t0 + 7.0 * DAY), vec![("a@x.io".into(), 4)], "day 7");
        for d in [8.0, 14.0, 30.0, 365.0] {
            assert!(pass(&mut rec, &["a@x.io"], t0 + d * DAY).is_empty(), "alerted again at day {d}");
        }
    }

    #[test]
    fn alert_schedule_dedupes_per_account_and_skips_missed_stages() {
        let mut rec = serde_json::Map::new();
        let due = pass(&mut rec, &["a@x.io", "a@x.io", "b@x.io"], 0.0);
        assert_eq!(due, vec![("a@x.io".into(), 1), ("b@x.io".into(), 1)], "one alert per account");
        // Server down from day 0 to day 4: one alert, recorded as stage 3.
        assert_eq!(pass(&mut rec, &["a@x.io"], 4.0 * DAY), vec![("a@x.io".into(), 3)]);
        assert!(pass(&mut rec, &["a@x.io"], 4.1 * DAY).is_empty());
        // An account already alerted the old daily way (32 times) is not re-alerted.
        let mut old = serde_json::Map::new();
        old.insert("h@amux.io".into(), json!({"since": 0.0, "alerts": 32, "family": "google"}));
        assert!(pass(&mut old, &["h@amux.io"], 31.0 * DAY).is_empty());
    }

    #[test]
    fn alert_schedule_recovery_clears_so_a_new_loss_alerts_again() {
        let mut rec = serde_json::Map::new();
        pass(&mut rec, &["a@x.io"], 0.0);
        pass(&mut rec, &["a@x.io"], DAY);
        let plan = plan_alerts(&mut rec, &[], 2.0 * DAY);
        assert_eq!(plan.healed, vec![("a@x.io".to_string(), 0.0)]);
        assert!(plan.changed && rec.is_empty());
        assert_eq!(pass(&mut rec, &["a@x.io"], 5.0 * DAY), vec![("a@x.io".into(), 1)], "a new loss is a new first alert");
        assert_eq!(rec["a@x.io"]["since"], json!(5.0 * DAY), "the clock restarts at the new loss");
    }

    #[test]
    fn each_alert_names_every_reminder_still_to_come() {
        assert_eq!(reminder_note(1), " amux reminds you again at 1, 3 and 7 days broken, then stops.");
        assert_eq!(reminder_note(2), " amux reminds you again at 3 and 7 days broken, then stops.");
        assert_eq!(reminder_note(3), " amux reminds you once more at 7 days broken, then stops.");
        assert_eq!(reminder_note(4), "");
    }

    #[test]
    fn alert_stage_due_counts_stages_reached() {
        assert_eq!(alert_stage_due(0.0, 0), Some(1));
        assert_eq!(alert_stage_due(DAY - 1.0, 1), None);
        assert_eq!(alert_stage_due(DAY, 1), Some(2));
        assert_eq!(alert_stage_due(3.0 * DAY, 2), Some(3));
        assert_eq!(alert_stage_due(7.0 * DAY, 3), Some(4));
        assert_eq!(alert_stage_due(100.0 * DAY, 4), None);
    }

    #[test]
    fn the_reconnect_link_names_the_family_and_account() {
        let e = json!({"account": "a@gmail.com", "reconnect": "POST /api/connectors/google/auth?account=a@gmail.com → open authorize_url"});
        assert_eq!(reconnect_family(&e), "google");
        assert_eq!(reconnect_hash("google", "a+b@gmail.com"), "/#reconnect=google:a%2Bb@gmail.com");
        assert_eq!(reconnect_family(&json!({"account": "x"})), "google");
    }

    /// 12-15: the sweep warned that @mixpeekai posted with no token, and that
    /// reached only a log line. It must become an owner alert entry whose link
    /// reconnects Instagram for `mixpeek`; a refresh that failed on an
    /// unreachable provider must not.
    #[test]
    fn social_warnings_become_reauth_entries_with_an_instagram_reconnect() {
        let social = json!({"warn": [
            {"platform": "instagram", "account": "mixpeek",
             "problem": "posted 9 times in the last 30 days (last 2026-12-11) with no stored API token",
             "reconnect": "POST /api/connectors/instagram/auth?account=mixpeek"},
            {"platform": "x", "account": "owner",
             "problem": "refresh failed: refresh endpoint unreachable: timed out",
             "reconnect": "POST /api/connectors/x/auth?account=owner"},
        ]});
        let entries = social_reauth_entries(&social);
        assert_eq!(entries.len(), 1, "{entries:?}");
        let e = &entries[0];
        assert_eq!(e["account"], "instagram:mixpeek");
        assert_eq!(reconnect_family(e), "instagram");
        assert_eq!(reconnect_hash(&reconnect_family(e), e["reconnect_account"].as_str().unwrap()), "/#reconnect=instagram:mixpeek");
        assert_eq!(provider_label("instagram"), "Instagram");
        assert!(social_reauth_entries(&json!({})).is_empty());
    }
}
