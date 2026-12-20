//! Urgent owner alert + its channel config (Python amux-server.py:65560-65618,
//! `_send_urgent_alert` ~:7872, `urgent_alert_decision` ~:7821).
//!
//! Routes (nested at /api/alert):
//! - GET/PATCH /api/alert/config — channel toggles + phone, stored where
//!   Python stores them: the `AMUX_OWNER_PHONE` / `AMUX_URGENT_PUSH` /
//!   `AMUX_URGENT_SMS` keys in `~/.amux/server.env` (Python `_env_set`).
//!   NOT the prefs table: both servers share `~/.amux` during coexistence,
//!   and the Python sender reads exactly these env keys — a prefs-table copy
//!   would be a second spelling of the same fact that immediately diverges.
//! - POST /api/alert/owner — the fire alarm: push (crate::push, live
//!   `push_subscriptions` table) + iMessage/SMS (Twilio when configured,
//!   else the EXACT osascript argv Python uses). Response contract per
//!   CLAUDE.md: `{"channels": {"push": ..., "sms": ...}}` plus
//!   ok/message/origin/claimed/provenance_mismatch.
//! - GET /api/alert/owner — the first-hand `owner_alerts` ledger
//!   (AMUX-1795): every attempt recorded with server-verified origin AND
//!   claimed session, so provenance mismatches are caught, not believed.
//!
//! Delivery is behind [`AlertChannels`] so tests mock both senders — a test
//! must NEVER page the owner's phone. The dedupe/storm guard state lives in
//! the router instance (fresh per construction), mirroring Python's
//! in-process dicts; the decision function is a pure port of Python's
//! `urgent_alert_decision` so the 38-page storm (MF-427) replays exactly.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::Digest;

use super::settings::{amux_home, effective_env, set_server_env_key, truthy};
use super::AppState;

// ---------------------------------------------------------------------------
// Channel seam — the ONLY place a real page can leave the process.
// ---------------------------------------------------------------------------

#[async_trait]
pub trait AlertChannels: Send + Sync {
    /// In-app/web push. Ok(()) = dispatched (Python's `channels["push"] =
    /// "sent"` means the broadcast was handed off, not per-device receipts).
    async fn push(&self, state: &AppState, session: &str, message: &str) -> Result<(), String>;
    /// SMS/iMessage. Returns Python's `_send_sms` tuple: (ok, detail) where
    /// detail is "twilio"/"imessage" on success or the failure text.
    async fn sms(&self, phone: &str, text: &str) -> (bool, String);
    /// Email, via the connected Gmail account (AMUX-3203). This is the channel
    /// that reaches the owner with NO manual setup: push needs him to subscribe
    /// and sms needs his phone, but a connected Gmail account already exists and
    /// its own inbox is a destination. `(ok, detail)`, detail names the account.
    async fn email(&self, to: &str, subject: &str, body: &str) -> (bool, String);
    /// Low-priority owner FYI (AMUX-5270): an escalation a standing approval
    /// answered. Deliberately NOT one of the three fire-alarm channels above.
    /// Default is a no-op so a test double can never reach a device by
    /// forgetting to override it; `RealChannels` sends a plain web push.
    async fn fyi(&self, _state: &AppState, _session: &str, _text: &str) {}
}

/// The owner's inbox and whether it was PINNED: `AMUX_OWNER_EMAIL` if set,
/// else the most recently refreshed connected Gmail account (AMUX-3203/3524).
/// Shared by the fire alarm and the non-urgent owner digests (AMUX-5240) so
/// the two can never disagree about where "the owner" reads mail.
pub(crate) fn owner_email_destination(home: &std::path::Path) -> Option<(String, bool)> {
    if let Some(pinned) = effective_env(home, "AMUX_OWNER_EMAIL").filter(|e| !e.trim().is_empty()) {
        return Some((pinned, true));
    }
    crate::integrations::email::connected_accounts_by_freshness_in(home)
        .into_iter()
        .next()
        .map(|a| (a, false))
}

/// Production channels: web push via crate::push, SMS via Twilio-or-osascript.
pub struct RealChannels;

#[async_trait]
impl AlertChannels for RealChannels {
    async fn push(&self, state: &AppState, session: &str, message: &str) -> Result<(), String> {
        // Python `_push_alert("urgent", session or "amux", msg)`: title is
        // the session, first body line is the human label for the type.
        let title = if session.is_empty() { "amux" } else { session };
        let results = crate::push::send_all(
            state,
            title,
            &format!("URGENT\n{message}"),
            session,
            "urgent",
            "/",
        )
        .await;
        push_delivery_verdict(&results)
    }

    async fn sms(&self, phone: &str, text: &str) -> (bool, String) {
        send_sms(phone, text).await
    }

    async fn fyi(&self, state: &AppState, session: &str, text: &str) {
        super::standing_approvals::send_fyi_push(state, session, text).await
    }

    async fn email(&self, to: &str, subject: &str, body: &str) -> (bool, String) {
        let gc = crate::integrations::email::GmailClient::new_default();
        // Try connected accounts NEWEST-TOKEN-FIRST until one actually sends. A
        // stale account whose refresh_token is dead (invalid_grant) must not
        // silently win: during a live cloud outage the fire alarm reached NOBODY
        // because it picked the first-ALPHABETICAL account (personal@example.com,
        // token dead) while owner@mixpeek.com was fresh and sending fine moments
        // later (amux-cloud, 2026-08-16). Trying each in turn means the alarm
        // delivers if ANY connected account can, not just if the first one can.
        let accounts = crate::integrations::email::connected_accounts_by_freshness_in(gc.home());
        if accounts.is_empty() {
            return (false, "no connected Gmail account to send from".into());
        }
        let mut last_err = String::new();
        for from in &accounts {
            match gc
                .compose_send(from, to, subject, body, "", "", "", "", true, &[])
                .await
            {
                Ok(_) => return (true, format!("email via {from}")),
                Err(e) => last_err = format!("email error via {from}: {}", truncate(&e, 80)),
            }
        }
        (
            false,
            if last_err.is_empty() {
                "email send failed".into()
            } else {
                last_err
            },
        )
    }
}

/// The FIRE-ALARM honesty rule, pure over `send_all`'s per-endpoint results so
/// it can be tested without a network or a DB (mixpeek-finances / amux-cloud
/// AC-347). `Ok(())` — a legitimate "sent" — is returned ONLY when an endpoint
/// actually ACCEPTED the push (2xx). Everything else is a truthful error:
///
///   * broadcast couldn't be attempted (vapid/db) — the synthetic (host="",
///     status 0) row;
///   * ZERO subscriptions (AMUX-2938) — `send_all` returns an empty vec, which
///     the old code let fall through to "sent" while reaching nobody (measured
///     2026-08-11: 0 rows in `push_subscriptions`, alert answered {"push":"sent"});
///   * subscriptions EXIST but every endpoint rejected (410 Gone / expired) —
///     the gap AMUX-2938 left and MF-582 does NOT close: registering a sub does
///     not help once it lapses, and the old rule ("per-endpoint rejections count
///     as dispatched") reported "sent" for a page nobody received.
///
/// "sent" must mean an endpoint took it, never the send call's self-description.
pub(crate) fn push_delivery_verdict(results: &[Value]) -> Result<(), String> {
    if results.len() == 1 {
        let r = &results[0];
        if r.get("host").and_then(Value::as_str) == Some("")
            && r.get("status").and_then(Value::as_u64) == Some(0)
        {
            let detail = r
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or("push failed");
            if detail.starts_with("vapid:") || detail.starts_with("db") {
                return Err(detail.to_string());
            }
        }
    }
    if results.is_empty() {
        return Err("no push subscriptions — nobody is registered to receive it".into());
    }
    // A push held back because that device has amux in front reached the owner
    // in the app (push/mod.rs presence), so it is not a delivery failure.
    let delivered = results.iter().any(|r| {
        matches!(r.get("status").and_then(Value::as_u64), Some(s) if (200..300).contains(&s))
            || r.get("skipped").and_then(Value::as_str) == Some("foreground")
    });
    if !delivered {
        return Err(format!(
            "push not delivered — {} subscription(s), 0 accepted (all rejected/expired)",
            results.len()
        ));
    }
    Ok(())
}

/// Python `_send_sms`: Twilio when TWILIO_* is configured, else macOS
/// Messages via osascript — argv ported EXACTLY (`buddy ph of s` is the form
/// that delivers; `participant ph of svc` compiles and hangs), guarded by
/// the same 12s timeout so a TCC permission wall cannot hang the server.
async fn send_sms(phone: &str, text: &str) -> (bool, String) {
    if phone.is_empty() {
        return (false, "no phone configured".into());
    }
    let home = amux_home();
    let sid = effective_env(&home, "TWILIO_ACCOUNT_SID").unwrap_or_default();
    let tok = effective_env(&home, "TWILIO_AUTH_TOKEN").unwrap_or_default();
    let frm = effective_env(&home, "TWILIO_FROM").unwrap_or_default();
    if !sid.is_empty() && !tok.is_empty() && !frm.is_empty() {
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return (
                    false,
                    format!("twilio error: {}", truncate(&e.to_string(), 120)),
                )
            }
        };
        let url = format!("https://api.twilio.com/2010-04-01/Accounts/{sid}/Messages.json");
        let res = client
            .post(&url)
            .basic_auth(&sid, Some(&tok))
            .form(&[("From", frm.as_str()), ("To", phone), ("Body", text)])
            .send()
            .await;
        return match res {
            Ok(r) if r.status().is_success() => (true, "twilio".into()),
            Ok(r) => (
                false,
                format!(
                    "twilio error: {}",
                    truncate(&format!("HTTP {}", r.status()), 120)
                ),
            ),
            Err(e) => (
                false,
                format!("twilio error: {}", truncate(&e.to_string(), 120)),
            ),
        };
    }
    // Circuit breaker on the TCC wall (AMUX-3492). With the Automation
    // permission missing, the osascript below hangs to the full 12s timeout —
    // and it did so INLINE on every owner alert, three pages in three days at
    // a near-identical 12.6-12.7s. A wall that just ate 12s will eat the next
    // 12s too, so after a timeout the channel is skipped (saying so in the
    // channels map, never silently — AMUX-2938) until the cooldown passes,
    // then probed again so a granted permission resumes within one window.
    // Fast errors are NOT breakered: they cost nothing and carry their own
    // diagnosis.
    //
    // The wall stamp PERSISTS across restarts (AMUX-3500 corrected AMUX-3492's
    // own judgment here). The first cut kept it in-process, reasoning "a
    // restart re-probing once is the behavior you want" — which assumed
    // restarts are rare. On this machine the auto-builder restarts the server
    // on every landed commit (~6x on the day this shipped), so with sparse
    // alerts virtually EVERY page was a fresh process paying the 12s probe:
    // the breaker was measurably inert (12,674ms at 11:28 pre-fix, 12,526ms
    // at 14:11 post-fix, each the first alert on its process). The wall is
    // per-MACHINE state — a TCC permission — so the stamp is a file under
    // AMUX_HOME (mtime = wall time), machine-scoped like the thing it
    // records. The atomic stays as the in-process fast path.
    let wall_ts = IMSG_WALL_TS
        .load(std::sync::atomic::Ordering::Relaxed)
        .max(imessage_wall_stamp_ts(&home));
    if let Some(skip) = imessage_breaker_verdict(wall_ts, now_f64() as u64, imessage_retry_s(&home))
    {
        return (false, skip);
    }
    let run = tokio::process::Command::new("osascript")
        .args([
            "-e",
            "on run {msg, ph}",
            "-e",
            "tell application \"Messages\"",
            "-e",
            "set s to first service whose service type = iMessage",
            "-e",
            "set b to buddy ph of s",
            "-e",
            "send msg to b",
            "-e",
            "end tell",
            "-e",
            "end run",
            "--",
        ])
        .arg(text)
        .arg(phone)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(12), run).await {
        Err(_) => {
            IMSG_WALL_TS.store(now_f64() as u64, std::sync::atomic::Ordering::Relaxed);
            stamp_imessage_wall(&home);
            // TWO-FIXES: the 12s burn used to leave no log line of its own —
            // only the channel string in the ledger, invisible unless every
            // channel failed. The wall is now greppable where sweeps look.
            // AF-553. This used to say the permission "is missing" and tell the
            // operator to grant it. Both halves were wrong in a way that cost
            // 17 days: MI-4933 has recorded "missing Automation permission for
            // Messages" since 2026-08-21, nobody could find the control to
            // grant, and the diagnosis was doubted rather than the advice.
            //
            // THE REAL MECHANISM, verified 2026-09-07 by walking ppid from a
            // live session: an osascript run inside a fleet lane is attributed
            // by TCC to the process that owns the AppleEvent, and that is the
            // tmux SERVER, not iTerm —
            //     bash -> claude -> bash -> tmux(ppid 1, launchd)
            // tmux is not in the Automation allowlist and cannot be added by
            // hand, and because the server is DETACHED the consent prompt has
            // no session to draw in. So this is NOT a denial (-1743). It is a
            // HANG to the timeout (-1712), which is why the breaker above sees
            // 12.6-12.7s every time rather than a fast error.
            //
            // A remedy that only works in a case you are not in reads as an
            // answer and is worse than none (ethos rule 3). The TWILIO_* half
            // was always actionable; the grant half never was, and the two sat
            // in one sentence looking identical.
            tracing::warn!(
                error_code = "-1712",
                failure = "applescript_timeout_not_denial",
                "[urgent-alert] imessage hit the 12s TCC wall — the AppleEvent is attributed \
                 to the launchd-rooted tmux server, which cannot be granted Automation \
                 permission headlessly (AF-553); channel breakered for {}s \
                 (AMUX_IMESSAGE_RETRY_S)",
                imessage_retry_s(&home)
            );
            (false, imessage_wall_reason().into())
        }
        Ok(Err(e)) => (
            false,
            format!("imessage error: {}", truncate(&e.to_string(), 100)),
        ),
        Ok(Ok(out)) if out.status.success() => {
            IMSG_WALL_TS.store(0, std::sync::atomic::Ordering::Relaxed);
            clear_imessage_wall(&home);
            (true, "imessage".into())
        }
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            (
                false,
                format!("imessage error: {}", truncate(stderr.trim(), 100)),
            )
        }
    }
}

/// What the operator is told when the iMessage channel hits the TCC wall.
///
/// A FUNCTION, not an inline literal, so the test can assert on the shipped
/// bytes rather than on a copy of them. A control built from the same string
/// the code is built from cannot fail.
pub(crate) fn imessage_wall_reason() -> &'static str {
    "imessage timed out (-1712, a HANG not a denial): the AppleEvent is attributed to the \
     launchd-rooted tmux server, which has no Automation entry to grant and no session to \
     prompt in. Two things that DO work: set TWILIO_* creds, or have the owner trigger a send \
     while he is at the Mac so the consent prompt can surface (AF-553)"
}

/// The wall stamp's file: mtime = when the 12s TCC timeout last fired.
/// Machine-scoped on purpose (see the breaker comment above).
fn imessage_wall_stamp_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join("imessage-wall.stamp")
}

/// Epoch seconds of the persisted wall, 0 when none (or unreadable — an
/// absent stamp means probe, which fails toward one 12s wait, never toward
/// a silently skipped channel).
fn imessage_wall_stamp_ts(home: &std::path::Path) -> u64 {
    std::fs::metadata(imessage_wall_stamp_path(home))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn stamp_imessage_wall(home: &std::path::Path) {
    let _ = std::fs::write(
        imessage_wall_stamp_path(home),
        b"mtime of this file = last 12s iMessage TCC-wall timeout (AMUX-3500)\n",
    );
}

fn clear_imessage_wall(home: &std::path::Path) {
    let _ = std::fs::remove_file(imessage_wall_stamp_path(home));
}

/// Epoch seconds of the last 12s-timeout failure; 0 = closed (send normally).
static IMSG_WALL_TS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn imessage_retry_s(home: &std::path::Path) -> u64 {
    effective_env(home, "AMUX_IMESSAGE_RETRY_S")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(900)
}

/// Pure breaker decision, split out so the skip/probe boundary is testable
/// without a Messages.app or a 12s wait. Some(reason) = skip the send.
fn imessage_breaker_verdict(last_wall_ts: u64, now_s: u64, retry_s: u64) -> Option<String> {
    if last_wall_ts == 0 {
        return None;
    }
    let elapsed = now_s.saturating_sub(last_wall_ts);
    if elapsed >= retry_s {
        return None; // cooldown over — probe the channel again
    }
    Some(format!(
        "imessage skipped — hit the 12s Automation-permission wall {elapsed}s ago \
         (AMUX-3492); next probe in {}s. Grant Automation permission for Messages \
         or set TWILIO_* creds",
        retry_s - elapsed
    ))
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ---------------------------------------------------------------------------
// Dedupe + storm guard (pure port of Python's urgent_alert_decision)
// ---------------------------------------------------------------------------

/// Python `URGENT_STORM_THRESHOLD` / `_WINDOW` / `_MUTE`.
const STORM_THRESHOLD: usize = 2;
const STORM_WINDOW: f64 = 1800.0;
const STORM_MUTE: f64 = 1800.0;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum AlertAction {
    Send,
    Dedupe,
    StormNotice,
    Muted,
}

/// Pure decision for one alert attempt — no I/O, no clock, so the 38-row
/// storm (MF-427) can be replayed exactly. Returns
/// (action, new_hist, new_mute_until). `dedupe_last` of None/0.0 means NEVER
/// SENT (Python's explicit fix for the "sent at epoch 0" conflation).
pub(crate) fn urgent_alert_decision(
    now: f64,
    hist: &[f64],
    mute_until: f64,
    dedupe_last: Option<f64>,
) -> (AlertAction, Vec<f64>, f64) {
    if let Some(last) = dedupe_last {
        if last != 0.0 && now - last < 60.0 {
            return (AlertAction::Dedupe, hist.to_vec(), mute_until);
        }
    }
    if mute_until != 0.0 && now < mute_until {
        // Still storming: extend rather than count down toward a resume.
        return (AlertAction::Muted, hist.to_vec(), now + STORM_MUTE);
    }
    let mut recent: Vec<f64> = hist
        .iter()
        .copied()
        .filter(|t| now - t < STORM_WINDOW)
        .collect();
    recent.push(now);
    if recent.len() >= STORM_THRESHOLD {
        return (AlertAction::StormNotice, recent, now + STORM_MUTE);
    }
    (AlertAction::Send, recent, 0.0)
}

/// Rebuild guard state for one key from the `owner_alerts` LEDGER.
///
/// The in-memory maps below are the Python port's shape, and on this server
/// they are fiction: `AlertGuard::default()` is constructed in `routes()`, and
/// the process re-execs every time the auto-builder adopts a commit — many
/// times an hour on a shared checkout. So the storm guard forgot everything
/// constantly and every alert arrived as a first alert.
///
/// MEASURED (MF-427, 2026-08-11): 81 rows in owner_alerts, **0 with deduped=1**
/// — the guard had never suppressed anything, ever. The reported storm was 38
/// identical `--help` alerts over 186 minutes at a ~302s cadence;
/// STORM_THRESHOLD=2 over an 1800s window would have muted it after the second,
/// had the state survived.
///
/// The durable history was already written on every attempt — including
/// suppressed ones, deliberately, so suppression never hides evidence. Nothing
/// read it back. This reads it back.
fn guard_state_from_ledger(
    conn: &rusqlite::Connection,
    session: &str,
    msg: &str,
) -> (Vec<f64>, Option<f64>) {
    let Ok(mut stmt) = conn.prepare(
        "SELECT ts FROM owner_alerts WHERE (CASE WHEN COALESCE(origin,'')<>'' THEN origin ELSE claimed END)=?1 AND message=?2 ORDER BY ts DESC LIMIT 64",
    ) else {
        return (vec![], None);
    };
    let ts: Vec<f64> = stmt
        .query_map(rusqlite::params![session, msg], |r| r.get::<_, f64>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let last = ts.first().copied();
    let mut hist = ts;
    hist.reverse(); // oldest-first, for the storm window filter
    (hist, last)
}

/// The same alert, reworded only by numbers or a re-notify clause. 2026-10-07
/// (owner: "look at all the alerts amux has sent ... if not necessary fix"):
/// the MVS restore canary paged hourly with "5 missing ... (checked 140)",
/// then "4 missing ...", and the homepage canary re-paged every 61 min with
/// "RE-NOTIFY: same condition, still unresolved after 61 min". Each differed
/// from the last only in digits or that clause, so the exact-message guard
/// never matched and every one reached the owner.
pub(crate) fn alert_shape(msg: &str) -> String {
    let mut lower = msg.to_lowercase();
    // Drop the re-notify sentence itself, keeping what follows it.
    if let Some(i) = lower.find("re-notify") {
        let end = lower[i..].find('.').map(|j| i + j + 1).unwrap_or(lower.len());
        lower.replace_range(i..end, "");
    }
    lower.chars().filter(|c| !c.is_ascii_digit()).collect::<String>()
        .split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How long the same alert from the same sender stays quiet after it was sent
/// (AMUX_ALERT_REPEAT_S, default 4 h). It is still recorded every time.
fn alert_repeat_s() -> f64 {
    std::env::var("AMUX_ALERT_REPEAT_S").ok().and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| *v >= 0.0).unwrap_or(4.0 * 3600.0)
}

/// When the same-shaped alert from `session` was last SENT within `window_s`.
fn repeat_sent_within(conn: &rusqlite::Connection, session: &str, msg: &str, now: f64, window_s: f64) -> Option<f64> {
    if window_s <= 0.0 {
        return None;
    }
    let shape = alert_shape(msg);
    let mut stmt = conn.prepare(
        "SELECT ts, message FROM owner_alerts WHERE (CASE WHEN COALESCE(origin,'')<>'' THEN origin ELSE claimed END)=?1 AND COALESCE(deduped,0)=0 AND ts >= ?2 ORDER BY ts DESC LIMIT 200",
    ).ok()?;
    let rows: Vec<(f64, String)> = stmt
        .query_map(rusqlite::params![session, now - window_s], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, String>(1)?)))
        .ok()?
        .flatten()
        .collect();
    rows.into_iter().find(|(_, m)| alert_shape(m) == shape).map(|(t, _)| t)
}

/// Per-router guard state (Python's `_urgent_alert_last` / `_hist` / `_mute`
/// module dicts). Keyed by sha256(claimed_session + "|" + msg)[..16].
#[derive(Default)]
pub struct AlertGuard {
    last: HashMap<String, f64>,
    hist: HashMap<String, Vec<f64>>,
    mute: HashMap<String, f64>,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn routes() -> Router<AppState> {
    routes_with(Arc::new(RealChannels))
}

pub fn routes_with(channels: Arc<dyn AlertChannels>) -> Router<AppState> {
    Router::new()
        .route(
            "/config",
            axum::routing::get(get_config).patch(patch_config),
        )
        .route(
            "/owner",
            axum::routing::post(post_owner).get(get_owner_ledger),
        )
        .layer(Extension(channels))
        .layer(Extension(Arc::new(Mutex::new(AlertGuard::default()))))
}

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// True when `origin` names a worker this server has never registered, on a
/// server that registers workers at all.
pub(crate) fn unknown_origin(origin: &str) -> bool {
    if origin.is_empty() {
        return false;
    }
    // One resolver for both questions (land review): the sessions directory is
    // the parent of the worker's own registration file.
    let reg = super::session_verbs::env_path(origin);
    reg.parent().is_some_and(|d| d.is_dir()) && !reg.exists()
}

/// Python `_hdr_worker`: X-Amux-Worker canonical, X-Amux-Session accepted.
/// The urgent-alert handler truncates it to 64 chars.
pub(crate) fn hdr_worker(headers: &HeaderMap) -> String {
    for name in ["x-amux-worker", "x-amux-session"] {
        if let Some(v) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
        {
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    String::new()
}

// ---- /api/alert/config -----------------------------------------------------

/// The send path's own SMS gate, shared with `/api/alert/config` so the view
/// and the send cannot disagree. Found by amux-frustrations verifying AC-362:
/// config reported `"sms": true` in exactly the state where a real send
/// reports "no phone configured (AMUX_OWNER_PHONE is empty)" — the flag is a
/// real fact (the toggle), but a reader checking it believed a send would
/// text. Returns (deliverable, blocked_reason); the reason strings are the
/// send path's own, verbatim, so the two surfaces stay in string parity.
fn sms_gate(home: &std::path::Path) -> (bool, Option<&'static str>) {
    if effective_env(home, "AMUX_URGENT_SMS").unwrap_or_else(|| "1".into()) == "0" {
        return (false, Some("disabled (AMUX_URGENT_SMS=0)"));
    }
    if effective_env(home, "AMUX_OWNER_PHONE")
        .unwrap_or_default()
        .is_empty()
    {
        return (
            false,
            Some("no phone configured (AMUX_OWNER_PHONE is empty)"),
        );
    }
    (true, None)
}

async fn get_config(headers: HeaderMap) -> Response {
    let home = amux_home();
    let (sms_deliverable, sms_blocked) = sms_gate(&home);
    // The owner's phone number is the owner's to read; anyone else sees whether
    // one is set.
    let phone = effective_env(&home, "AMUX_OWNER_PHONE").unwrap_or_default();
    let phone = if crate::api::standing_approvals::is_owner_request(&headers) || phone.is_empty() {
        phone
    } else {
        "(set)".to_string()
    };
    Json(json!({
        "phone": phone,
        "push": effective_env(&home, "AMUX_URGENT_PUSH").unwrap_or_else(|| "1".into()) != "0",
        // `sms` stays the raw TOGGLE (existing consumers render it as the
        // setting); deliverability is its own field because they genuinely
        // differ — a toggle can be on with no phone to text.
        "sms": effective_env(&home, "AMUX_URGENT_SMS").unwrap_or_else(|| "1".into()) != "0",
        "sms_deliverable": sms_deliverable,
        "sms_blocked_reason": sms_blocked,
        "sms_provider": if effective_env(&home, "TWILIO_ACCOUNT_SID").is_some() { "twilio" } else { "imessage" },
    }))
    .into_response()
}

async fn patch_config(headers: HeaderMap, body: Option<Json<Value>>) -> Response {
    // Where the owner's urgent pages go, and whether they go at all, is the
    // owner's setting: a worker that could change it could text any number
    // through the owner's account or silence the alarms.
    if !crate::api::standing_approvals::is_owner_request(&headers) {
        return err(
            StatusCode::FORBIDDEN,
            json!({ "error": "owner_only: only the owner changes where urgent alerts go", "code": "owner_only" }),
        );
    }
    let body = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let home = amux_home();
    // Python: each key applied only when PRESENT in the body (`"phone" in body`).
    if let Some(v) = body.get("phone") {
        let phone = v.as_str().unwrap_or("").trim().to_string();
        if !phone.is_empty() && !valid_phone(&phone) {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": "phone must be +<country code><number>, 8 to 15 digits", "code": "bad_phone" }),
            );
        }
        if let Err(e) = set_server_env_key(&home, "AMUX_OWNER_PHONE", &phone) {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
    }
    for (key, env_key) in [("push", "AMUX_URGENT_PUSH"), ("sms", "AMUX_URGENT_SMS")] {
        if let Some(v) = body.get(key) {
            let val = if truthy(v) { "1" } else { "0" };
            if let Err(e) = set_server_env_key(&home, env_key, val) {
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }),
                );
            }
        }
    }
    Json(json!({ "ok": true })).into_response()
}

/// An E.164 number: a plus and 8 to 15 digits.
fn valid_phone(p: &str) -> bool {
    p.strip_prefix('+')
        .is_some_and(|d| (8..=15).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()))
}

// ---- POST /api/alert/owner --------------------------------------------------

/// Python repr() of a short message string, for the junk-refusal error text.
fn py_repr(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

use crate::config::now_f64;

/// Best-effort ledger append (Python `_record_owner_alert`): never let a
/// ledger-write failure block the alarm itself.
async fn record_owner_alert(
    state: &AppState,
    origin: &str,
    claimed: &str,
    message: &str,
    reason: &str,
    channels: &Map<String, Value>,
    deduped: bool,
) {
    let (origin, claimed, message, reason) = (
        origin.to_string(),
        claimed.to_string(),
        message.to_string(),
        reason.to_string(),
    );
    let channels_json = serde_json::to_string(channels).unwrap_or_else(|_| "{}".into());
    let ts = now_f64() as i64;
    let res = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO owner_alerts (ts, origin, claimed, message, reason, channels, deduped)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    ts,
                    origin,
                    claimed,
                    message,
                    reason,
                    channels_json,
                    deduped as i64
                ],
            )?;
            Ok(crate::db::WriteOutcome {
                applied: true,
                events: vec![],
            })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!("[urgent-alert] LEDGER WRITE FAILED: {e}");
    }
}

async fn post_owner(
    State(state): State<AppState>,
    Extension(channels): Extension<Arc<dyn AlertChannels>>,
    Extension(guard): Extension<Arc<Mutex<AlertGuard>>>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let message = body.get("message").and_then(Value::as_str).unwrap_or("");
    // Claimed origin is the body's self-report; the verified origin is the
    // header identity — the ledger records BOTH (AMUX-1795).
    let session = body
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let origin = truncate(&hdr_worker(&headers), 64);
    // `session` goes into the email subject and the text the owner reads, and
    // `reason` into the page body. A line break in either could add headers to
    // the email or forge log lines, and a claimed name that is not a worker
    // name is not a lane at all.
    if (!session.is_empty() && !crate::api::session_verbs::valid_session_name(&session))
        || session.chars().any(char::is_control)
        || reason.chars().any(|c| c.is_control() && c != '\n')
    {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "session must be a worker name and reason may not hold control characters", "code": "bad_alert_fields", "sent": false }),
        );
    }
    // Dedupe and the repeat check key on who sent the page. A verified origin
    // is that; the body's claim is only used when there is none, so a worker
    // cannot silence another lane's page by sending one under its name.
    let dedupe_who = if origin.is_empty() { session.clone() } else { origin.clone() };

    // Junk-message rejection (the 38-SMS night): flags and empty strings are
    // never legitimate pages; refuse loudly instead of texting the owner.
    let m = message.trim();
    if m.is_empty()
        || m.starts_with('-')
        || ["help", "usage", "test"].contains(&m.to_lowercase().as_str())
    {
        let who = if !origin.is_empty() {
            origin.as_str()
        } else if !session.is_empty() {
            session.as_str()
        } else {
            "unknown"
        };
        tracing::warn!(
            "[alert] REFUSED junk owner-alert message {} from {who} — flags/empty are never pages",
            py_repr(m),
        );
        return Json(json!({
            "error": format!("refused: {} is not an alert message", py_repr(m)),
            "sent": false,
        }))
        .into_response();
    }

    let dry_run = body
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut msg = m.to_string();
    if !reason.is_empty() {
        msg = format!("{msg}\n({reason})");
    }
    let mismatch = !origin.is_empty() && !session.is_empty() && origin != session;
    if mismatch {
        tracing::warn!(
            "[urgent-alert] PROVENANCE MISMATCH: verified origin={origin:?} but claimed session={session:?} — recording both"
        );
    }
    // A page from a worker this server has never registered is not a page.
    // Test harnesses run the CLI with made-up worker names under a temporary
    // HOME, the CLI falls back to localhost:8824, and they paged the owner by
    // email and iMessage: about 100 of the last 500 pages came from "three",
    // "four-skew" and "w" (land remote-lease tests), found 2026-11-17 while
    // checking that urgent pages reach his phone. A home with no sessions
    // directory at all (a fresh test home) cannot judge, so it is not checked.
    if unknown_origin(&origin) {
        tracing::warn!(origin = %origin, claimed = %session, measured = true, n_considered = 1,
            verdict = "owner_alert_unknown_origin",
            "[urgent-alert] REFUSED: the calling worker is not registered on this server (a test's or another home's); nobody was paged");
        return Json(json!({
            "error": format!("refused: {origin} is not a worker on this server, so nobody was paged (a test, or a worker from another home)"),
            "sent": false, "origin": origin, "claimed": session,
        }))
        .into_response();
    }

    // STANDING APPROVALS (AMUX-5270), before the dedupe guard and before any
    // channel. On 2026-09-27 two escalations paged the owner for things he had
    // already approved: a canary's paid lifecycle probe (approved the day
    // before as gs-4 decision #7, visible only in gs-4's terminal) and a WAL
    // reconciliation with both lineages preserved. "this shouldn't need my
    // input". A covered ask is answered here: the lane gets the approval id and
    // its limits (response + steer), the use is recorded, the owner gets a
    // low-priority FYI, and nobody is paged.
    //
    // NOT written to `owner_alerts`: that ledger seeds the dedupe/storm guard,
    // so a covered row would suppress the next real page of the same text
    // (for example the one that fires when the per-day cap is spent). The
    // uses table is the record for these.
    let sa_session = if !origin.is_empty() {
        origin.clone()
    } else {
        session.clone()
    };
    let mut sa_note: Option<Value> = None;
    if let Some(v) = super::standing_approvals::evaluate(
        &state,
        "alert",
        &sa_session,
        &msg,
        None,
        "",
        !dry_run,
    )
    .await
    {
        let now_i = now_f64() as i64;
        if v.applied().is_some() {
            if dry_run {
                return Json(json!({
                    "ok": true, "dry_run": true,
                    "would": "auto-answer from a standing approval; the owner would NOT be paged",
                    "standing_approval": v.to_json(now_i),
                    "message": msg, "origin": origin, "claimed": session,
                    "note": "no channel was contacted and no use was recorded",
                }))
                .into_response();
            }
            let instruction = v.instruction();
            let mut steer = "not attempted (no caller identity)".to_string();
            if !sa_session.is_empty() {
                steer = match super::session_verbs::steer_enqueue(
                    &state,
                    &sa_session,
                    &format!("[standing approval] {instruction}"),
                    "standing-approval",
                    "",
                )
                .await
                {
                    Ok(id) => format!("queued {id}"),
                    Err(e) => {
                        tracing::warn!(
                            verdict = "standing_approval_steer_refused",
                            session = %sa_session,
                            error = %e,
                            "could not steer the covered lane; it still has the response body"
                        );
                        format!("refused: {e}")
                    }
                };
            }
            if let Some(t) = super::standing_approvals::fyi_text(&v, &sa_session, "alert", &msg) {
                channels.fyi(&state, &sa_session, &t).await;
            }
            return Json(json!({
                // `delivered_any` stays false because nobody WAS paged; the CLI
                // reads `standing_approval.applied` before it, so this is not
                // reported as a failed alarm.
                "ok": true, "paged": false, "delivered": 0, "delivered_any": false,
                "channels": {}, "standing_approval": v.to_json(now_i), "steer": steer,
                "message": msg, "origin": origin, "claimed": session,
                "provenance_mismatch": mismatch,
            }))
            .into_response();
        }
        sa_note = Some(v.to_json(now_i));
    }

    let key = {
        let mut h = sha2::Sha256::new();
        h.update(format!("{dedupe_who}|{msg}"));
        hex::encode(h.finalize())[..16].to_string()
    };
    let now = now_f64();
    // Seed from the LEDGER when the in-memory guard has nothing for this key —
    // i.e. after every restart, which is most of the time on this server. The
    // in-memory maps stay the hot path; the ledger is what lets the guard
    // survive the auto-builder swapping the binary underneath it.
    let (ledger_hist, ledger_last) = match state.store.read() {
        Ok(conn) => guard_state_from_ledger(&conn, &dedupe_who, &msg),
        Err(_) => (vec![], None),
    };
    // `simulate_history: N` (dry-run only) — synthesise N prior in-window
    // attempts so the send->dedupe->mute TRANSITION can be exercised without
    // writing history or paging anyone.
    //
    // mixpeek-frustrations could verify "a first alert still sends" and "dry-run
    // does not mutate", but NOT the transition, and for a structural reason: a
    // dry run cannot write history, so repeating it can never cross
    // threshold=2. Their words, and they are right — without this the claim
    // "the guard suppresses" stays reasoned-not-measured, which is precisely
    // the state my own 81-rows-zero-deduped finding shows is dangerous.
    let simulate: Option<i64> = body.get("simulate_history").and_then(Value::as_i64);
    let ledger_hist: Vec<f64> = match simulate {
        // Spread them inside the storm window, oldest first, all strictly
        // before `now` — the same shape a real burst leaves behind.
        Some(n) if dry_run && n > 0 => (1..=n.min(64))
            .map(|i| now - (STORM_WINDOW / (n.min(64) as f64 + 1.0)) * (i as f64))
            .rev()
            .collect(),
        _ => ledger_hist,
    };
    let repeat_last = match state.store.read() {
        Ok(conn) => repeat_sent_within(&conn, &dedupe_who, &msg, now, alert_repeat_s()),
        Err(_) => None,
    };
    if let Some(prev) = repeat_last {
        tracing::info!(session = %session, minutes_since = ((now - prev) / 60.0) as i64, measured = true, n_considered = 1,
            verdict = "owner_alert_repeat_suppressed",
            "owner alert suppressed: the same alert from this sender was sent within the repeat window");
    }
    let (action, hist_len) = {
        let mut g = guard.lock().unwrap_or_else(|e| e.into_inner());
        let mem_hist: Vec<f64> = g.hist.get(&key).cloned().unwrap_or_default();
        let hist_in: Vec<f64> = if mem_hist.is_empty() {
            ledger_hist
        } else {
            mem_hist
        };
        let last_in = g.last.get(&key).copied().or(ledger_last);
        let (action, new_hist, new_mute) = urgent_alert_decision(
            now,
            &hist_in,
            g.mute.get(&key).copied().unwrap_or(0.0),
            last_in,
        );
        let hist_len = new_hist.len();
        let action = if repeat_last.is_some() && matches!(action, AlertAction::Send | AlertAction::StormNotice) {
            AlertAction::Dedupe
        } else {
            action
        };
        // A DRY RUN MUST NOT MUTATE THE GUARD. Caught on the first live probe of
        // this very feature: four dry-runs of one message returned send, then
        // dedupe, dedupe, dedupe — because the first had written `last`. That
        // means a dry run could suppress a subsequent REAL alert for 60s, and a
        // rehearsal that quiets the fire alarm is worse than no rehearsal.
        if !dry_run {
            g.hist.insert(key.clone(), new_hist);
            g.mute.insert(key.clone(), new_mute);
            if matches!(action, AlertAction::Send | AlertAction::StormNotice) {
                g.last.insert(key.clone(), now);
            }
        }
        (action, hist_len)
    };

    // DRY RUN (MF-427). Verifying a storm guard used to require FIRING the
    // channel, which reaches the owner's phone by push AND iMessage — and because a
    // storm needs a sustained burst to reproduce, an honest test meant paging
    // him repeatedly. mixpeek-frustrations correctly refused to make that trade
    // and stopped. This runs the identical decision against the identical state
    // and reports the verdict, sending nothing and writing nothing.
    if dry_run {
        return Json(json!({
            "ok": true, "dry_run": true,
            "would": match action {
                AlertAction::Send => "send",
                AlertAction::Dedupe => "suppress (dedupe: the same alert within 60s, or the same alert from this sender within the repeat window)",
                AlertAction::StormNotice => "send ONE storm notice, then mute",
                AlertAction::Muted => "suppress (storm mute active)",
            },
            // NAMED FOR WHAT IT IS. `hist_len` was ambiguous exactly at the
            // boundary the guard turns on: it counts in-window history
            // INCLUDING this hypothetical alert, so a novel message reports 1
            // and a key with one prior row reports 2 — which is threshold, so
            // the SECOND alert is the one that mutes. mixpeek-frustrations
            // caught the ambiguity and inferred the right reading; a field that
            // needs inferring on the deciding boundary is a bad field.
            "would_be_attempt_number": hist_len,
            "prior_attempts_in_window": hist_len.saturating_sub(1),
            "simulated_history": simulate.filter(|_| dry_run),
            "storm_threshold": STORM_THRESHOLD,
            "storm_window_s": STORM_WINDOW,
            "storm_mute_s": STORM_MUTE,
            "key": key,
            "message": msg, "origin": origin, "claimed": session,
            "standing_approval": sa_note,
            "note": "no channel was contacted and no ledger row was written",
        }))
        .into_response();
    }

    match action {
        AlertAction::Dedupe => {
            record_owner_alert(&state, &origin, &session, &msg, &reason, &Map::new(), true).await;
            return Json(json!({
                "ok": true, "deduped": true, "channels": {}, "message": msg,
                "origin": origin, "claimed": session, "provenance_mismatch": mismatch,
            }))
            .into_response();
        }
        AlertAction::Muted => {
            // Recorded, deliberately not delivered — the ledger still shows
            // every attempt, so suppression never hides the evidence.
            record_owner_alert(&state, &origin, &session, &msg, &reason, &Map::new(), true).await;
            tracing::warn!(
                "[urgent-alert] STORM-MUTED key={key} origin={origin:?} msg={:?}",
                truncate(&msg, 80)
            );
            return Json(json!({
                "ok": true, "deduped": true, "storm_muted": true, "channels": {},
                "message": msg, "origin": origin, "claimed": session,
                "provenance_mismatch": mismatch,
            }))
            .into_response();
        }
        AlertAction::StormNotice => {
            // One page saying it is storming, then silence; it carries where
            // to look rather than just repeating the alert.
            msg = format!(
                "STORM: this alert has fired {hist_len}x and is now MUTED for {}m. Original: {msg}\nFull history: GET /api/alert/owner",
                (STORM_MUTE as i64) / 60
            );
        }
        AlertAction::Send => {}
    }

    let home = amux_home();
    let mut out_channels = Map::new();
    // A link that opens the worker that raised the alarm (owner, 2026-10-26:
    // "i need to be able to direct click these and it opens up the worker").
    // The text is read on the phone, where only an https link opens amux, so
    // the SMS carries that; the email adds the Mac app's amux:// link.
    let link = worker_link(&home, &session);
    match &link {
        Ok(url) => tracing::info!(session = %session, url = %url, verdict = "alert_worker_link",
            measured = true, n_considered = 1, "urgent alert carries a link to its worker"),
        Err(why) => tracing::warn!(session = %session, why = %why, verdict = "alert_worker_link_missing",
            measured = true, n_considered = 1, "urgent alert has no link to its worker"),
    }
    // Track ACTUAL delivery, not the per-channel string. The CLI used to infer
    // "sent" from the presence of a channels map and printed "alert sent" + exit
    // 0 even when push reached zero subscriptions AND sms had no phone — a lying
    // fire alarm that swallowed two prod-security escalations (AMUX-3151/GCA-96).
    // The server already knows the truth (push_delivery_verdict Err, sms ok=false);
    // this makes it EXPLICIT in the response so no caller has to guess.
    let mut push_delivered = false;
    let mut sms_delivered = false;
    let mut email_delivered = false;
    if effective_env(&home, "AMUX_URGENT_PUSH").unwrap_or_else(|| "1".into()) != "0" {
        match channels.push(&state, &session, &msg).await {
            Ok(()) => {
                out_channels.insert("push".into(), json!("sent"));
                push_delivered = true;
            }
            Err(e) => {
                out_channels.insert("push".into(), json!(format!("error: {}", truncate(&e, 80))));
            }
        };
    } else {
        // Symmetric with the sms branch below: a channel that was switched off
        // must SAY it was switched off. Omitting the key made "disabled" and
        // "never attempted" identical on the wire (AMUX-2938).
        out_channels.insert("push".into(), json!("disabled (AMUX_URGENT_PUSH=0)"));
    }
    let phone = effective_env(&home, "AMUX_OWNER_PHONE").unwrap_or_default();
    let sms_enabled = effective_env(&home, "AMUX_URGENT_SMS").unwrap_or_else(|| "1".into()) != "0";
    // SAY WHY IT DID NOT TEXT, rather than omitting the key (AMUX-2938). The
    // response used to carry no `sms` field at all when either condition was
    // false, so "disabled on purpose", "no phone configured" and "the send was
    // never attempted" were the same bytes on the wire — and CLAUDE.md
    // documents the contract as {"channels":{"push":...,"sms":...}}, so a
    // caller checking `channels.sms` got None and could not tell.
    //
    // Both are OFF on this machine right now (AMUX_URGENT_SMS=0, and
    // AMUX_OWNER_PHONE present but empty), which is very likely a deliberate
    // response to the 38-SMS night of 2026-08-03 — see cmd_alert in the CLI.
    // Deliberate or not, the alarm must say so out loud.
    // The reason comes from the SAME gate /api/alert/config now reports, so
    // the config view and a real send can never name different truths.
    if let (false, Some(reason)) = sms_gate(&home) {
        out_channels.insert("sms".into(), json!(reason));
    }
    if sms_enabled && !phone.is_empty() {
        // Stamp the originating session so the owner sees WHICH session
        // raised the alarm (the push title already carries it).
        let sms_prefix = if !session.is_empty() {
            format!("amux URGENT [{session}]: ")
        } else {
            "amux URGENT: ".to_string()
        };
        let (ok, detail) = channels
            .sms(&phone, &format!("{sms_prefix}{}{}", msg.replace('\n', " — "),
                link.as_ref().map(|u| format!(" {u}")).unwrap_or_default()))
            .await;
        sms_delivered = ok;
        out_channels.insert(
            "sms".into(),
            json!(if ok {
                detail
            } else {
                format!("failed: {detail}")
            }),
        );
    }
    // EMAIL (AMUX-3203): the channel that reaches the owner with no manual setup.
    // Destination = AMUX_OWNER_EMAIL if set, else the connected account's own
    // inbox (self-send). This is why the fire alarm no longer depends on a push
    // subscription he never made or a phone he cleared after the 38-SMS night.
    let email_enabled =
        effective_env(&home, "AMUX_URGENT_EMAIL").unwrap_or_else(|| "1".into()) != "0";
    let (owner_email, pinned) = match owner_email_destination(&home) {
        Some((to, pinned)) => (Some(to), pinned),
        None => (None, false),
    };
    // SAY WHICH INBOX, AND WHY (AMUX-3524). With AMUX_OWNER_EMAIL unset the
    // destination is "whichever connected account was refreshed most
    // recently" — so the SAME alert class lands in different inboxes over
    // time, and nothing anywhere said so. Measured over 7 days: 9 pages to
    // info@, 5 to a PERSONAL gmail, 1 to owner@, which is most of why the
    // fire alarm felt like noise. The fallback stays (an alarm with no
    // configured address must still reach someone) but it is no longer
    // silent: the channels map carries the destination and the reason, and
    // an unpinned send WARNs where sweeps look.
    let owner_email_pinned = pinned;
    if !email_enabled {
        out_channels.insert("email".into(), json!("disabled (AMUX_URGENT_EMAIL=0)"));
    } else if owner_email.is_none() {
        out_channels.insert(
            "email".into(),
            json!("no AMUX_OWNER_EMAIL and no connected Gmail account"),
        );
    }
    if email_enabled {
        if let Some(to) = owner_email.as_deref() {
            let subject = if session.is_empty() {
                "amux URGENT".to_string()
            } else {
                format!("amux URGENT [{session}]")
            };
            let body = match &link {
                Ok(url) => format!("{msg}\n\nOpen the worker: {url}\n\nIn the Mac app: amux://worker/{session}"),
                Err(_) => msg.clone(),
            };
            let (ok, detail) = channels.email(to, &subject, &body).await;
            email_delivered = ok;
            if !owner_email_pinned {
                tracing::warn!(
                    destination = %to,
                    "[urgent-alert] AMUX_OWNER_EMAIL is unset — paged the most recently \
                     refreshed connected account, so this alert class moves between inboxes. \
                     Pin one address in server.env (AMUX-3524)."
                );
            }
            let how = if owner_email_pinned {
                "AMUX_OWNER_EMAIL"
            } else {
                "UNPINNED: freshest connected account (set AMUX_OWNER_EMAIL)"
            };
            out_channels.insert(
                "email".into(),
                json!(if ok {
                    format!("{detail} -> {to} [{how}]")
                } else {
                    format!("failed: {detail}")
                }),
            );
        }
    }
    record_owner_alert(
        &state,
        &origin,
        &session,
        &msg,
        &reason,
        &out_channels,
        false,
    )
    .await;
    let delivered = (push_delivered as u8 + sms_delivered as u8 + email_delivered as u8) as i64;
    let delivered_any = delivered > 0;
    if delivered_any {
        tracing::info!(
            "[urgent-alert] DELIVERED ({delivered} channel(s)) origin={origin:?} claimed={session:?} reason={reason:?} channels={:?} msg={:?}",
            out_channels,
            truncate(message, 120)
        );
    } else {
        // TWO-FIXES (AMUX-3151/GCA-96): the fire alarm reached NOBODY. This was an
        // info! line — byte-identical to a delivered page in a log sweep — so an
        // escalation nobody received left no distinct trace. A WARN makes
        // "the owner was NOT paged" greppable, which is the entire point of an
        // alarm that must not fail silently. grep "reached ZERO channels".
        tracing::warn!(
            "[urgent-alert] reached ZERO channels — the owner was NOT paged. origin={origin:?} claimed={session:?} reason={reason:?} channels={:?} msg={:?}",
            out_channels,
            truncate(message, 120)
        );
    }
    let mut resp = json!({
        // `ok` = the request was processed; `delivered_any` = a human was actually
        // paged. They differ exactly in the case this fixes, so the CLI keys off
        // delivered_any, never `ok`.
        "ok": true, "channels": out_channels, "message": msg,
        "origin": origin, "claimed": session, "provenance_mismatch": mismatch,
        "delivered": delivered, "delivered_any": delivered_any,
    });
    match &link {
        Ok(url) => resp["worker_link"] = json!(url),
        Err(why) => resp["worker_link_missing"] = json!(why),
    }
    if let Some(n) = sa_note {
        // Why the owner WAS paged when an approval came close (cap spent, or
        // no match): the lane can see it was checked.
        resp["standing_approval"] = n;
    }
    if !delivered_any {
        resp["fallback"] = json!(
            "no channel delivered — the owner was NOT paged; post to the board and say so in your turn output"
        );
    }
    Json(resp).into_response()
}

// ---- GET /api/alert/owner ---------------------------------------------------

#[derive(Deserialize)]
pub struct LedgerQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    limit: String,
}

async fn get_owner_ledger(
    State(state): State<AppState>,
    Query(qp): Query<LedgerQuery>,
) -> Response {
    let q = qp.q.trim().to_lowercase();
    // Python: int() failure falls back to 50, then clamps to 1..=500.
    let limit = qp.limit.parse::<i64>().unwrap_or(50).clamp(1, 500) as usize;
    let fetch = if q.is_empty() { limit } else { limit * 4 };
    let store = state.store.clone();
    #[allow(clippy::type_complexity)] // one owner_alerts row, tuple-shaped
    let rows = tokio::task::spawn_blocking(
        move || -> anyhow::Result<Vec<(i64, i64, String, String, String, String, String, i64)>> {
            let conn = store.read()?;
            let mut stmt = conn.prepare(
                "SELECT id, ts, origin, claimed, message, reason, channels, deduped
             FROM owner_alerts ORDER BY ts DESC LIMIT ?1",
            )?;
            let out = stmt
                .query_map([fetch as i64], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(out)
        },
    )
    .await;
    let rows = match rows {
        Ok(Ok(rows)) => rows,
        Ok(Err(e)) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            )
        }
        Err(e) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            )
        }
    };
    let mut out = Vec::new();
    for (id, ts, origin, claimed, message, reason, channels, deduped) in rows {
        if !q.is_empty()
            && !message.to_lowercase().contains(&q)
            && !reason.to_lowercase().contains(&q)
        {
            continue;
        }
        let ch: Value = serde_json::from_str(&channels).unwrap_or_else(|_| json!({}));
        out.push(json!({
            "id": id, "ts": ts, "origin": origin, "claimed": claimed,
            "message": message, "reason": reason, "channels": ch,
            "deduped": deduped != 0,
            "provenance_mismatch": !origin.is_empty() && !claimed.is_empty() && origin != claimed,
        }));
        if out.len() >= limit {
            break;
        }
    }
    Json(json!({
        "alerts": out, "count": out.len(),
        "query": if q.is_empty() { Value::Null } else { Value::String(q) },
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Tests — channels are ALWAYS mocked; no push, no osascript, no network.
// ---------------------------------------------------------------------------

/// The https link that opens `session` in the dashboard, built from the
/// address the owner reaches this amux at. Err says why there is none.
fn worker_link(home: &std::path::Path, session: &str) -> Result<String, String> {
    if session.is_empty() {
        return Err("no originating worker".into());
    }
    if !session.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.@".contains(&b)) {
        return Err("worker name is not link-safe".into());
    }
    let base = crate::api::static_files::public_links::public_url(home).ok_or_else(|| {
        "this amux's address is unknown: set AMUX_PUBLIC_URL in server.env, or open the dashboard at the address you use".to_string()
    })?;
    Ok(format!("{}/#peek={session}", base.trim_end_matches('/')))
}

#[cfg(test)]
mod tests {

    /// AF-553. The old text said the Automation permission "is missing" and told
    /// the operator to grant it. There is no control to grant: the AppleEvent is
    /// attributed to the launchd-rooted tmux server, which cannot be added to the
    /// allowlist by hand and, being detached, has no session for the consent
    /// prompt to appear in. So the operator tried it, found nothing, and doubted
    /// the diagnosis rather than the advice — MI-4933 carried the wrong cause for
    /// 17 days, and the same sentence is copied into the fleet-wide CLAUDE.md.
    #[test]
    fn the_imessage_wall_names_a_remedy_that_can_actually_be_performed() {
        let msg = imessage_wall_reason();

        // The advice that cannot be followed must be GONE, not softened.
        assert!(
            !msg.contains("grant Automation permission for Messages"),
            "this instructs an action with no control behind it: {msg}"
        );

        // It must say WHICH failure this is. -1712 (hang) and -1743 (denied) call
        // for opposite responses, and reporting the wrong one is the whole bug.
        assert!(
            msg.contains("-1712"),
            "name the code so the claim is checkable: {msg}"
        );
        assert!(
            msg.contains("not a denial"),
            "a timeout read as a denial is what sent everyone at the allowlist: {msg}"
        );

        // And it must name the attribution, or the reader cannot tell why there
        // is no entry to grant.
        assert!(
            msg.contains("tmux"),
            "the attributed process is the mechanism: {msg}"
        );

        // BOTH actionable paths, because the old line's fatal property was that
        // one real remedy and one impossible one sat in it looking identical.
        assert!(msg.contains("TWILIO_"), "the headless path: {msg}");
        assert!(
            msg.contains("at the Mac"),
            "the interactive path, which is the only way the grant is ever captured: {msg}"
        );
    }
    use super::*;

    /// AMUX-3492 — the breaker's whole value is at its three boundaries: a
    /// closed breaker must send (or every alert silently loses a channel), a
    /// fresh wall must skip WITH the reason and retry time (a bare skip is
    /// AMUX-2938's indistinguishable-absence bug), and an expired cooldown
    /// must probe again (or a granted permission never resumes).
    #[test]
    fn imessage_breaker_skips_only_inside_the_cooldown_and_says_why() {
        // Closed (never walled): send.
        assert_eq!(imessage_breaker_verdict(0, 1_000_000, 900), None);
        // Walled 10s ago, 900s cooldown: skip, naming elapsed and remaining.
        let skip = imessage_breaker_verdict(1_000_000, 1_000_010, 900).expect("must skip");
        assert!(skip.contains("10s ago"), "elapsed missing: {skip}");
        assert!(skip.contains("890s"), "retry-remaining missing: {skip}");
        assert!(
            skip.contains("Automation permission"),
            "remedy missing: {skip}"
        );
        // Cooldown exactly over, and past it: probe again.
        assert_eq!(imessage_breaker_verdict(1_000_000, 1_000_900, 900), None);
        assert_eq!(imessage_breaker_verdict(1_000_000, 1_001_000, 900), None);
        // Clock skew (wall ts in the future): treat as fresh, skip — never
        // underflow into a probe storm.
        assert!(imessage_breaker_verdict(1_000_100, 1_000_000, 900).is_some());
    }

    /// AMUX-3500 — the wall stamp must survive a process restart, because the
    /// builder restarts this server on every landed commit and an in-process
    /// breaker was measurably inert (every alert was a fresh process paying
    /// the 12s probe). File semantics: absent = 0 (probe), stamped = now,
    /// cleared = 0 again — and a stamp in home A is invisible from home B
    /// (perf harnesses boot temp homes; their probes must not inherit the
    /// real machine's wall).
    #[test]
    fn imessage_wall_stamp_survives_what_a_process_restart_destroys() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            imessage_wall_stamp_ts(dir.path()),
            0,
            "absent stamp = probe"
        );
        stamp_imessage_wall(dir.path());
        let now = crate::config::now_f64() as u64;
        let ts = imessage_wall_stamp_ts(dir.path());
        assert!(
            ts > 0 && now.abs_diff(ts) <= 5,
            "stamp must read ≈now, got {ts} vs {now}"
        );
        let other = tempfile::tempdir().unwrap();
        assert_eq!(
            imessage_wall_stamp_ts(other.path()),
            0,
            "stamps are per-home"
        );
        clear_imessage_wall(dir.path());
        assert_eq!(
            imessage_wall_stamp_ts(dir.path()),
            0,
            "cleared stamp = probe again"
        );
    }

    /// The config view and the send path share one SMS gate (found verifying
    /// AC-362: config said "sms": true in exactly the state where a real send
    /// reports "no phone configured"). Every case writes BOTH keys into the
    /// file because effective_env is file-first and this machine's process env
    /// carries its own values — an absent key would make the test read the
    /// host, not the fixture.
    #[test]
    fn sms_gate_matches_the_send_paths_own_predicate() {
        let dir = tempfile::tempdir().unwrap();
        let env = |sms: &str, phone: &str| {
            std::fs::write(
                dir.path().join("server.env"),
                format!("AMUX_URGENT_SMS={sms}\nAMUX_OWNER_PHONE={phone}\n"),
            )
            .unwrap();
        };
        env("0", "+15551234567");
        assert_eq!(
            sms_gate(dir.path()),
            (false, Some("disabled (AMUX_URGENT_SMS=0)"))
        );
        env("1", "");
        assert_eq!(
            sms_gate(dir.path()),
            (
                false,
                Some("no phone configured (AMUX_OWNER_PHONE is empty)")
            )
        );
        env("1", "+15551234567");
        assert_eq!(sms_gate(dir.path()), (true, None));
    }

    /// The fire-alarm honesty rule (AC-347 / mixpeek-finances). "sent" is
    /// legitimate ONLY when an endpoint accepted the push (2xx). The whole
    /// incident was "sent" reported for a page nobody received — this pins that
    /// it can't happen again for either shape: zero subs, or subs-all-rejected.
    #[test]
    fn push_is_delivered_only_when_an_endpoint_accepts_never_on_zero_or_all_rejected() {
        let row = |status: u64| json!({"host": "push.example", "status": status, "detail": "x"});

        // ≥1 endpoint accepted (2xx) -> the ONLY legitimate "sent".
        assert!(
            push_delivery_verdict(&[row(201), row(410)]).is_ok(),
            "one 2xx is a real delivery"
        );
        assert!(push_delivery_verdict(&[row(200)]).is_ok());

        // ZERO subscriptions -> not a send (AMUX-2938).
        let e = push_delivery_verdict(&[]).unwrap_err();
        assert!(e.contains("no push subscriptions"), "{e}");

        // Subscriptions EXIST but every endpoint rejected (410 Gone / expired)
        // -> the gap MF-582 doesn't close. Must be an error, not "sent".
        let e = push_delivery_verdict(&[row(410), row(404), row(500)]).unwrap_err();
        assert!(
            e.contains("not delivered") && e.contains("0 accepted"),
            "all-rejected must not be sent: {e}"
        );

        // Broadcast couldn't be attempted (vapid/db) -> the synthetic error row.
        let e = push_delivery_verdict(&[json!({"host":"","status":0,"detail":"vapid: bad key"})])
            .unwrap_err();
        assert!(e.starts_with("vapid:"), "{e}");

        // The negative control that proves the check bites: a non-2xx-only set
        // must NEVER read as delivered, however many rows it has.
        assert!(
            push_delivery_verdict(&[row(429), row(429)]).is_err(),
            "'we called send' is not delivery"
        );

        // A push held back because the device has amux in front reached the
        // owner in the app; any other zero-status row is still a failure.
        let held = json!({"host":"web.push.apple.com","status":0,"skipped":"foreground","detail":"device_in_foreground"});
        assert!(push_delivery_verdict(&[held, row(410)]).is_ok());
        let failed = json!({"host":"web.push.apple.com","status":0,"detail":"transport error: x"});
        assert!(push_delivery_verdict(&[failed]).is_err());
    }

    /// MF-427. The guard was correct and its STATE was fiction: the in-memory
    /// maps are rebuilt by `routes()` and this process re-execs on every commit
    /// the auto-builder adopts. Measured on the live ledger: 81 alerts, 0 ever
    /// deduped, including a 38x `--help` storm at a ~302s cadence that
    /// STORM_THRESHOLD=2 over 1800s should have muted after the second.
    ///
    /// This replays that storm through the pure decision to show the guard
    /// stops it WHEN IT REMEMBERS — so the defect is provably the persistence,
    /// not the policy.
    #[test]
    fn the_302s_storm_is_muted_once_history_survives_a_restart() {
        let mut hist: Vec<f64> = vec![];
        let mut mute = 0.0;
        let mut last: Option<f64> = None;
        let mut sent = 0;
        let mut suppressed = 0;
        let t0 = 1_000_000.0;

        for i in 0..38 {
            let now = t0 + (i as f64) * 302.0;
            let (action, h, m) = urgent_alert_decision(now, &hist, mute, last);
            hist = h;
            mute = m;
            match action {
                AlertAction::Send | AlertAction::StormNotice => {
                    sent += 1;
                    last = Some(now);
                }
                _ => suppressed += 1,
            }
        }
        // 38 attempts, and the owner is paged a handful of times, not 38.
        assert!(
            sent < 10,
            "38 identical alerts paged the owner {sent} times — the guard did not hold"
        );
        assert_eq!(sent + suppressed, 38);

        // THE CONTROL, and the actual bug: reset the state between every alert,
        // which is exactly what a restart does. Every one gets through.
        let mut sent_amnesiac = 0;
        for i in 0..38 {
            let now = t0 + (i as f64) * 302.0;
            let (action, _, _) = urgent_alert_decision(now, &[], 0.0, None);
            if matches!(action, AlertAction::Send | AlertAction::StormNotice) {
                sent_amnesiac += 1;
            }
        }
        assert_eq!(
            sent_amnesiac, 38,
            "with state reset each time every alert is delivered — this is what the ledger fix prevents"
        );
    }

    use crate::api::settings::test_env;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    /// Recording mock. `push_result`/`sms_result` steer failure-path tests.
    struct MockChannels {
        pushes: Mutex<Vec<(String, String)>>,
        smses: Mutex<Vec<(String, String)>>,
        emails: Mutex<Vec<(String, String, String)>>,
        fyis: Mutex<Vec<(String, String)>>,
        push_result: Result<(), String>,
        sms_result: (bool, String),
        email_result: (bool, String),
    }

    impl MockChannels {
        fn ok() -> Arc<Self> {
            Arc::new(Self {
                pushes: Mutex::new(vec![]),
                smses: Mutex::new(vec![]),
                emails: Mutex::new(vec![]),
                fyis: Mutex::new(vec![]),
                push_result: Ok(()),
                sms_result: (true, "imessage".into()),
                email_result: (true, "email via owner@example.com".into()),
            })
        }
    }

    #[async_trait]
    impl AlertChannels for MockChannels {
        async fn push(
            &self,
            _state: &AppState,
            session: &str,
            message: &str,
        ) -> Result<(), String> {
            self.pushes
                .lock()
                .unwrap()
                .push((session.to_string(), message.to_string()));
            self.push_result.clone()
        }
        async fn sms(&self, phone: &str, text: &str) -> (bool, String) {
            self.smses
                .lock()
                .unwrap()
                .push((phone.to_string(), text.to_string()));
            self.sms_result.clone()
        }
        async fn email(&self, to: &str, subject: &str, body: &str) -> (bool, String) {
            self.emails.lock().unwrap().push((
                to.to_string(),
                subject.to_string(),
                body.to_string(),
            ));
            self.email_result.clone()
        }
        async fn fyi(&self, _state: &AppState, session: &str, text: &str) {
            self.fyis
                .lock()
                .unwrap()
                .push((session.to_string(), text.to_string()));
        }
    }

    fn app(channels: Arc<MockChannels>) -> axum::Router {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("alerts-test.db")).unwrap();
        crate::test_tempdirs::keep(dir);
        let state = AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        Router::new()
            .nest("/api/alert", routes_with(channels))
            .with_state(state)
    }

    async fn send(
        app: &axum::Router,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, v)
    }

    // ---- config ----------------------------------------------------------

    #[tokio::test]
    async fn config_defaults_patch_and_provider_detection() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let app = app(MockChannels::ok());

        // Python defaults: no phone, both channels on, imessage provider —
        // and the toggle-on/no-phone state must SAY sms is not deliverable
        // (the AC-362 residual: "sms": true beside phone "" read as "a send
        // will text" when a real send reports "no phone configured").
        let (st, v) = send(&app, "GET", "/api/alert/config", &[], None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            v,
            json!({
                "phone": "", "push": true, "sms": true,
                "sms_deliverable": false,
                "sms_blocked_reason": "no phone configured (AMUX_OWNER_PHONE is empty)",
                "sms_provider": "imessage"
            })
        );

        // PATCH applies only the keys present in the body.
        let (st, v) = send(
            &app,
            "PATCH",
            "/api/alert/config",
            &[],
            Some(json!({ "phone": " +15551234567 ", "push": false })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v, json!({ "ok": true }));
        let env = std::fs::read_to_string(dir.path().join("server.env")).unwrap();
        assert!(env.contains("AMUX_OWNER_PHONE=+15551234567"), "{env}");
        assert!(env.contains("AMUX_URGENT_PUSH=0"), "{env}");
        assert!(
            !env.contains("AMUX_URGENT_SMS"),
            "absent key untouched: {env}"
        );

        let (_, v) = send(&app, "GET", "/api/alert/config", &[], None).await;
        assert_eq!(v["phone"], json!("+15551234567"));
        assert_eq!(v["push"], json!(false));
        assert_eq!(v["sms"], json!(true));

        // Twilio creds flip the reported provider.
        set_server_env_key(dir.path(), "TWILIO_ACCOUNT_SID", "AC123").unwrap();
        let (_, v) = send(&app, "GET", "/api/alert/config", &[], None).await;
        assert_eq!(v["sms_provider"], json!("twilio"));
    }

    // ---- owner alert ------------------------------------------------------

    #[tokio::test]
    async fn owner_alert_full_send_shape_channels_and_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        set_server_env_key(dir.path(), "AMUX_OWNER_PHONE", "+15550000001").unwrap();
        let mock = MockChannels::ok();
        let app = app(mock.clone());

        let (st, v) = send(
            &app,
            "POST",
            "/api/alert/owner",
            &[("x-amux-session", "sender-a")],
            Some(json!({ "message": "prod is down", "session": "sender-a", "reason": "deploy failed" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        // The CLAUDE.md contract shape.
        assert_eq!(v["ok"], json!(true));
        // Email is a channel now (AMUX-3203), but the temp home has no connected
        // Gmail account and AMUX_OWNER_EMAIL is unset, so it reports why rather
        // than sending — push + sms are unchanged.
        // THE FAILURE MESSAGE MUST NAME THE HOME IT ACTUALLY READ (AMUX-3719).
        //
        // Observed failing once in 4 full-suite runs on 2026-08-25 with
        // `email: "email via owner@example.com -> pinned@example.com
        // [AMUX_OWNER_EMAIL]"` — a value that can only come from ANOTHER test's
        // fixture home (a_pinned_owner_email_is_used_and_reported_as_pinned
        // writes that pin into its own tempdir). Not reproducible: passes alone,
        // passes as a module, passed three consecutive full runs afterwards.
        //
        // The mechanism could not be determined from the failure output, because
        // the assertion printed the rendered channels and nothing about WHICH
        // home produced them — so the one datum that separates "the guard leaked"
        // from "this test resolved a different home" was absent from the only
        // artifact the flake leaves behind. That missing datum is the bug worth
        // fixing here (ethos rule 4); the cause is still open on AMUX-3719.
        assert_eq!(
            v["channels"],
            json!({
                "push": "sent",
                "sms": "imessage",
                "email": "no AMUX_OWNER_EMAIL and no connected Gmail account",
            }),
            "fixture home = {:?}\nAMUX_HOME  = {:?}\nresolved   = {:?}\n\
             If `resolved` is not `fixture home`, this is the AMUX-3719 cross-test \
             home leak and NOT a defect in the alert path — report the three paths \
             above on that card rather than re-deriving them.",
            dir.path(),
            std::env::var("AMUX_HOME").ok(),
            crate::config::amux_home(),
        );
        assert_eq!(v["message"], json!("prod is down\n(deploy failed)"));
        assert_eq!(v["origin"], json!("sender-a"));
        assert_eq!(v["claimed"], json!("sender-a"));
        assert_eq!(v["provenance_mismatch"], json!(false));

        // Channel senders received Python's exact payloads.
        let pushes = mock.pushes.lock().unwrap().clone();
        assert_eq!(
            pushes,
            vec![("sender-a".into(), "prod is down\n(deploy failed)".into())]
        );
        let smses = mock.smses.lock().unwrap().clone();
        assert_eq!(
            smses,
            vec![(
                "+15550000001".into(),
                "amux URGENT [sender-a]: prod is down — (deploy failed)".into()
            )]
        );

        // The ledger recorded the attempt with parsed channels.
        let (_, l) = send(&app, "GET", "/api/alert/owner", &[], None).await;
        assert_eq!(l["count"], json!(1));
        assert_eq!(l["query"], Value::Null);
        let row = &l["alerts"][0];
        assert_eq!(row["origin"], json!("sender-a"));
        assert_eq!(row["claimed"], json!("sender-a"));
        assert_eq!(row["channels"]["sms"], json!("imessage"));
        assert_eq!(row["deduped"], json!(false));
        assert_eq!(row["provenance_mismatch"], json!(false));
    }

    #[tokio::test]
    async fn an_alert_links_to_the_worker_that_raised_it() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        set_server_env_key(dir.path(), "AMUX_OWNER_PHONE", "+15550000001").unwrap();
        set_server_env_key(dir.path(), "AMUX_PUBLIC_URL", "https://mac.example.ts.net:8824").unwrap();
        let mock = MockChannels::ok();
        let app = app(mock.clone());
        let body = json!({ "message": "disk is low", "session": "sender-a" });
        let (_, v) = send(&app, "POST", "/api/alert/owner", &[], Some(body)).await;
        assert_eq!(v["worker_link"], json!("https://mac.example.ts.net:8824/#peek=sender-a"), "{v}");
        let smses = mock.smses.lock().unwrap().clone();
        assert_eq!(smses[0].1,
            "amux URGENT [sender-a]: disk is low https://mac.example.ts.net:8824/#peek=sender-a");
        // With no known address the alert still goes out and says why it has no link.
        // An empty key in server.env means unset whatever the process env holds.
        // A home with no file falls back to the process env, and in a one-process
        // `cargo test` the config loader has exported a fixture home's
        // AMUX_PUBLIC_URL there (rust-nightly-deep, red 53 nights).
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::write(dir2.path().join("server.env"), "AMUX_PUBLIC_URL=\n").unwrap();
        assert!(worker_link(dir2.path(), "sender-a").unwrap_err().contains("AMUX_PUBLIC_URL"));
        assert!(worker_link(dir2.path(), "").is_err());
        assert!(worker_link(dir.path(), "a b").is_err());
    }

    #[tokio::test]
    async fn owner_alert_60s_dedupe_and_ledger_visibility() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let mock = MockChannels::ok();
        let app = app(mock.clone());

        let body = json!({ "message": "db replica lagging", "session": "s1" });
        let (_, first) = send(&app, "POST", "/api/alert/owner", &[], Some(body.clone())).await;
        assert_eq!(first["ok"], json!(true));
        assert!(first.get("deduped").is_none());

        let (st, second) = send(&app, "POST", "/api/alert/owner", &[], Some(body)).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(second["deduped"], json!(true));
        assert_eq!(second["channels"], json!({}));
        // No second delivery attempt reached any channel.
        assert_eq!(mock.pushes.lock().unwrap().len(), 1);
        // But the ledger shows BOTH attempts (suppression never hides evidence).
        let (_, l) = send(&app, "GET", "/api/alert/owner", &[], None).await;
        assert_eq!(l["count"], json!(2));
        let dedup_rows = l["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["deduped"] == json!(true))
            .count();
        assert_eq!(dedup_rows, 1);
    }

    #[tokio::test]
    async fn an_owner_page_from_an_unregistered_worker_pages_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        std::fs::write(dir.path().join("sessions").join("real-lane.env"), "CC_DIR=\"/tmp\"\n").unwrap();
        let mock = MockChannels::ok();
        let app = app(mock.clone());
        let (_, v) = send(&app, "POST", "/api/alert/owner", &[("x-amux-worker", "four-skew")],
            Some(json!({ "message": "amux land: main has waited 2s for the remote land lease", "session": "amux" }))).await;
        assert_eq!(v["sent"], json!(false), "{v}");
        assert!(v["error"].as_str().unwrap().contains("four-skew"), "{v}");
        assert!(mock.pushes.lock().unwrap().is_empty() && mock.smses.lock().unwrap().is_empty() && mock.emails.lock().unwrap().is_empty(),
            "a test's page reaches no channel");
        let (st, v) = send(&app, "POST", "/api/alert/owner", &[("x-amux-worker", "real-lane")],
            Some(json!({ "message": "prod is down", "session": "real-lane" }))).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(v.get("error").is_none(), "a registered worker still pages: {v}");
        let (_, v) = send(&app, "POST", "/api/alert/owner", &[], Some(json!({ "message": "disk is full", "session": "cli" }))).await;
        assert!(v.get("error").is_none(), "the owner's own CLI (no worker header) still pages: {v}");
    }

    #[tokio::test]
    async fn owner_alert_provenance_mismatch_is_flagged_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let app = app(MockChannels::ok());

        let (_, v) = send(
            &app,
            "POST",
            "/api/alert/owner",
            &[("x-amux-session", "actual-sender")],
            Some(json!({ "message": "disk filling on shared host", "session": "claimed-other" })),
        )
        .await;
        assert_eq!(v["origin"], json!("actual-sender"));
        assert_eq!(v["claimed"], json!("claimed-other"));
        assert_eq!(v["provenance_mismatch"], json!(true));
        let (_, l) = send(&app, "GET", "/api/alert/owner", &[], None).await;
        assert_eq!(l["alerts"][0]["provenance_mismatch"], json!(true));
    }

    #[tokio::test]
    async fn owner_alert_refuses_junk_messages_without_delivering() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let mock = MockChannels::ok();
        let app = app(mock.clone());

        for junk in ["--help", "", "  ", "TEST", "help"] {
            let (st, v) = send(
                &app,
                "POST",
                "/api/alert/owner",
                &[],
                Some(json!({ "message": junk })),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(v["sent"], json!(false), "{junk:?} must be refused");
            assert!(v["error"].as_str().unwrap().starts_with("refused: "), "{v}");
        }
        assert_eq!(v_len(&mock), 0, "no junk message may reach a channel");
        // Python returns before recording: the refusals leave no ledger rows.
        let (_, l) = send(&app, "GET", "/api/alert/owner", &[], None).await;
        assert_eq!(l["count"], json!(0));
    }

    fn v_len(mock: &MockChannels) -> usize {
        mock.pushes.lock().unwrap().len()
            + mock.smses.lock().unwrap().len()
            + mock.emails.lock().unwrap().len()
    }

    #[tokio::test]
    async fn owner_alert_respects_channel_config() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        // Push disabled, no phone: nothing is attempted, and the response SAYS
        // so per channel. This assertion used to be `json!({})` — an empty
        // object — directly under a comment claiming "response says so", which
        // it plainly did not (AMUX-2938). The comment described the intent; the
        // assertion locked in the opposite, and a caller could not distinguish
        // "disabled on purpose" from "the alarm silently did nothing".
        set_server_env_key(dir.path(), "AMUX_URGENT_PUSH", "0").unwrap();
        let mock = MockChannels::ok();
        let app = app(mock.clone());
        let (_, v) = send(
            &app,
            "POST",
            "/api/alert/owner",
            &[],
            Some(json!({ "message": "no channels case" })),
        )
        .await;
        assert_eq!(v["ok"], json!(true));
        assert_eq!(
            v["channels"],
            json!({
                "push": "disabled (AMUX_URGENT_PUSH=0)",
                "sms": "no phone configured (AMUX_OWNER_PHONE is empty)",
                "email": "no AMUX_OWNER_EMAIL and no connected Gmail account",
            })
        );
        assert_eq!(v_len(&mock), 0);
    }

    /// AMUX-3203: the email channel is what makes the alarm reach the owner with
    /// NO manual setup. In the incident's exact config (no push subscription, no
    /// phone) the alert still DELIVERS via email and counts toward delivered_any,
    /// as long as a connected Gmail account exists — its own inbox is the default
    /// destination. This is the gap that dropped five real pages.
    #[tokio::test]
    async fn owner_alert_delivers_via_email_when_only_a_gmail_account_exists() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        // No push subs, no phone — the incident. But a connected Gmail account:
        std::fs::create_dir_all(dir.path().join("gmail-tokens")).unwrap();
        std::fs::write(dir.path().join("gmail-tokens/owner@example.com.json"), "{}").unwrap();
        set_server_env_key(dir.path(), "AMUX_URGENT_PUSH", "0").unwrap();
        let mock = MockChannels::ok();
        let app = app(mock.clone());
        let (_, v) = send(
            &app,
            "POST",
            "/api/alert/owner",
            &[],
            Some(json!({ "message": "prod down, only email left" })),
        )
        .await;
        assert_eq!(
            v["delivered_any"],
            json!(true),
            "email must deliver the page: {v}"
        );
        assert!(
            v.get("fallback").is_none(),
            "a delivered page must not carry the miss fallback"
        );
        // AMUX-3524: an UNPINNED destination must SAY it is unpinned and name
        // the inbox it chose. Silence here is what let one alert class scatter
        // across three of the owner's inboxes for a week unnoticed.
        let ch = v["channels"]["email"].as_str().unwrap_or_default();
        assert!(
            ch.contains("owner@example.com"),
            "the channel must name the destination: {ch}"
        );
        assert!(
            ch.contains("UNPINNED"),
            "an unset AMUX_OWNER_EMAIL must be stated: {ch}"
        );
        // The mock received the self-send to the connected account.
        let emails = mock.emails.lock().unwrap().clone();
        assert_eq!(emails.len(), 1, "exactly one email attempt");
        assert_eq!(
            emails[0].0, "owner@example.com",
            "owner email defaults to the connected account"
        );
    }

    /// AMUX-3524 CONTROL — with AMUX_OWNER_EMAIL set, the destination is that
    /// address and the channel says it was PINNED. Without this cell the
    /// assertion above passes for a server that shouts UNPINNED unconditionally.
    #[tokio::test]
    async fn a_pinned_owner_email_is_used_and_reported_as_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        std::fs::create_dir_all(dir.path().join("gmail-tokens")).unwrap();
        // A connected account that is NOT the pinned address: if the pin were
        // ignored, the send would go here and the test would catch it.
        std::fs::write(dir.path().join("gmail-tokens/info@example.com.json"), "{}").unwrap();
        set_server_env_key(dir.path(), "AMUX_URGENT_PUSH", "0").unwrap();
        set_server_env_key(dir.path(), "AMUX_OWNER_EMAIL", "pinned@example.com").unwrap();
        let mock = MockChannels::ok();
        let app = app(mock.clone());
        let (_, v) = send(
            &app,
            "POST",
            "/api/alert/owner",
            &[],
            Some(json!({ "message": "pinned destination page" })),
        )
        .await;
        let ch = v["channels"]["email"].as_str().unwrap_or_default();
        assert!(
            ch.contains("pinned@example.com"),
            "must page the PINNED address: {ch}"
        );
        assert!(
            ch.contains("AMUX_OWNER_EMAIL"),
            "must report the pin as the source: {ch}"
        );
        assert!(
            !ch.contains("UNPINNED"),
            "a pinned send must not warn unpinned: {ch}"
        );
        let emails = mock.emails.lock().unwrap().clone();
        assert_eq!(
            emails[0].0, "pinned@example.com",
            "the pin, not the connected account"
        );
    }

    /// A FIRE ALARM MUST NOT REPORT SUCCESS HAVING REACHED NOBODY (AMUX-2938).
    ///
    /// Measured on the live machine 2026-08-11, while the owner was asking whether
    /// the urgent path works: `push_subscriptions` held 0 rows and a real
    /// POST /api/alert/owner answered `{"channels":{"push":"sent"}}`. `send_all`
    /// returns an empty vec with no subscribers, which fell through every
    /// failure branch and landed on Ok(()).
    ///
    /// This is the only endpoint whose entire job is reaching a human who is
    /// not looking at the screen, and it said "sent" to nobody — while
    /// CLAUDE.md tells every session both channels are "wired and confirmed
    /// working".
    #[tokio::test]
    async fn push_with_no_subscribers_is_not_a_send() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        // RealChannels, not the mock: the defect lived in RealChannels::push's
        // reading of send_all, so a mocked push would prove nothing.
        let store = crate::db::Store::open(&dir.path().join("push-test.db")).unwrap();
        let state = AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let out = RealChannels.push(&state, "amux", "drill").await;
        assert!(
            out.is_err(),
            "0 subscriptions must NOT report a send — got {out:?}"
        );
        let e = out.unwrap_err();
        assert!(
            e.contains("no push subscriptions"),
            "the reason must name the cause, got {e:?}"
        );
    }

    #[tokio::test]
    async fn owner_alert_reports_channel_failures_per_contract() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        set_server_env_key(dir.path(), "AMUX_OWNER_PHONE", "+15550000002").unwrap();
        let mock = Arc::new(MockChannels {
            pushes: Mutex::new(vec![]),
            smses: Mutex::new(vec![]),
            emails: Mutex::new(vec![]),
                fyis: Mutex::new(vec![]),
            push_result: Err("vapid: unreadable key".into()),
            sms_result: (false, "imessage error: -1743".into()),
            email_result: (false, "email error: not_connected".into()),
        });
        let app = app(mock);
        let (_, v) = send(
            &app,
            "POST",
            "/api/alert/owner",
            &[],
            Some(json!({ "message": "both channels fail" })),
        )
        .await;
        // Failed channels are REPORTED, not hidden — Python's exact spellings.
        assert_eq!(v["channels"]["push"], json!("error: vapid: unreadable key"));
        assert_eq!(v["channels"]["sms"], json!("failed: imessage error: -1743"));
        assert_eq!(v["ok"], json!(true));
        // AMUX-3151/GCA-96: `ok:true` is "request processed", NOT "owner paged".
        // With BOTH channels failed the response must say so explicitly, or the
        // CLI reports a swallowed escalation as a delivered page.
        assert_eq!(
            v["delivered_any"],
            json!(false),
            "both channels failed → delivered_any must be false"
        );
        assert_eq!(v["delivered"], json!(0));
        assert!(
            v["fallback"].is_string(),
            "a zero-delivery response must carry the board fallback"
        );
    }

    /// The positive half: when a channel ACTUALLY delivers, delivered_any is true
    /// and no fallback is emitted — so the CLI's non-zero exit fires ONLY on a
    /// real miss, never on a working page.
    #[tokio::test]
    async fn owner_alert_reports_delivered_when_a_channel_lands() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        set_server_env_key(dir.path(), "AMUX_OWNER_PHONE", "+15550000003").unwrap();
        let mock = Arc::new(MockChannels {
            pushes: Mutex::new(vec![]),
            smses: Mutex::new(vec![]),
            emails: Mutex::new(vec![]),
                fyis: Mutex::new(vec![]),
            push_result: Ok(()),
            sms_result: (true, "imessage".into()),
            email_result: (true, "email via a@b.com".into()),
        });
        let app = app(mock);
        let (_, v) = send(
            &app,
            "POST",
            "/api/alert/owner",
            &[],
            Some(json!({ "message": "a real page" })),
        )
        .await;
        assert_eq!(v["delivered_any"], json!(true));
        // push + sms landed; email is not attempted here (no connected account in
        // the temp home and no AMUX_OWNER_EMAIL), so the tally is 2, not 3.
        assert_eq!(v["delivered"], json!(2), "push + sms both landed");
        assert!(
            v.get("fallback").is_none(),
            "a delivered page must NOT carry the failure fallback"
        );
    }

    #[tokio::test]
    async fn ledger_query_and_limit_filter() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let app = app(MockChannels::ok());
        for (i, msg) in ["alpha incident", "beta incident", "gamma routine"]
            .iter()
            .enumerate()
        {
            let (_, v) = send(
                &app,
                "POST",
                "/api/alert/owner",
                &[],
                Some(json!({ "message": msg, "session": format!("s{i}") })),
            )
            .await;
            assert_eq!(v["ok"], json!(true), "{v}");
        }
        // Substring filter over message/reason, lowercased.
        let (_, l) = send(&app, "GET", "/api/alert/owner?q=INCIDENT", &[], None).await;
        assert_eq!(l["count"], json!(2));
        assert_eq!(l["query"], json!("incident"));
        // The filter EXCLUDED something (ethos rule 7 negative control).
        let (_, all) = send(&app, "GET", "/api/alert/owner", &[], None).await;
        assert_eq!(all["count"], json!(3));
        // Limit clamps.
        let (_, one) = send(&app, "GET", "/api/alert/owner?limit=1", &[], None).await;
        assert_eq!(one["count"], json!(1));
    }

    // ---- pure decision function (the storm replay) ------------------------

    #[test]
    fn an_alert_reworded_only_by_numbers_or_a_renotify_clause_is_the_same_alert() {
        let a = "MVS restore canary: 0 probe(s) missing from the durable payload chain, 5 missing from API readback (checked 140).";
        let b = "MVS restore canary: 0 probe(s) missing from the durable payload chain, 4 missing from API readback (checked 0).";
        assert_eq!(alert_shape(a), alert_shape(b));
        let h1 = "Homepage DOWN from outside. (uptime canary exit 1)";
        let h2 = "Homepage DOWN from outside.    RE-NOTIFY: same condition, still unresolved after 61 min. (uptime canary exit 1)";
        assert_eq!(alert_shape(h1), alert_shape(h2));
        assert_ne!(alert_shape(a), alert_shape("Tailspin search down since 14:10Z"));
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE owner_alerts (id INTEGER PRIMARY KEY, ts REAL, origin TEXT, claimed TEXT, message TEXT, reason TEXT, channels TEXT, deduped INTEGER)").unwrap();
        // The live table stores ts as INTEGER seconds; the fixture must too.
        conn.execute("INSERT INTO owner_alerts (ts, claimed, message, deduped) VALUES (1000, 'gs12-mvs', ?1, 0)", [a]).unwrap();
        assert_eq!(repeat_sent_within(&conn, "gs12-mvs", b, 1000.0 + 3600.0, 4.0 * 3600.0), Some(1000.0), "an hour later it is a repeat");
        assert_eq!(repeat_sent_within(&conn, "gs12-mvs", b, 1000.0 + 5.0 * 3600.0, 4.0 * 3600.0), None, "after the window it sends again");
        assert_eq!(repeat_sent_within(&conn, "gainz", b, 4600.0, 4.0 * 3600.0), None, "another sender is not a repeat");
    }

    #[test]
    fn storm_decision_replays_the_302s_cadence_incident() {
        // The MF-427 storm: identical pages every ~302s. The 60s dedupe
        // steps cleanly between windows; the storm guard must not.
        let (a1, h1, m1) = urgent_alert_decision(0.0, &[], 0.0, None);
        assert_eq!(a1, AlertAction::Send);
        assert_eq!(m1, 0.0);
        // Second identical send at t=302: threshold (2) crossed -> ONE storm
        // notice, then mute.
        let (a2, h2, m2) = urgent_alert_decision(302.0, &h1, m1, Some(0.0));
        assert_eq!(a2, AlertAction::StormNotice);
        assert_eq!(h2.len(), 2);
        assert_eq!(m2, 302.0 + STORM_MUTE);
        // Third at t=604: muted, and the mute SLIDES outward.
        let (a3, _h3, m3) = urgent_alert_decision(604.0, &h2, m2, Some(302.0));
        assert_eq!(a3, AlertAction::Muted);
        assert_eq!(m3, 604.0 + STORM_MUTE);
    }

    #[test]
    fn decision_dedupe_window_and_epoch_zero_semantics() {
        // Inside 60s of a real send: dedupe.
        let (a, _, _) = urgent_alert_decision(100.0, &[70.0], 0.0, Some(70.0));
        assert_eq!(a, AlertAction::Dedupe);
        // dedupe_last of 0.0 means NEVER SENT, not "sent at epoch" (the
        // Python fix this signature exists for).
        let (a, _, _) = urgent_alert_decision(30.0, &[], 0.0, Some(0.0));
        assert_eq!(a, AlertAction::Send);
        // Distinct messages have distinct keys and fresh histories: a fresh
        // history never storms (the negative control is part of the design).
        let (a, h, m) = urgent_alert_decision(1000.0, &[], 0.0, None);
        assert_eq!((a, h.len(), m), (AlertAction::Send, 1, 0.0));
        // Old history outside the 30m window ages out instead of storming.
        let (a, h, _) = urgent_alert_decision(5000.0, &[100.0, 200.0], 0.0, Some(200.0));
        assert_eq!(a, AlertAction::Send);
        assert_eq!(h, vec![5000.0]);
    }

    #[test]
    fn py_repr_matches_python_for_the_refusal_strings() {
        assert_eq!(py_repr("--help"), "'--help'");
        assert_eq!(py_repr(""), "''");
        assert_eq!(py_repr("it's"), r"'it\'s'");
    }

    // ---- standing approvals (AMUX-5270) ------------------------------------

    /// The 2026-09-27 pages, replayed: both are answered by a seeded standing
    /// approval, neither reaches push/SMS/email, and a control still pages.
    #[tokio::test]
    async fn covered_escalations_are_answered_not_paged() {
        use crate::api::standing_approvals::tests as sa;
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        std::env::remove_var(crate::api::standing_approvals::KILL_SWITCH_KEY);
        set_server_env_key(dir.path(), "AMUX_OWNER_PHONE", "+15550000001").unwrap();
        let mock = MockChannels::ok();
        let state = sa::test_state();
        let app = Router::new()
            .nest("/api/alert", routes_with(mock.clone()))
            .merge(crate::api::standing_approvals::routes())
            .with_state(state);
        sa::seed(&app).await;

        for (lane, text, id) in [
            ("mixpeek-cicd", sa::CICD_ESCALATION, "SA-1"),
            ("mvs-infra", sa::MVS_ESCALATION, "SA-2"),
        ] {
            let (st, v) = send(
                &app,
                "POST",
                "/api/alert/owner",
                &[("x-amux-session", lane)],
                Some(json!({ "message": text, "session": lane })),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            assert_eq!(v["paged"], json!(false), "{v}");
            assert_eq!(v["standing_approval"]["applied"], json!(true), "{v}");
            assert_eq!(v["standing_approval"]["id"], json!(id), "{v}");
            assert!(v["standing_approval"]["instruction"].as_str().unwrap().contains("report"));
        }
        assert!(mock.pushes.lock().unwrap().is_empty(), "no fire-alarm push");
        assert!(mock.smses.lock().unwrap().is_empty(), "no SMS");
        assert!(mock.emails.lock().unwrap().is_empty(), "no email");
        assert_eq!(mock.fyis.lock().unwrap().len(), 2, "one low-priority FYI each");

        // A control is paged exactly as before, and says it was checked.
        let (_, v) = send(
            &app,
            "POST",
            "/api/alert/owner",
            &[("x-amux-session", "gtm-engine")],
            Some(json!({ "message": "buy the $749 Advertising Week pass", "session": "gtm-engine" })),
        )
        .await;
        assert!(v.get("paged").is_none(), "{v}");
        assert_eq!(v["standing_approval"]["verdict"], json!("standing_approval_no_match"), "{v}");
        assert_eq!(mock.pushes.lock().unwrap().len(), 1, "the control paged");
    }
}
