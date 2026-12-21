//! Durable schedules (RR-0058 CRUD/history/audit/source, RR-0059 expression
//! parser, RR-0060 missed-run + retry) over the LIVE `schedules`,
//! `schedule_runs` and `schedule_audit` tables.
//!
//! # Strangler-fig contract
//!
//! These are the SAME rows the Python server on :8822 reads and writes, so
//! every column name, value shape and clock here mirrors `amux-server.py`:
//!
//! - `schedules.next_run` / `run_at`: LOCAL wall-clock strings
//!   `"%Y-%m-%dT%H:%M"` (never UTC — the Python fire loop compares them
//!   against `datetime.now()`; comparing against UTC would fire hours off).
//! - `schedules.last_run`, `schedule_runs.ran_at`, `schedule_audit.ts`,
//!   `schedules.created/updated`: UTC unix seconds (AMUX-1736 — one clock
//!   for run history).
//! - `schedule_runs.source` discriminates WHY a fire happened (ethos rule 4:
//!   the manual-vs-cron incident). Python writes `cron`, `manual:<who>`,
//!   `trigger:<event>`; the Rust loop writes `cron-rs` and run-now writes
//!   `manual:<who>` — the `-rs` suffix keeps "which scheduler fired this"
//!   answerable from the row during the dual-scheduler period.
//!
//! # Dual-scheduler safety (see runtime_jobs/mod.rs for the full statement)
//!
//! Firing is ON by default. `AMUX_RS_SCHEDULER=0` selects SHADOW MODE, a
//! leftover of the Python cutover: [`run_scheduler`] computes due schedules
//! and journals `Other("schedule_shadow")` events into `_amux_state_events`,
//! never touching `schedules`/`schedule_runs`. Each real fire re-checks the
//! row inside the write transaction, so an occurrence already advanced by
//! another writer is not re-fired.
//!
//! # Timezone semantics
//!
//! Next-run computation uses `chrono::Local`, exactly like Python's
//! `datetime.now()` — a "daily at 9am" means 9am on this machine's wall
//! clock, through DST changes. Nonexistent local times (spring-forward gap)
//! resolve forward to the first representable instant; ambiguous times
//! (fall-back) take the earlier occurrence.

use crate::db::{PendingEvent, SharedStore, WriteOutcome};
use amux_core::revision::{EntityType, MutationKind};
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, LocalResult, NaiveDate, NaiveDateTime,
    TimeZone, Timelike, Weekday,
};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::LazyLock;

/// The firing/shadow loop's tick cadence.
pub const SCHEDULER_TICK_SECS: u64 = 30;

/// Catch-up cap: at most this many missed occurrences are replayed; the
/// remainder is REPORTED as overflow, never silently dropped (RR-0060).
pub const CATCH_UP_CAP: usize = 10;

/// Bound on how many occurrences [`runs_due`] will enumerate. A schedule
/// like `every 1m` that has been asleep for a year would otherwise scan
/// half a million occurrences to count them. When the scan hits this bound,
/// `DueRuns::truncated_scan` says so and `overflow` is a floor, not an
/// exact count — an announced omission, not a silent one.
pub const SCAN_LIMIT: usize = 1000;

/// Is real firing enabled? ON unless `AMUX_RS_SCHEDULER` says off.
/// Read per-call (not cached) so a test or operator change is honored
/// without a restart; [`run_scheduler`] still takes `enabled` explicitly so
/// the loop's mode is decided once, visibly, by its caller.
///
/// The default was OFF while the Python server owned firing, to avoid a
/// double fire. Python was deleted at 792ce1f and the default stayed, so
/// every install that had not copied `AMUX_RS_SCHEDULER=1` into its env,
/// every amux Cloud server included, accepted schedules and never ran one
/// (amux-cloud e2e, 2026-10-18: `every 1m`, run_count 0 after four minutes).
pub fn firing_enabled() -> bool {
    firing_from(std::env::var("AMUX_RS_SCHEDULER").ok().as_deref())
}

/// The parse behind [`firing_enabled`], separate so tests need no env var.
/// `0`, `false`, `off` and `no` (any case) select shadow mode; anything
/// else, unset included, fires for real.
pub fn firing_from(v: Option<&str>) -> bool {
    !matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

// ---------------------------------------------------------------------------
// The run verdict (AMUX-2647)
// ---------------------------------------------------------------------------

/// WHAT A FIRE ACTUALLY DID.
///
/// `schedule_runs.status` was a free `&str` and both rust fire paths passed the
/// literal `"ok"` — run-now included, which delivered nothing whatsoever and
/// said so in its own comment while writing the success row anyway. The owner
/// pressed Run now, the dashboard toasted "Ran · no output", and the command
/// never reached the session (ethos rule 6: an audit trail that asserts what it
/// cannot evidence).
///
/// Making the outcome a TYPE is what closes that, rather than a rule asking the
/// next author to pass the right string: the only variant that yields status
/// `"ok"` is [`RunOutcome::ShellOk`], and it can only be built from a finished
/// subprocess. A tmux schedule that was not delivered has no representable way
/// to become `ok`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// The command reached the session and Claude Code's own artifacts confirm
    /// it was submitted. `submission` is `verify_submitted`'s verdict, carried
    /// verbatim so "confirmed" and "unverified" stay distinguishable.
    Delivered { submission: String, detail: String },
    /// Parked on the steering queue; it lands at the target's next turn
    /// boundary (or mid-turn once it passes `AMUX_STEER_MAX_AGE_S`). Pending,
    /// not done — and the queue row id is how anyone follows it.
    Queued { queue_id: String, detail: String },
    /// The send path declined and nothing is pending: archived target, no such
    /// session, a resume picker, an auto-wake that failed.
    Refused { reason: String },
    /// Delivery was attempted and failed.
    Failed { reason: String },
    /// A `kind=shell` command ran to completion.
    ShellOk {
        note: Option<String>,
        output: Option<ShellOutput>,
    },
    /// A `kind=shell` command failed (non-zero exit, or an exit_actions alert).
    ShellError {
        note: String,
        output: Option<ShellOutput>,
    },
}

/// What a finished shell run leaves on its run row (AMUX-5241): the exit code
/// and the tail of stdout+stderr in arrival order, shell-startup noise removed.
/// `None` on the outcome means the process never produced one (spawn failure,
/// or an outcome built by a caller that has no subprocess).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutput {
    pub exit_code: i32,
    pub tail: String,
}

impl RunOutcome {
    /// The `schedule_runs.status` word. `"ok"` is reachable from exactly one
    /// variant — see the type docs.
    pub fn status(&self) -> &'static str {
        match self {
            RunOutcome::Delivered { .. } => "delivered",
            RunOutcome::Queued { .. } => "queued",
            RunOutcome::Refused { .. } => "refused",
            RunOutcome::Failed { .. } | RunOutcome::ShellError { .. } => "error",
            RunOutcome::ShellOk { .. } => "ok",
        }
    }

    /// WHICH path the command took. Distinct from `status` on purpose: a run
    /// can be `error` for a shell exit code or for a failed keystroke delivery,
    /// and those are not the same incident.
    pub fn delivery(&self) -> &'static str {
        match self {
            RunOutcome::Delivered { .. } => "direct",
            RunOutcome::Queued { .. } => "queued",
            RunOutcome::Refused { .. } => "refused",
            RunOutcome::Failed { .. } => "failed",
            RunOutcome::ShellOk { .. } | RunOutcome::ShellError { .. } => "shell",
        }
    }

    /// The steering queue row a `Queued` run waits in. Stored on the run so
    /// the delivery can mark the run delivered (0102).
    pub fn queue_id(&self) -> Option<&str> {
        match self {
            RunOutcome::Queued { queue_id, .. } if !queue_id.is_empty() => Some(queue_id),
            _ => None,
        }
    }

    /// `verify_submitted`'s verdict, for the paths that have one. `None` is a
    /// real answer (shell runs never submit anything to a session) and must not
    /// be rendered as a confident value.
    pub fn submission(&self) -> Option<&str> {
        match self {
            RunOutcome::Delivered { submission, .. } => Some(submission),
            RunOutcome::Queued { .. } => Some("deferred"),
            RunOutcome::Refused { .. } | RunOutcome::Failed { .. } => Some("not_submitted"),
            RunOutcome::ShellOk { .. } | RunOutcome::ShellError { .. } => None,
        }
    }

    /// The human-readable note stored on the row and shown in the run history
    /// and the run-now toast. Never empty for a non-delivery: "it did not
    /// happen" without a reason is what sent the owner pressing the button again.
    pub fn note(&self) -> Option<String> {
        match self {
            RunOutcome::Delivered { detail, .. } | RunOutcome::Queued { detail, .. } => {
                Some(detail.clone()).filter(|s| !s.is_empty())
            }
            RunOutcome::Refused { reason } => Some(format!("refused: {reason}")),
            RunOutcome::Failed { reason } => Some(format!("delivery failed: {reason}")),
            RunOutcome::ShellOk { note, .. } => note.clone(),
            RunOutcome::ShellError { note, .. } => Some(note.clone()),
        }
    }

    /// Did the command actually reach its destination? `Queued` is deliberately
    /// FALSE here — it is pending, and a caller that treats pending as done is
    /// the bug this type exists to prevent.
    pub fn landed(&self) -> bool {
        matches!(
            self,
            RunOutcome::Delivered { .. } | RunOutcome::ShellOk { .. }
        )
    }

    /// The reason a run did not land, for surfacing beside `last_delivery` on
    /// the SCHEDULE object itself (AF-648) — `None` for `Delivered`/`Queued`/
    /// `ShellOk`, which have nothing to explain. Strips the `status()`-derived
    /// prefix `note()` already adds ("refused: ", "delivery failed: ") since
    /// the field name itself carries that context there.
    pub fn refusal_reason(&self) -> Option<String> {
        match self {
            RunOutcome::Refused { reason } | RunOutcome::Failed { reason } => Some(reason.clone()),
            RunOutcome::ShellError { note, .. } => Some(note.clone()),
            RunOutcome::Delivered { .. }
            | RunOutcome::Queued { .. }
            | RunOutcome::ShellOk { .. } => None,
        }
    }

    /// The shell run's exit code and output tail, for the run row.
    pub fn shell_output(&self) -> Option<&ShellOutput> {
        match self {
            RunOutcome::ShellOk { output, .. } | RunOutcome::ShellError { output, .. } => {
                output.as_ref()
            }
            _ => None,
        }
    }

    /// Is the command GONE — nothing arrived and nothing is pending?
    ///
    /// The inverse of `landed()` is not this. `!landed()` is true for `Queued`,
    /// which is the healthy path for a busy lane: the steer sits on a real queue
    /// with a row id and lands at the target's next turn boundary. Answering
    /// "did this reach nobody?" with `!landed()` therefore reports the normal
    /// case as a fleet outage.
    ///
    /// That is not hypothetical. On 2026-08-17 both daily schedules fired,
    /// returned `Queued`, drained, and ran — and the log carried
    /// "schedule fired but nothing was delivered" for both. The log review that
    /// found it was itself the message the warning said had not been delivered.
    ///
    /// `landed()` is correct as written and must not be widened: pending is not
    /// done, and `schedule_runs.status` must keep saying `queued`. What was
    /// wrong is one CONSUMER using it to answer a different question. Note
    /// `api::schedules` already reads this fact correctly as
    /// `landed() || matches!(Queued)` — two consumers of one fact disagreed, and
    /// the log-facing one was the wrong half.
    pub fn lost(&self) -> bool {
        matches!(
            self,
            RunOutcome::Refused { .. } | RunOutcome::Failed { .. } | RunOutcome::ShellError { .. }
        )
    }
}

/// Should the fire path shout "nothing was delivered"?
///
/// A free function, not an inline `all(...)`, so the decision the log actually
/// makes is reachable from a test. The bug it replaces was invisible precisely
/// because the predicate lived inline in an `if` and nothing could assert on it
/// without a tracing capture.
///
/// `lost()` on every outcome — an empty set counts as lost, since nothing
/// attempted reads as silence from the log's side, which is what today's
/// behaviour already did.
fn should_warn_undelivered(outcomes: &[RunOutcome]) -> bool {
    outcomes.iter().all(|o| o.lost())
}

/// How the scheduler delivers a schedule's command.
///
/// A trait rather than a direct call into `api::session_verbs` for one reason:
/// the gate that matters — "a refused delivery cannot be recorded as ok" — has
/// to be testable, and it cannot be tested against a real tmux fleet. The ONE
/// production implementation is [`LiveDeliverer`], which routes through the
/// same send path a human's message takes.
#[async_trait::async_trait]
pub trait Deliverer: Send + Sync {
    /// `source` is the run's provenance (`cron-rs`, `manual:<who>`) — the
    /// delivered text is prefixed with WHY for anything off-cadence, so a
    /// session can tell a run-now from the 9am fire in its own terminal rather
    /// than by polling an endpoint (AMUX-1998).
    async fn deliver(&self, sched: &DurableSchedule, source: &str) -> RunOutcome;

    /// Finish a shell run a previous server process started (see
    /// [`reconcile_shell_runs_at_startup`]). `None`: this deliverer cannot
    /// adopt runs, and the row is recorded as lost.
    async fn adopt_shell(
        &self,
        _sched: &DurableSchedule,
        _files: super::shell_detached::RunFiles,
        _meta: super::shell_detached::RunMeta,
    ) -> Option<RunOutcome> {
        None
    }

    /// When the plan window the background reserve gates on will reset, if
    /// amux has seen it. A reserve refusal aims its retry here. Overridable so
    /// tests inject a reset instead of reading the process-wide reading.
    fn window_reset(&self) -> Option<DateTime<chrono::Utc>> {
        crate::api::usage::window_reset_known()
    }
}

/// The fallback retry step for a reserve-refused one-off when no future
/// window reset is known.
pub const RESERVE_RETRY_FALLBACK_MINUTES: i64 = 15;

/// Where a reserve-refused fire should retry, and which basis chose it.
///
/// A known reset still in the future wins: nothing can lift the reserve before
/// the window resets, so polling every 15 minutes only spends refusals. The
/// target is the reset plus 30 to 90 seconds of jitter (spread per schedule so
/// a fleet of refused rows does not land on the new window in one tick),
/// rounded UP to the minute because `next_run` has minute resolution and a
/// rounded-down minute could fire before the reset. An unknown or already
/// passed reset keeps the 15-minute fallback.
pub fn reserve_retry_target(
    sid: &str,
    now: DateTime<Local>,
    reset: Option<DateTime<chrono::Utc>>,
) -> (DateTime<Local>, &'static str) {
    match reset.filter(|r| *r > now.with_timezone(&chrono::Utc)) {
        Some(r) => {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (sid, r.timestamp()).hash(&mut h);
            let jitter = 30 + (h.finish() % 61) as i64;
            let t = (r + ChronoDuration::seconds(jitter)).with_timezone(&Local);
            let floor = t
                .with_second(0)
                .and_then(|x| x.with_nanosecond(0))
                .unwrap_or(t);
            let ceil = if floor < t { floor + ChronoDuration::minutes(1) } else { floor };
            (ceil, "reserve_retry_at_reset")
        }
        None => (
            now + ChronoDuration::minutes(RESERVE_RETRY_FALLBACK_MINUTES),
            "reserve_retry_fallback_15m",
        ),
    }
}

// ---------------------------------------------------------------------------
// RR-0059: expression parser
// ---------------------------------------------------------------------------

/// A parse failure that names what was rejected. Python's parser returns
/// None and callers silently fall back (`"whenever i feel like it"` was
/// accepted and re-armed daily — the filter-that-matches-everything
/// incident, documented at `_skip_next_run`); here the API refuses with the
/// reason instead.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unrecognized schedule expression: {0}")]
pub struct ExprParseError(pub String);

/// A parsed schedule expression. Grammar (RR-0059, matching the Python
/// `_parse_next_run` forms so existing rows keep parsing):
///
/// - `every Nm` / `every Nh` / `every Nd` (also `in Nm` / `in Nh`, the
///   Python one-shot-relative spelling) -> [`ScheduleExpr::Interval`]
/// - `daily at HH:MM` / `daily at 6pm` / `every morning|evening|night`
/// - `every weekday at HH:MM` (Mon-Fri)
/// - `weekly on Monday at HH:MM` / `every monday at 9am`
/// - `monthly on N at HH:MM` (N in 1..=28, like Python — day 29-31 is
///   rejected rather than silently drifting on short months)
/// - 5-field cron `MIN HOUR DOM MON DOW` (standard DOW: 0 or 7 = Sunday)
/// - `daily at sunset`, `every saturday at sunset+50m`, `weekly on friday at
///   sunset-18m`, `every day at sunrise`, and `after shabbos` (Saturday,
///   sunset + AMUX_SHABBAT_END_MIN, 50 by default), at AMUX_LATITUDE /
///   AMUX_LONGITUDE -> [`ScheduleExpr::Sun`]
///
/// `Cron` boxes the crate schedule: it is ~250 bytes against everyone
/// else's 16, and this enum is cloned into write closures.
#[derive(Debug, Clone)]
pub enum ScheduleExpr {
    /// Fixed interval from the last fire (not wall-clock aligned).
    Interval {
        every: ChronoDuration,
    },
    Daily {
        hour: u32,
        minute: u32,
    },
    /// Mon-Fri at a time.
    Weekday {
        hour: u32,
        minute: u32,
    },
    Weekly {
        weekday: Weekday,
        hour: u32,
        minute: u32,
    },
    /// Day-of-month 1..=28 at a time.
    Monthly {
        day: u32,
        hour: u32,
        minute: u32,
    },
    /// 5-field cron, held as the `cron` crate's schedule (seconds pinned to
    /// 0, DOW translated — see [`translate_dow`]).
    Cron(Box<cron::Schedule>),
    /// At sunset or sunrise, plus an offset, every day or on one weekday
    /// (`daily at sunset`, `every saturday at sunset+50m`, `after shabbos`).
    /// Where: AMUX_LATITUDE / AMUX_LONGITUDE, captured when parsed.
    Sun {
        weekday: Option<Weekday>,
        sunset: bool,
        offset_min: i64,
        lat: f64,
        lon: f64,
    },
}

/// The server's place on Earth, for sun-based schedules.
pub fn sun_location() -> Option<(f64, f64)> {
    let get = |k: &str| std::env::var(k).ok().and_then(|v| v.trim().parse::<f64>().ok());
    match (get("AMUX_LATITUDE"), get("AMUX_LONGITUDE")) {
        (Some(la), Some(lo)) if (-90.0..=90.0).contains(&la) && (-180.0..=180.0).contains(&lo) => Some((la, lo)),
        _ => None,
    }
}

/// Minutes after sunset that "after Shabbos" means (nightfall). 50 by
/// default; communities use 42 to 72, so AMUX_SHABBAT_END_MIN sets it.
pub fn shabbat_end_offset_min() -> i64 {
    std::env::var("AMUX_SHABBAT_END_MIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(50)
}

/// Sunset (or sunrise) on `date` at `lat`, `lon` (east positive), in UTC, by
/// the sunrise equation (accurate to a minute or two away from the poles).
/// None when the sun does not set or rise that day.
pub fn sun_event_utc(date: NaiveDate, lat: f64, lon: f64, sunset: bool) -> Option<DateTime<chrono::Utc>> {
    let rad = std::f64::consts::PI / 180.0;
    let noon = date.and_hms_opt(12, 0, 0)?.and_utc().timestamp() as f64;
    let jdate = noon / 86400.0 + 2440587.5;
    // jdate is already at noon, so the day number rounds (ceil gives tomorrow).
    let n = (jdate - 2451545.0 + 0.0008).round();
    let jstar = n - lon / 360.0;
    let m = (357.5291 + 0.98560028 * jstar).rem_euclid(360.0);
    let c = 1.9148 * (m * rad).sin() + 0.02 * (2.0 * m * rad).sin() + 0.0003 * (3.0 * m * rad).sin();
    let l = (m + c + 180.0 + 102.9372).rem_euclid(360.0);
    let jtransit = 2451545.0 + jstar + 0.0053 * (m * rad).sin() - 0.0069 * (2.0 * l * rad).sin();
    let decl = ((l * rad).sin() * (23.4397 * rad).sin()).asin();
    let cos_w = ((-0.833 * rad).sin() - (lat * rad).sin() * decl.sin()) / ((lat * rad).cos() * decl.cos());
    if !(-1.0..=1.0).contains(&cos_w) {
        return None;
    }
    let w = cos_w.acos() / rad;
    let j = if sunset { jtransit + w / 360.0 } else { jtransit - w / 360.0 };
    let unix = (j - 2440587.5) * 86400.0;
    DateTime::from_timestamp(unix.round() as i64, 0)
}

/// How many times a day this expression fires (AMUX-3546).
///
/// `every 15m` is eleven characters and reads like a small choice. It is 96
/// turns a day, and five of them were enabled on this machine — part of ~1,650
/// turns/day from 34 rows, each one a full model turn against the owner's own
/// subscription. Nothing said so at the moment of the decision, which is the
/// only moment the information is free.
///
/// STATED, NEVER REFUSED. A ten-minute poll is a legitimate thing to want; the
/// cost simply has to be visible when it is chosen (the AMUX-2785 argument, one
/// subsystem over).
///
/// `None` only when the count cannot be established, never 0 — a schedule that
/// fires an unknown number of times is not a schedule that fires never, and
/// collapsing them would put the noisiest cell behind the quietest label.
pub fn fires_per_day(expr: &ScheduleExpr) -> Option<f64> {
    const DAY: f64 = 86_400.0;
    match expr {
        ScheduleExpr::Interval { every } => {
            let secs = every.num_seconds() as f64;
            (secs > 0.0).then(|| DAY / secs)
        }
        ScheduleExpr::Daily { .. } => Some(1.0),
        // Mon-Fri: 5 fires per 7 days, expressed per-day so every arm of this
        // match is in the same unit and the caller never has to ask.
        ScheduleExpr::Weekday { .. } => Some(5.0 / 7.0),
        ScheduleExpr::Weekly { .. } => Some(1.0 / 7.0),
        // 365.2425 / 12: the mean Gregorian month. A flat 30 would report a
        // monthly schedule as firing 1.4% more often than it does, which is
        // invisible and wrong rather than approximate and honest.
        ScheduleExpr::Monthly { .. } => Some(12.0 / 365.2425),
        ScheduleExpr::Sun { weekday, .. } => Some(if weekday.is_some() { 1.0 / 7.0 } else { 1.0 }),
        // COUNTED, not derived from the field pattern. A cron expression's
        // firing rate is not readable from its shape without reimplementing
        // cron, and the `cron` crate already owns that: walk the next 24 hours
        // and count. Bounded, because `* * * * *` yields 1440 and a malformed
        // schedule could in principle yield more.
        // Counted in UTC: a rate does not change with daylight saving, and a
        // local walk across the fall-back night counted 87 fires for
        // `*/15 * * * *` instead of 96 (2026-10-31 evening, the eve of the
        // Nov 1 change).
        ScheduleExpr::Cron(sched) => {
            let now = chrono::Utc::now();
            let until = now + ChronoDuration::days(1);
            let n = sched
                .after(&now)
                .take(MAX_CRON_FIRES)
                .take_while(|t| *t < until)
                .count();
            (n < MAX_CRON_FIRES).then_some(n as f64)
        }
    }
}

/// One per minute for a day, plus headroom. Reaching it means the count is not
/// trustworthy, and `fires_per_day` returns None rather than a floor wearing the
/// authority of a measurement.
const MAX_CRON_FIRES: usize = 2000;

static RE_IN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^in\s+(\d+)\s*(m|min|minutes?|h|hr|hours?)$").unwrap());
static RE_EVERY_N: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^every\s+(\d+)\s*(m|min|minutes?|h|hr|hours?|d|days?)$").unwrap()
});
static RE_EVERY_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^every\s+(morning|evening|night)$").unwrap());
static RE_WEEKDAY_AT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^every\s+weekday\s+at\s+(.+)$").unwrap());
static RE_EVERY_DAY_AT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^every\s+(\w+)\s+at\s+(.+)$").unwrap());
static RE_SUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:daily|every\s+day)|(?:every|weekly\s+on)\s+(\w+))\s+at\s+(sunset|sundown|sunrise)\s*(?:([+-])\s*(\d+)\s*(m|min|mins|minutes?|h|hrs?|hours?)?)?$").unwrap()
});
static RE_SHABBOS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:(?:every\s+week|weekly)\s+)?after\s+(?:shabbos|shabbat|shabbes|sabbath|havdalah)$").unwrap());
static RE_DAILY_AT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^daily\s+at\s+(.+)$").unwrap());
static RE_WEEKLY_ON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^weekly\s+on\s+(\w+)\s+at\s+(.+)$").unwrap());
static RE_MONTHLY_ON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^monthly\s+on\s+(\d{1,2})\s+at\s+(.+)$").unwrap());
static RE_TIME_HM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,2}):(\d{2})\s*(am|pm)?$").unwrap());
static RE_TIME_H: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d{1,2})\s*(am|pm)$").unwrap());
/// Every cron field is digits, `*`, `/`, `-` or `,`. This SHAPE guard (not a
/// word-count guard) is the fix for the Python incident where any 5-word
/// string fell into the cron parser and exploded on `int('at')`.
static RE_CRON_FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9*/,\-]+$").unwrap());

/// Flexible time-of-day: `18:00`, `6pm`, `6:30pm`, `9am`, `09:00`
/// (Python's `_parse_time_str`, plus range validation Python lacks —
/// `daily at 99:99` is rejected here, not defaulted).
fn parse_time(s: &str) -> Option<(u32, u32)> {
    let s = s.trim().to_lowercase();
    let (h, m, ampm) = if let Some(c) = RE_TIME_HM.captures(&s) {
        (
            c[1].parse::<u32>().ok()?,
            c[2].parse::<u32>().ok()?,
            c.get(3).map(|x| x.as_str().to_string()),
        )
    } else {
        // `?` on the capture, not `else { return None }` — same semantics
        // (no match on either regex -> None), and it is the shape CI's newer
        // clippy demands (question_mark). Local clippy does not flag the old
        // form yet; CI failed 3ae607a on it.
        let c = RE_TIME_H.captures(&s)?;
        (c[1].parse::<u32>().ok()?, 0, Some(c[2].to_string()))
    };
    let h = match ampm.as_deref() {
        Some("pm") if h < 12 => h + 12,
        Some("am") if h == 12 => 0,
        Some(_) if h > 12 => return None, // "13pm" is nonsense, not 25:00
        _ => h,
    };
    if h < 24 && m < 60 {
        Some((h, m))
    } else {
        None
    }
}

fn day_from_name(name: &str) -> Option<Weekday> {
    Some(match name {
        "monday" | "mon" => Weekday::Mon,
        "tuesday" | "tue" => Weekday::Tue,
        "wednesday" | "wed" => Weekday::Wed,
        "thursday" | "thu" => Weekday::Thu,
        "friday" | "fri" => Weekday::Fri,
        "saturday" | "sat" => Weekday::Sat,
        "sunday" | "sun" => Weekday::Sun,
        _ => return None,
    })
}

/// Translate a standard-cron day-of-week field (0-7, 0 or 7 = Sunday — what
/// Python's `_cron_next_run` implements) into the `cron` crate's ordinals
/// (1-7, 1 = Sunday). Without this, `30 9 * * 1-5` — the documented
/// weekday form — would fire Sunday-Thursday. `*/step` passes through
/// unchanged: both conventions start their range at Sunday, so the stepped
/// set is identical. A range ending at 7 (`3-7`, Wed..Sun) wraps in crate
/// ordinals and is split into `4-7,1`.
fn translate_dow(field: &str) -> Option<String> {
    if field == "*" {
        return Some("*".into());
    }
    let mut out: Vec<String> = Vec::new();
    for tok in field.split(',') {
        let (body, step) = match tok.split_once('/') {
            Some((b, s)) => (b, Some(s)),
            None => (tok, None),
        };
        let translated = if body == "*" {
            "*".to_string()
        } else if let Some((lo, hi)) = body.split_once('-') {
            let lo: u32 = lo.parse().ok()?;
            let hi: u32 = hi.parse().ok()?;
            if lo > 7 || hi > 7 || lo > hi {
                return None;
            }
            let lo2 = lo % 7 + 1;
            let hi2 = hi % 7 + 1;
            if hi2 >= lo2 {
                format!("{lo2}-{hi2}")
            } else {
                // hi was 7 (Sunday): the translated range wraps. Emit the
                // pre-Sunday part and let Sunday ride separately. A stepped
                // wrap is ambiguous — refuse rather than guess.
                if step.is_some() {
                    return None;
                }
                out.push(format!("{lo2}-7"));
                "1".to_string()
            }
        } else {
            let n: u32 = body.parse().ok()?;
            if n > 7 {
                return None;
            }
            format!("{}", n % 7 + 1)
        };
        out.push(match step {
            Some(s) => format!("{translated}/{s}"),
            None => translated,
        });
    }
    Some(out.join(","))
}

impl ScheduleExpr {
    /// Parse a schedule expression. See the type docs for the grammar.
    pub fn parse(expr: &str) -> Result<ScheduleExpr, ExprParseError> {
        let orig = expr.trim();
        let s = orig.to_lowercase();
        if s.is_empty() {
            return Err(ExprParseError("(empty)".into()));
        }
        let fail = || ExprParseError(orig.to_string());

        // every Nm/Nh/Nd — and Python's `in Nm/Nh` one-shot-relative
        // spelling, which the Python parser re-arms as an interval anyway
        // once it lands in schedule_expr.
        if let Some(c) = RE_EVERY_N.captures(&s).or_else(|| RE_IN.captures(&s)) {
            let n: i64 = c[1].parse().map_err(|_| fail())?;
            if n == 0 {
                // Python accepts `every 0m` and would fire continuously; a
                // zero interval is a typo, not a cadence anyone chose.
                return Err(fail());
            }
            let every = match &c[2][..1] {
                "m" => ChronoDuration::minutes(n),
                "h" => ChronoDuration::hours(n),
                "d" => ChronoDuration::days(n),
                _ => return Err(fail()),
            };
            return Ok(ScheduleExpr::Interval { every });
        }

        // Sun-based: "after shabbos", "daily at sunset", "every saturday at
        // sunset+50m" (NetSuite worker, 2026-10-26: the scheduler could not say
        // "after Shabbos", which moves with the season). Needs a location.
        let shabbos = RE_SHABBOS.is_match(&s);
        if shabbos || RE_SUN.is_match(&s) {
            let Some((lat, lon)) = sun_location() else {
                return Err(ExprParseError(format!(
                    "{orig} (sunset depends on where you are: set AMUX_LATITUDE and AMUX_LONGITUDE in ~/.amux/server.env)"
                )));
            };
            if shabbos {
                return Ok(ScheduleExpr::Sun { weekday: Some(Weekday::Sat), sunset: true, offset_min: shabbat_end_offset_min(), lat, lon });
            }
            let c = RE_SUN.captures(&s).ok_or_else(fail)?;
            let weekday = match c.get(1) {
                Some(d) => Some(day_from_name(d.as_str()).ok_or_else(fail)?),
                None => None,
            };
            let sunset = &c[2] != "sunrise";
            let mut offset_min: i64 = c.get(4).map(|n| n.as_str().parse().unwrap_or(0)).unwrap_or(0);
            if c.get(5).is_some_and(|u| u.as_str().starts_with('h')) {
                offset_min *= 60;
            }
            if c.get(3).is_some_and(|sign| sign.as_str() == "-") {
                offset_min = -offset_min;
            }
            if offset_min.abs() > 12 * 60 {
                return Err(fail());
            }
            return Ok(ScheduleExpr::Sun { weekday, sunset, offset_min, lat, lon });
        }

        // every morning / evening / night (Python aliases: 9am / 18:00)
        if let Some(c) = RE_EVERY_WORD.captures(&s) {
            let hour = if &c[1] == "morning" { 9 } else { 18 };
            return Ok(ScheduleExpr::Daily { hour, minute: 0 });
        }

        // every weekday at TIME (before the dayname form: "weekday" is not
        // a day name)
        if let Some(c) = RE_WEEKDAY_AT.captures(&s) {
            let (hour, minute) = parse_time(&c[1]).ok_or_else(fail)?;
            return Ok(ScheduleExpr::Weekday { hour, minute });
        }

        // every <dayname> at TIME
        if let Some(c) = RE_EVERY_DAY_AT.captures(&s) {
            if let Some(weekday) = day_from_name(&c[1]) {
                let (hour, minute) = parse_time(&c[2]).ok_or_else(fail)?;
                return Ok(ScheduleExpr::Weekly {
                    weekday,
                    hour,
                    minute,
                });
            }
            // fall through: "every foo at 5" might still be garbage-or-cron
        }

        // daily at TIME
        if let Some(c) = RE_DAILY_AT.captures(&s) {
            let (hour, minute) = parse_time(&c[1]).ok_or_else(fail)?;
            return Ok(ScheduleExpr::Daily { hour, minute });
        }

        // weekly on <dayname> at TIME
        if let Some(c) = RE_WEEKLY_ON.captures(&s) {
            let weekday = day_from_name(&c[1]).ok_or_else(fail)?;
            let (hour, minute) = parse_time(&c[2]).ok_or_else(fail)?;
            return Ok(ScheduleExpr::Weekly {
                weekday,
                hour,
                minute,
            });
        }

        // monthly on N at TIME (1..=28, Python's bound: day 29-31 would
        // silently skip short months)
        if let Some(c) = RE_MONTHLY_ON.captures(&s) {
            let day: u32 = c[1].parse().map_err(|_| fail())?;
            let (hour, minute) = parse_time(&c[2]).ok_or_else(fail)?;
            if !(1..=28).contains(&day) {
                return Err(fail());
            }
            return Ok(ScheduleExpr::Monthly { day, hour, minute });
        }

        // 5-field cron — guarded on field SHAPE, not word count.
        let parts: Vec<&str> = orig.split_whitespace().collect();
        if parts.len() == 5 && parts.iter().all(|p| RE_CRON_FIELD.is_match(p)) {
            let dow = translate_dow(parts[4]).ok_or_else(fail)?;
            let six = format!(
                "0 {} {} {} {} {}",
                parts[0], parts[1], parts[2], parts[3], dow
            );
            return cron::Schedule::from_str(&six)
                .map(|s| ScheduleExpr::Cron(Box::new(s)))
                .map_err(|_| fail());
        }

        Err(fail())
    }

    /// The first fire time STRICTLY after `after`, in local time. `None`
    /// when no future occurrence exists (a cron spec can be unsatisfiable).
    pub fn next_run_after(&self, after: DateTime<Local>) -> Option<DateTime<Local>> {
        match self {
            ScheduleExpr::Interval { every } => Some(after + *every),
            ScheduleExpr::Daily { hour, minute } => {
                next_date_matching(after, *hour, *minute, |_| true)
            }
            ScheduleExpr::Weekday { hour, minute } => {
                next_date_matching(after, *hour, *minute, |d| {
                    !matches!(d.weekday(), Weekday::Sat | Weekday::Sun)
                })
            }
            ScheduleExpr::Weekly {
                weekday,
                hour,
                minute,
            } => {
                let wd = *weekday;
                next_date_matching(after, *hour, *minute, move |d| d.weekday() == wd)
            }
            ScheduleExpr::Monthly { day, hour, minute } => {
                let (mut y, mut mo) = (after.year(), after.month());
                for _ in 0..=13 {
                    // day <= 28, so every month has it.
                    if let Some(date) = NaiveDate::from_ymd_opt(y, mo, *day) {
                        if let Some(t) = at_local_time(date, *hour, *minute) {
                            if t > after {
                                return Some(t);
                            }
                        }
                    }
                    if mo == 12 {
                        y += 1;
                        mo = 1;
                    } else {
                        mo += 1;
                    }
                }
                None
            }
            ScheduleExpr::Cron(sched) => sched.after(&after).next(),
            ScheduleExpr::Sun { weekday, sunset, offset_min, lat, lon } => {
                // From the day before: a negative offset can put a fire on
                // the previous evening's wall-clock date.
                let mut d = after.date_naive().pred_opt()?;
                for _ in 0..=372 {
                    if weekday.is_none_or(|w| d.weekday() == w) {
                        if let Some(t) = sun_event_utc(d, *lat, *lon, *sunset) {
                            let t = t.with_timezone(&Local) + ChronoDuration::minutes(*offset_min);
                            let t = t.with_second(0).unwrap_or(t);
                            if t > after {
                                return Some(t);
                            }
                        }
                    }
                    d = d.succ_opt()?;
                }
                None
            }
        }
    }
}

/// First `date >= after.date()` accepted by `ok(date)` whose local hh:mm is
/// strictly after `after`. Scans at most ~53 weeks, like Python's 366-day
/// cron limit.
fn next_date_matching(
    after: DateTime<Local>,
    hour: u32,
    minute: u32,
    ok: impl Fn(NaiveDate) -> bool,
) -> Option<DateTime<Local>> {
    let mut d = after.date_naive();
    for _ in 0..=370 {
        if ok(d) {
            if let Some(t) = at_local_time(d, hour, minute) {
                if t > after {
                    return Some(t);
                }
            }
        }
        d = d.succ_opt()?;
    }
    None
}

/// Resolve a naive local date+time to a real instant. Ambiguous (DST
/// fall-back) takes the earlier occurrence; nonexistent (spring-forward
/// gap) rolls forward to the first representable hour.
fn at_local_time(date: NaiveDate, hour: u32, minute: u32) -> Option<DateTime<Local>> {
    resolve_local(date.and_hms_opt(hour, minute, 0)?)
}

pub(crate) fn resolve_local(n: NaiveDateTime) -> Option<DateTime<Local>> {
    match Local.from_local_datetime(&n) {
        LocalResult::Single(t) => Some(t),
        // The order of the two is chrono's, and on macOS the later one comes
        // first: a `daily at 1am` that fired at the first 1:00 was handed the
        // second 1:00, whose text is the same, and re-fired every tick
        // (2026-11-01, SCHED-124).
        LocalResult::Ambiguous(a, b) => Some(a.min(b)),
        LocalResult::None => {
            for h in 1..=3 {
                match Local.from_local_datetime(&(n + ChronoDuration::hours(h))) {
                    LocalResult::Single(t) => return Some(t),
                    LocalResult::Ambiguous(a, b) => return Some(a.min(b)),
                    LocalResult::None => continue,
                }
            }
            None
        }
    }
}

/// True while a `next_run` in the repeated hour of a DST fall-back names its
/// second occurrence. The stored text has no zone, so `every 1h` set at the
/// first 1:42 stores "01:42", which already compares as due. A row that ran
/// at or after the first occurrence is waiting for the second.
fn fall_back_held(next_run: &str, last_run: i64, now: DateTime<Local>) -> bool {
    let Ok(n) = NaiveDateTime::parse_from_str(next_run, "%Y-%m-%dT%H:%M") else { return false };
    match Local.from_local_datetime(&n) {
        LocalResult::Ambiguous(a, b) => {
            held_for_second_occurrence(a.min(b).timestamp(), a.max(b).timestamp(), last_run, now.timestamp())
        }
        _ => false,
    }
}

fn held_for_second_occurrence(first: i64, second: i64, last_run: i64, now: i64) -> bool {
    last_run >= first && now < second
}

/// Format an instant the way Python stores `next_run`/`run_at`: local
/// wall-clock, minute resolution.
/// Minutes a schedule held through a critical host may wait before one fires.
fn host_defer_floor_min() -> i64 {
    std::env::var("AMUX_HOST_DEFER_FLOOR_MIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(30).max(0)
}

/// How long ago `due_at` (a `fmt_minute` string) was, in whole minutes; None
/// when it does not parse.
fn minutes_overdue(due_at: &str, now: DateTime<Local>) -> Option<i64> {
    let t = chrono::NaiveDateTime::parse_from_str(due_at, "%Y-%m-%dT%H:%M").ok()?;
    Some((now.naive_local() - t).num_minutes())
}

pub fn fmt_minute(t: DateTime<Local>) -> String {
    t.format("%Y-%m-%dT%H:%M").to_string()
}

/// Parse a stored `next_run`/`run_at` string (local, minute resolution;
/// tolerant of trailing seconds).
pub fn parse_minute(s: &str) -> Option<DateTime<Local>> {
    let s = s.get(..16)?;
    resolve_local(NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M").ok()?)
}

// ---------------------------------------------------------------------------
// RR-0060: missed runs + retry
// ---------------------------------------------------------------------------

/// What to do when occurrences were missed (server down, loop stalled).
/// `Skip` (the default, matching Python's advance-from-now behavior) fires
/// only the most recent occurrence; `CatchUp` replays each missed one, up
/// to [`CATCH_UP_CAP`]. Loop default comes from `AMUX_RS_MISSED_POLICY`
/// (`skip` | `catchup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissedRunPolicy {
    Skip,
    CatchUp,
}

pub fn missed_policy_from_env() -> MissedRunPolicy {
    match std::env::var("AMUX_RS_MISSED_POLICY").as_deref() {
        Ok("catchup") | Ok("catch-up") | Ok("catch_up") => MissedRunPolicy::CatchUp,
        _ => MissedRunPolicy::Skip,
    }
}

/// The result of [`runs_due`]. The bare Vec the plan sketched cannot say
/// "and N more were dropped", which is exactly the number RR-0060 requires
/// to be REPORTED — so the overflow rides along instead of vanishing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueRuns {
    /// Occurrences to fire, oldest first. Skip: at most the latest one.
    /// CatchUp: up to [`CATCH_UP_CAP`], oldest first (replay order).
    pub runs: Vec<DateTime<Local>>,
    /// Occurrences due in the window but NOT in `runs` (skipped by policy
    /// or beyond the cap).
    pub overflow: usize,
    /// True when enumeration stopped at [`SCAN_LIMIT`]; `overflow` is then
    /// a floor, not an exact count.
    pub truncated_scan: bool,
}

/// All occurrences strictly after `last_checked` and at or before `now`,
/// filtered through the missed-run policy.
pub fn runs_due(
    expr: &ScheduleExpr,
    last_checked: DateTime<Local>,
    now: DateTime<Local>,
    policy: MissedRunPolicy,
) -> DueRuns {
    let mut all: Vec<DateTime<Local>> = Vec::new();
    let mut t = last_checked;
    let mut truncated_scan = false;
    while all.len() < SCAN_LIMIT {
        match expr.next_run_after(t) {
            Some(n) if n <= now => {
                if n <= t {
                    break; // non-advancing expression: refuse to spin
                }
                all.push(n);
                t = n;
            }
            _ => break,
        }
    }
    if all.len() >= SCAN_LIMIT {
        truncated_scan = true;
    }
    let total = all.len();
    match policy {
        MissedRunPolicy::Skip => DueRuns {
            runs: all.last().cloned().into_iter().collect(),
            overflow: total.saturating_sub(1),
            truncated_scan,
        },
        MissedRunPolicy::CatchUp => {
            let overflow = total.saturating_sub(CATCH_UP_CAP);
            all.truncate(CATCH_UP_CAP);
            DueRuns {
                runs: all,
                overflow,
                truncated_scan,
            }
        }
    }
}

/// Retry policy for a failed tick/fire write: exponential backoff, capped.
/// A schedule fire that still fails after retries records an `error` run
/// row and ADVANCES `next_run` (Python's poison-entry guard: a row that
/// stays due re-raises forever).
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_attempts: 3,
            base_delay_ms: 2_000,
            max_delay_ms: 30_000,
        }
    }
}

impl RetryPolicy {
    /// Delay before retry number `attempt` (1-based): base * 2^(attempt-1),
    /// capped.
    pub fn delay(&self, attempt: u32) -> std::time::Duration {
        let exp = attempt.saturating_sub(1).min(16);
        let ms = self
            .base_delay_ms
            .saturating_mul(1u64 << exp)
            .min(self.max_delay_ms);
        std::time::Duration::from_millis(ms)
    }
}

// ---------------------------------------------------------------------------
// RR-0058: the durable row + CRUD against the live tables
// ---------------------------------------------------------------------------

/// The seven fields whose changes are audited into `schedule_audit`
/// (mirrors Python's `_AUDIT_FIELDS` exactly, so both servers' trails agree
/// on what counts as an auditable mutation).
pub const AUDIT_FIELDS: [&str; 10] = [
    "enabled",
    "pass_check",
    "when_check",
    "session",
    "command",
    "schedule_expr",
    "done_action",
    "trigger_on",
    "kind",
    "critical",
];

/// A row of the live `schedules` table. DB-backed with history and audit —
/// the durable half of the DurableSchedule/PeriodicTask split (see
/// runtime_jobs/mod.rs). Holds every column as tolerant JSON (`SELECT *`,
/// like Python's dict-of-row) because the live table's columns carry mixed
/// affinities — e.g. `last_run` is declared TEXT and holds unix ints today
/// but held ISO strings before AMUX-1736 — and a strictly typed struct
/// would refuse rows Python happily serves.
#[derive(Debug, Clone)]
pub struct DurableSchedule {
    raw: Map<String, Value>,
}

impl DurableSchedule {
    pub fn from_map(raw: Map<String, Value>) -> Self {
        DurableSchedule { raw }
    }

    fn from_row(row: &rusqlite::Row<'_>, cols: &[String]) -> rusqlite::Result<Self> {
        let mut raw = Map::new();
        for (i, name) in cols.iter().enumerate() {
            let v = match row.get_ref(i)? {
                rusqlite::types::ValueRef::Null => Value::Null,
                rusqlite::types::ValueRef::Integer(n) => Value::from(n),
                rusqlite::types::ValueRef::Real(f) => serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
                rusqlite::types::ValueRef::Text(t) => {
                    Value::String(String::from_utf8_lossy(t).into_owned())
                }
                rusqlite::types::ValueRef::Blob(b) => {
                    Value::String(String::from_utf8_lossy(b).into_owned())
                }
            };
            raw.insert(name.clone(), v);
        }
        Ok(DurableSchedule { raw })
    }

    pub fn str_field(&self, key: &str) -> &str {
        self.raw.get(key).and_then(Value::as_str).unwrap_or("")
    }

    pub fn i64_field(&self, key: &str, default: i64) -> i64 {
        match self.raw.get(key) {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(default),
            Some(Value::Bool(b)) => *b as i64,
            Some(Value::String(s)) => s.parse().unwrap_or(default),
            _ => default,
        }
    }

    pub fn id(&self) -> &str {
        self.str_field("id")
    }

    pub fn enabled(&self) -> bool {
        self.i64_field("enabled", 0) != 0
    }

    pub fn is_deleted(&self) -> bool {
        !matches!(self.raw.get("deleted"), None | Some(Value::Null))
    }

    pub fn schedule_expr(&self) -> Option<&str> {
        let e = self.str_field("schedule_expr");
        if e.trim().is_empty() {
            None
        } else {
            Some(e)
        }
    }

    pub fn set(&mut self, key: &str, v: Value) {
        self.raw.insert(key.to_string(), v);
    }

    pub fn to_json(&self) -> Value {
        Value::Object(self.raw.clone())
    }

    pub fn raw(&self) -> &Map<String, Value> {
        &self.raw
    }
}

fn to_sql(v: Option<&Value>) -> rusqlite::types::Value {
    use rusqlite::types::Value as Sv;
    match v {
        None | Some(Value::Null) => Sv::Null,
        Some(Value::Bool(b)) => Sv::Integer(*b as i64),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Sv::Integer(i)
            } else {
                Sv::Real(n.as_f64().unwrap_or(0.0))
            }
        }
        Some(Value::String(s)) => Sv::Text(s.clone()),
        Some(other) => Sv::Text(other.to_string()), // objects/arrays as JSON text (exit_actions)
    }
}

fn select_schedules(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<Vec<DurableSchedule>> {
    let mut stmt = conn.prepare(sql)?;
    let cols: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let rows = stmt.query_map(params, |r| DurableSchedule::from_row(r, &cols))?;
    rows.collect()
}

/// Mint the next `SCHED-N` id from the shared `issue_counters` table — the
/// SAME counter Python's `_next_issue_id` uses, so ids never collide across
/// the two servers.
pub fn mint_schedule_id(conn: &Connection) -> rusqlite::Result<String> {
    conn.execute(
        "INSERT OR IGNORE INTO issue_counters (prefix, next_n) VALUES ('SCHED', 1)",
        [],
    )?;
    let n: i64 = conn.query_row(
        "UPDATE issue_counters SET next_n = next_n + 1 WHERE prefix = 'SCHED' RETURNING next_n - 1",
        [],
        |r| r.get(0),
    )?;
    Ok(format!("SCHED-{n}"))
}

/// All non-deleted schedules; with `session`, only that session's (the
/// scope test: a schedule bound to a session surfaces only for it).
/// Ordering matches Python: `next_run ASC, created ASC`.
pub fn list_schedules(
    conn: &Connection,
    session: Option<&str>,
) -> rusqlite::Result<Vec<DurableSchedule>> {
    match session {
        Some(s) => select_schedules(
            conn,
            "SELECT * FROM schedules WHERE deleted IS NULL AND session = ?1
             ORDER BY next_run ASC, created ASC",
            &[&s],
        ),
        None => select_schedules(
            conn,
            "SELECT * FROM schedules WHERE deleted IS NULL ORDER BY next_run ASC, created ASC",
            &[],
        ),
    }
}

pub fn get_schedule(conn: &Connection, id: &str) -> rusqlite::Result<Option<DurableSchedule>> {
    let mut v = select_schedules(conn, "SELECT * FROM schedules WHERE id = ?1", &[&id])?;
    Ok(v.pop())
}

fn due_schedules(conn: &Connection, now_str: &str) -> rusqlite::Result<Vec<DurableSchedule>> {
    // String compare of "%Y-%m-%dT%H:%M" local strings — the same predicate
    // as the Python loop, so both schedulers agree on "due".
    select_schedules(
        conn,
        "SELECT * FROM schedules WHERE deleted IS NULL AND enabled = 1
         AND next_run IS NOT NULL AND next_run != '' AND next_run <= ?1
         ORDER BY next_run ASC, created ASC, id ASC",
        &[&now_str],
    )
}

/// INSERT with Python's exact column list (create parity).
///
/// A COLUMN THE CALLER DID NOT SET IS OMITTED, NOT WRITTEN AS NULL (AMUX-4769).
/// This listed all 27 columns unconditionally and filled each with
/// `to_sql(raw.get(col))`, which maps a missing key to SQL NULL — and a DEFAULT
/// only applies to a column left OUT of the INSERT. So any `DurableSchedule`
/// built without a key hit `NOT NULL constraint failed` on that column.
///
/// That went red on main when migration 0079 added `worktree INTEGER NOT NULL
/// DEFAULT 0` and `fan_out` likewise: 17 of 34 scheduler tests failed, in
/// isolation rather than under load, because the fixtures do not set the new
/// keys. Production was unaffected only because the HTTP create path fills both
/// in before calling here (api/schedules.rs, `body.worktree.unwrap_or(0)`).
///
/// FIXED AT THE SEAM RATHER THAN AT THE CALLERS, because this is a class and
/// not two columns. `schedules` has TEN `NOT NULL DEFAULT` columns — sched_type,
/// enabled, run_count, watch, watch_timeout, done_action, kind,
/// trigger_cooldown, worktree, fan_out — and every one of them breaks exactly
/// this way for a caller that omits it. Defaulting the two newest at each
/// construction site would fix today's red and leave the next `ALTER TABLE ...
/// NOT NULL DEFAULT` to do it again.
///
/// An explicit JSON `null` is treated as absent for the same reason: for a
/// nullable column omitting it still stores NULL, and for a defaulted one the
/// default is what "no value" means.
///
/// Parity is on the stored ROW, which is unchanged: every column the caller set
/// is still written, and the only behavioural difference is that an unset
/// defaulted column now gets its default instead of failing the insert.
pub fn insert_schedule(conn: &Connection, s: &DurableSchedule) -> rusqlite::Result<()> {
    const COLS: [&str; 43] = [
        "id",
        "title",
        "session",
        "command",
        "kind",
        "sched_type",
        "recurrence",
        "run_at",
        "next_run",
        "last_run",
        "enabled",
        "run_count",
        "schedule_expr",
        "watch",
        "watch_timeout",
        "done_pattern",
        "done_action",
        "trigger_on",
        "trigger_cooldown",
        "trigger_sessions",
        "exit_actions",
        "created",
        "updated",
        "deleted",
        "worktree",
        "fan_out",
        "fan_out_model",
        // 0125 lifecycle columns. cron_runs is written only by the fire path.
        "not_before",
        "until",
        "max_runs",
        "locked_by",
        "lock_reason",
        "locked_at",
        "disabled_reason",
        // 0135 pass/fail (schedule_check.rs).
        "pass_check",
        "pass_state",
        "pass_next_at",
        // 0141 wake condition (schedule_wake.rs).
        "when_check",
        "when_once",
        // 0160 proven creator (schedule_authority.rs).
        "created_by",
        "created_by_verified",
        // 0173 fires through a critical host (shell only).
        "critical",
        // 0181 the configuration key that keeps this row in step
        // (goal_check.rs). Never in update_schedule: a PATCH cannot claim or
        // drop it.
        "managed_by",
    ];
    let present: Vec<&str> = COLS
        .iter()
        .copied()
        .filter(|c| !matches!(s.raw.get(*c), None | Some(Value::Null)))
        .collect();
    let placeholders: Vec<String> = (1..=present.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "INSERT INTO schedules ({}) VALUES ({})",
        present.join(","),
        placeholders.join(",")
    );
    let vals: Vec<rusqlite::types::Value> = present.iter().map(|c| to_sql(s.raw.get(*c))).collect();
    conn.execute(&sql, rusqlite::params_from_iter(vals))?;
    Ok(())
}

/// Full-row UPDATE with Python's PATCH column list.
pub fn update_schedule(conn: &Connection, s: &DurableSchedule) -> rusqlite::Result<usize> {
    const COLS: [&str; 33] = [
        "title",
        "session",
        "command",
        "kind",
        "sched_type",
        "recurrence",
        "run_at",
        "next_run",
        "enabled",
        "schedule_expr",
        "watch",
        "watch_timeout",
        "done_pattern",
        "done_action",
        "trigger_on",
        "trigger_cooldown",
        "trigger_sessions",
        "exit_actions",
        "updated",
        "worktree",
        "fan_out",
        "fan_out_model",
        // 0125 lifecycle columns. cron_runs is written only by the fire path
        // and by an explicit reset, never by a full-row write.
        "not_before",
        "until",
        "max_runs",
        "locked_by",
        "lock_reason",
        "locked_at",
        "disabled_reason",
        // 0135. The sweep's state columns are written by schedule_check.rs.
        "pass_check",
        // 0141 wake condition. `when_once` is NOT NULL: a row built without
        // it keeps its stored value (COALESCE below).
        "when_check",
        "when_once",
        // 0173. Kept, like when_once, when a row is built without it.
        "critical",
    ];
    let sets: Vec<String> = COLS
        .iter()
        .enumerate()
        .map(|(i, c)| if matches!(*c, "when_once" | "critical") { format!("{c}=COALESCE(?{}, {c})", i + 1) } else { format!("{c}=?{}", i + 1) })
        .collect();
    let sql = format!(
        "UPDATE schedules SET {} WHERE id=?{}",
        sets.join(","),
        COLS.len() + 1
    );
    let mut vals: Vec<rusqlite::types::Value> =
        COLS.iter().map(|c| to_sql(s.raw.get(*c))).collect();
    vals.push(rusqlite::types::Value::Text(s.id().to_string()));
    conn.execute(&sql, rusqlite::params_from_iter(vals))
}

/// Soft delete (Python parity: rows survive for the audit/history hanging
/// off them). Returns rows affected; 0 = already deleted or missing.
pub fn soft_delete_schedule(conn: &Connection, id: &str, now_ts: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE schedules SET deleted=?1, updated=?1 WHERE id=?2 AND deleted IS NULL",
        rusqlite::params![now_ts, id],
    )
}

/// The inverse, for an EXPLICIT `resurrect` PATCH only (AMUX-3431).
/// `update_schedule` deliberately excludes `deleted` from its column list so
/// an ordinary write can never flip a tombstone by accident — clearing it is
/// its own audited act, mirroring soft_delete_schedule above.
pub fn resurrect_schedule(conn: &Connection, id: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE schedules SET deleted=NULL WHERE id=?1 AND deleted IS NOT NULL",
        rusqlite::params![id],
    )
}

/// Audit a schedule mutation (AMUX-1735/1812: every create/update/delete
/// leaves a `by_who` trail; an unattributed write on this table is a
/// forensics gap by definition). A harness write: the ledger row's actor is
/// `policy:scheduler`. API writes use [`insert_audit_as`] with the principal
/// the server proved.
pub fn insert_audit(
    conn: &Connection,
    schedule_id: &str,
    field: &str,
    old: &str,
    new: &str,
    source: &str,
    by_who: &str,
) -> rusqlite::Result<()> {
    insert_audit_as(conn, schedule_id, field, old, new, source, by_who, None)
}

/// One schedule mutation, written twice in the same transaction (primitive
/// integrity audit 2026-11-26, P2: schedule_audit folds into the ledger):
///
/// - `schedule_audit` keeps the redacted old and new VALUES, the working view
///   the Schedules tab diffs. The ledger keeps hashes, never payloads, so the
///   values cannot live there.
/// - `_amux_ledger` keeps the RECORD: kind `schedule_audit`, resource
///   `schedule:<id>`, action the field, the proven principal, SHA-256 of both
///   redacted values, and `event_id = schedaudit:<schedule_audit.id>`, which
///   is how readers join the two.
#[allow(clippy::too_many_arguments)]
pub fn insert_audit_as(
    conn: &Connection,
    schedule_id: &str,
    field: &str,
    old: &str,
    new: &str,
    source: &str,
    by_who: &str,
    principal: Option<&crate::api::ledger::Principal>,
) -> rusqlite::Result<()> {
    // SEC-104: a schedule command that inlined a secret (e.g. CLERK_SECRET_KEY=sk_live_…)
    // left the raw key in old_value/new_value here. cmd_history is redacted at ingestion
    // but this audit table was NOT, so the value persisted in cleartext in a
    // fleet-readable, B2-backed store. Run the same redaction over both values, at the
    // one choke point every schedule_audit write passes through.
    let (old_r, _) = crate::api::history::redact_secrets(old);
    let (new_r, _) = crate::api::history::redact_secrets(new);
    let now = chrono::Utc::now();
    conn.execute(
        "INSERT INTO schedule_audit (schedule_id, ts, field, old_value, new_value, source, by_who)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            schedule_id,
            now.timestamp(),
            field,
            old_r,
            new_r,
            source,
            by_who
        ],
    )?;
    let rowid = conn.last_insert_rowid();
    crate::api::ledger::append(
        conn,
        &schedule_audit_event(rowid, now.timestamp_millis(), schedule_id, field, &old_r, &new_r, source, by_who, principal),
    );
    Ok(())
}

/// The ledger row for one `schedule_audit` row. Pure, for tests.
#[allow(clippy::too_many_arguments)]
pub fn schedule_audit_event(
    rowid: i64,
    ts_ms: i64,
    schedule_id: &str,
    field: &str,
    old_redacted: &str,
    new_redacted: &str,
    source: &str,
    by_who: &str,
    principal: Option<&crate::api::ledger::Principal>,
) -> crate::api::ledger::Event {
    use crate::api::ledger::{sha256_hex, Event};
    let ev = Event {
        event_id: format!("{SCHEDULE_AUDIT_EVENT_PREFIX}{rowid}"),
        ts_ms,
        kind: "schedule_audit".into(),
        action: Some(field.to_string()),
        resource: Some(format!("schedule:{schedule_id}")),
        input_hash: Some(sha256_hex(old_redacted.as_bytes())),
        output_hash: Some(sha256_hex(new_redacted.as_bytes())),
        decision: Some("applied".into()),
        outcome: Some(source.to_string()),
        source_table: Some("schedule_audit".into()),
        source_id: Some(rowid.to_string()),
        ..Default::default()
    };
    let claimed = Some(by_who.trim()).filter(|s| !s.is_empty()).map(str::to_string);
    match principal {
        Some(p) => ev.with_principal(p),
        None => Event {
            actor: "policy:scheduler".into(),
            authority: Some(format!("harness:{source}")),
            claimed,
            ..ev
        },
    }
}

/// `_amux_ledger.event_id` of a `schedule_audit` row is this prefix plus the
/// row's id: the join key between the record and the working view.
pub const SCHEDULE_AUDIT_EVENT_PREFIX: &str = "schedaudit:";

/// Record a run into `schedule_runs` WITH its source (ethos rule 4: a
/// manual tap and a cron fire must never be byte-identical rows) and its
/// DELIVERY VERDICT (AMUX-2647: an `ok` row for a command that never left the
/// server is the same failure one layer down).
///
/// Takes a [`RunOutcome`] and not a status string on purpose — see that type.
/// `extra_note` is the occurrence-level annotation (catch-up / skip overflow),
/// joined ahead of the outcome's own note so both survive.
pub fn insert_run(
    conn: &Connection,
    schedule_id: &str,
    ran_at: i64,
    outcome: &RunOutcome,
    source: &str,
    extra_note: Option<&str>,
) -> rusqlite::Result<()> {
    // char-safe 64-cap, matching Python's `source[:64]`.
    let source: String = source.chars().take(64).collect();
    let note: Option<String> = match (extra_note.filter(|s| !s.is_empty()), outcome.note()) {
        (Some(a), Some(b)) => Some(format!("{a} · {b}")),
        (Some(a), None) => Some(a.to_string()),
        (None, b) => b,
    }
    .map(|s| s.chars().take(500).collect());
    conn.execute(
        "INSERT INTO schedule_runs (schedule_id, ran_at, status, note, source, delivery, submission,
                                    exit_code, output_tail, queue_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        rusqlite::params![
            schedule_id,
            ran_at,
            outcome.status(),
            note,
            source,
            outcome.delivery(),
            outcome.submission(),
            outcome.shell_output().map(|o| o.exit_code),
            outcome.shell_output().map(|o| o.tail.as_str()),
            outcome.queue_id(),
        ],
    )?;
    emit_run_event(conn, conn.last_insert_rowid(), outcome.status() != "running");
    Ok(())
}

/// `schedule.run.started` / `schedule.run.finished` for one run row
/// (event_subs::MEANINGS). A schedule triggered by these never fires on its
/// own runs (signals::execute_schedule_action refuses that loop).
pub(crate) fn emit_run_event(conn: &Connection, run_id: i64, finished: bool) {
    if !crate::api::amux_events::armed() {
        return;
    }
    type Row = (String, String, String, String, Option<i64>, Option<String>, Option<i64>, Option<String>, Option<String>);
    let row: rusqlite::Result<Row> = conn.query_row(
        "SELECT r.schedule_id, COALESCE(s.title,''), COALESCE(s.kind,'tmux'), COALESCE(s.session,''), r.ran_at, r.status, \
                r.exit_code, r.source, r.delivery \
         FROM schedule_runs r LEFT JOIN schedules s ON s.id = r.schedule_id WHERE r.id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)),
    );
    match row {
        Ok((id, title, kind, session, ran_at, status, exit_code, source, delivery)) => {
            let secs = ran_at.map(|t| (chrono::Utc::now().timestamp() - t).max(0));
            let etype = if finished { "schedule.run.finished" } else { "schedule.run.started" };
            crate::api::amux_events::emit(etype, &session, serde_json::json!({
                "schedule_id": id, "title": title, "kind": kind, "worker": session, "run_id": run_id,
                "status": status, "exit_code": exit_code, "secs": if finished { secs } else { None },
                "source": source, "delivery": delivery,
            }));
        }
        Err(e) => tracing::warn!(run_id, finished, error = %e, measured = false, n_considered = 1,
            verdict = "schedule_run_event_unrecorded", "a schedule run's event could not be built from its row"),
    }
}

/// Record a fire against the schedule row: run history + `run_count` +
/// `last_run`. Used by run-now; the cron path folds the same writes into its
/// claim/record transactions.
///
/// `last_run` is bumped for ANY outcome, including a refusal — it means "the
/// scheduler last acted on this row", and leaving it stale after a refused fire
/// would make a broken schedule look untouched. What the run DID is in the run
/// row, which is where a reader who cares must look.
///
/// AF-648: `last_delivery`/`last_refusal_reason` are stamped alongside it so a
/// reader of the SCHEDULE object (not the run row) can also see it — without
/// changing when or whether `last_run`/`run_count` themselves advance.
pub fn record_run(
    conn: &Connection,
    schedule_id: &str,
    outcome: &RunOutcome,
    source: &str,
) -> rusqlite::Result<()> {
    let now_ts = chrono::Utc::now().timestamp();
    insert_run(conn, schedule_id, now_ts, outcome, source, None)?;
    conn.execute(
        "UPDATE schedules SET run_count = COALESCE(run_count,0) + 1, last_run=?1, updated=?1,
         last_delivery=?2, last_refusal_reason=?3
         WHERE id=?4",
        rusqlite::params![
            now_ts,
            outcome.status(),
            outcome.refusal_reason(),
            schedule_id
        ],
    )?;
    Ok(())
}

/// Python's legacy `_next_run_dt`: recurrence-based schedules (no
/// schedule_expr) — once / hourly / daily / weekly / monthly with the
/// weekday-or-mday prefix encoding in `run_at`.
pub fn legacy_next_run(
    sched_type: &str,
    recurrence: Option<&str>,
    run_at: Option<&str>,
    now: DateTime<Local>,
) -> Option<String> {
    if sched_type == "once" {
        return run_at.map(str::to_string);
    }
    let rec = recurrence.unwrap_or("daily");
    let run_at = run_at.unwrap_or("");
    let tail_time = |s: &str| -> (u32, u32) {
        s.len()
            .checked_sub(5)
            .and_then(|i| s.get(i..))
            .and_then(parse_time)
            .unwrap_or((9, 0))
    };
    let (h, m) = tail_time(run_at);
    let next = match rec {
        "hourly" => {
            let mut t = resolve_local(now.date_naive().and_hms_opt(now.hour(), m, 0)?)?;
            if t <= now {
                t += ChronoDuration::hours(1);
            }
            t
        }
        "weekly" => {
            let wd = run_at
                .split(':')
                .next()
                .and_then(|p| p.parse::<u32>().ok())
                .and_then(weekday_from_mon0);
            let time = run_at
                .split_once(':')
                .map(|(_, rest)| tail_time(rest))
                .unwrap_or((h, m));
            match wd {
                Some(wd) => ScheduleExpr::Weekly {
                    weekday: wd,
                    hour: time.0,
                    minute: time.1,
                }
                .next_run_after(now)?,
                None => ScheduleExpr::Daily { hour: h, minute: m }.next_run_after(now)?,
            }
        }
        "monthly" => {
            let day = run_at
                .split(':')
                .next()
                .and_then(|p| p.parse::<u32>().ok())
                .filter(|d| (1..=28).contains(d));
            let time = run_at
                .split_once(':')
                .map(|(_, rest)| tail_time(rest))
                .unwrap_or((h, m));
            match day {
                Some(day) => ScheduleExpr::Monthly {
                    day,
                    hour: time.0,
                    minute: time.1,
                }
                .next_run_after(now)?,
                None => ScheduleExpr::Daily { hour: h, minute: m }.next_run_after(now)?,
            }
        }
        // "daily" and anything unrecognized: Python defaults recurrence to
        // daily-at-time (this is create-path defaulting, NOT the re-arm
        // fallback that caused the accepts-garbage incident — schedule_expr
        // garbage is rejected at parse, upstream of here).
        _ => ScheduleExpr::Daily { hour: h, minute: m }.next_run_after(now)?,
    };
    Some(fmt_minute(next))
}

fn weekday_from_mon0(n: u32) -> Option<Weekday> {
    Some(match n {
        0 => Weekday::Mon,
        1 => Weekday::Tue,
        2 => Weekday::Wed,
        3 => Weekday::Thu,
        4 => Weekday::Fri,
        5 => Weekday::Sat,
        6 => Weekday::Sun,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// AMUX-2679: skip ONE occurrence
// ---------------------------------------------------------------------------

/// The `next_run` a schedule should carry once the PENDING occurrence is
/// skipped — i.e. the occurrence strictly after the one currently armed.
/// `None` means "cannot be computed", which the API turns into a 400 rather
/// than guessing.
///
/// # This is python's `_skip_next_run`, confirmed against the code and not the
/// button's name
///
/// The base is the row's CURRENT `next_run`, never `now`. That is what makes
/// Skip mean "drop the next fire and resume the cadence" instead of "pause for
/// one interval from now": for `daily at 9am` pressed at 14:00, python bases on
/// tomorrow-09:00 and yields the day after at 09:00, so the 9am slot is kept.
/// Basing on `now` would have silently rewritten the cadence to 14:00 — a
/// different feature wearing the same label.
///
/// Skip records nothing else: no run row (nothing ran), no `last_run` bump
/// (the scheduler did not act on the row), no `run_count`. The audit row is
/// this port's addition — python left the one mutation that moves a fire time
/// unattributed, which is the AMUX-1812 shape.
///
/// # Where this is deliberately BETTER than python
///
/// Python re-implemented the grammar here as a second, shorter parser, and the
/// two disagree: `_skip_next_run` never learned `every morning`, `every
/// evening`, `every night`, or the bare `daily`/`weekly`/`monthly`-by-name
/// forms unless `recurrence` also happened to say so — those rows parse fine
/// for FIRING and returned `None` here, so Skip answered 400 on a schedule that
/// was running normally. Parsing with the same [`ScheduleExpr`] the fire loop
/// uses removes the second grammar entirely: whatever can fire can be skipped,
/// by construction. The legacy `recurrence` tail below is python's, kept for
/// rows that predate `schedule_expr`.
pub fn skip_next_run(s: &DurableSchedule) -> Option<String> {
    let base = parse_minute(s.str_field("next_run"))?;
    // A parseable expr is authoritative — same parser as the fire loop, so
    // "fires" and "can be skipped" cannot drift apart.
    if let Some(expr) = s.schedule_expr() {
        if let Ok(parsed) = ScheduleExpr::parse(expr) {
            return parsed.next_run_after(base).map(fmt_minute);
        }
    }
    // Legacy rows: no schedule_expr, cadence lives in `recurrence` (python's
    // tail). Anything unrecognised returns None ON PURPOSE — the `+1 day`
    // catch-all python once had here is the filter-that-matches-everything
    // shape, and it silently re-armed "every 3 potatoes" as a daily schedule.
    let next = match s.str_field("recurrence").to_ascii_lowercase().as_str() {
        "hourly" => base + ChronoDuration::hours(1),
        "weekly" => base + ChronoDuration::weeks(1),
        "monthly" => add_one_month(base)?,
        "daily" => base + ChronoDuration::days(1),
        _ => return None,
    };
    Some(fmt_minute(next))
}

/// Same calendar month + 1, clamping the day to that month's length (python's
/// `min(base.day, calendar.monthrange(...)[1])`) so Jan 31 -> Feb 28/29 rather
/// than failing or overflowing into March.
fn add_one_month(base: DateTime<Local>) -> Option<DateTime<Local>> {
    let (y, mo) = if base.month() == 12 {
        (base.year() + 1, 1)
    } else {
        (base.year(), base.month() + 1)
    };
    let last = days_in_month(y, mo)?;
    let date = NaiveDate::from_ymd_opt(y, mo, base.day().min(last))?;
    at_local_time(date, base.hour(), base.minute())
}

fn days_in_month(y: i32, mo: u32) -> Option<u32> {
    let (ny, nmo) = if mo == 12 { (y + 1, 1) } else { (y, mo + 1) };
    Some(NaiveDate::from_ymd_opt(ny, nmo, 1)?.pred_opt()?.day())
}

// ---------------------------------------------------------------------------
// The production deliverer (AMUX-2647)
// ---------------------------------------------------------------------------

/// How long a `kind=shell` command may run before it is killed. Python's
/// `subprocess.run(..., timeout=600)`.
pub const SHELL_TIMEOUT_S: u64 = 600;

/// The longest a goal check may ask for. Four hours: GS-12's checker reads
/// 51 rows in 25 minutes and over two hours under load (2026-11-27).
pub const GOAL_CHECK_TIMEOUT_MAX_S: u64 = 4 * 3600;

/// How long one run of this schedule may take. Every shell schedule gets
/// [`SHELL_TIMEOUT_S`], except a goal check (`managed_by = goal-check`),
/// which honours its lane's `AMUX_GOAL_CHECK_TIMEOUT_S` as the checker did
/// before it became a schedule (75cd5d17f). Without that, GS-12's checks were
/// killed at 600s and every all-rows verdict would read unknown.
pub fn shell_timeout_for(managed_by: &str, session: &str) -> u64 {
    let process = crate::environment::process("AMUX_GOAL_CHECK_TIMEOUT_S");
    shell_timeout_in(&crate::config::amux_home(), managed_by, session, process.as_deref())
}

/// [`shell_timeout_for`] over an explicit home and process value.
fn shell_timeout_in(home: &std::path::Path, managed_by: &str, session: &str, process_value: Option<&str>) -> u64 {
    if managed_by != "goal-check" || session.trim().is_empty() {
        return SHELL_TIMEOUT_S;
    }
    let raw = crate::environment::resolve_in(
        home,
        crate::environment::Scope::Lane(session),
        "AMUX_GOAL_CHECK_TIMEOUT_S",
        process_value,
    )
    .map(|r| r.value);
    match raw.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        None => SHELL_TIMEOUT_S,
        Some(v) => match v.parse::<f64>() {
            Ok(n) if n.is_finite() && n >= 1.0 => (n.ceil() as u64).min(GOAL_CHECK_TIMEOUT_MAX_S),
            _ => {
                tracing::warn!(session = %session, value = %v, verdict = "goal_check_timeout_unparsed", measured = true, n_considered = 1,
                    "AMUX_GOAL_CHECK_TIMEOUT_S is not a number of seconds; the goal check runs under the default shell timeout");
                SHELL_TIMEOUT_S
            }
        },
    }
}

/// The lane's own scope env (global, then its groups, then the worker file,
/// later layers winning) for a goal-check run, so a checker reads the same
/// settings its worker does (for example GS12_ROWS). Other shell schedules
/// keep the server's environment.
fn goal_check_lane_env(managed_by: &str, session: &str) -> Vec<(String, String)> {
    goal_check_lane_env_in(&crate::config::amux_home(), managed_by, session)
}

fn goal_check_lane_env_in(home: &std::path::Path, managed_by: &str, session: &str) -> Vec<(String, String)> {
    if managed_by != "goal-check" || session.trim().is_empty() {
        return Vec::new();
    }
    let mut merged: Vec<(String, String)> = Vec::new();
    for path in crate::environment::scope_env_layers(home, session) {
        let f = crate::api::session_verbs::EnvFile::load(&path);
        for k in f.keys() {
            if let Some(v) = f.get(&k) {
                merged.retain(|(have, _)| have != &k);
                merged.push((k, v.to_string()));
            }
        }
    }
    merged
}

/// `/bin/bash -o pipefail -c <cmd>` in a process group of its own, so a run
/// that times out can be stopped whole. `kill_on_drop` alone kills only this
/// bash: SCHED-783's `bash "$R" | tail -60` kept running after its 600s
/// timeout (2026-10-22 04:00), finished at 04:15 and quarantined a file under
/// a run already reported failed.
pub(crate) fn shell_schedule_command(cmd: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("/bin/bash");
    // A check piped into tail must report the check's failure.
    command.args(["-o", "pipefail", "-c"]).arg(cmd).env_remove("TMUX").env_remove("TMUX_PANE");
    super::shell_detached::no_gcloud_file_log(&mut command);
    command.process_group(0);
    command
}


/// How much of a shell run's output the run ROW keeps (AMUX-5241). The full
/// stream is in `~/.amux/shell-runs/<schedule>/`; the row keeps enough to read a
/// failure from `/api/schedules/runs` without opening a file.
pub const SHELL_OUTPUT_TAIL_BYTES: usize = 4096;
/// How much combined output is held in memory while the run is live, so the
/// tail survives noise filtering. Older bytes are counted, not kept.
const SHELL_COMBINED_KEEP: usize = 64 * 1024;

/// The rc files a login or interactive shell sources before the command runs.
const SHELL_STARTUP_FILES: &[&str] = &[
    ".bash_profile",
    ".bashrc",
    ".bash_login",
    ".profile",
    ".zshrc",
    ".zprofile",
    ".zshenv",
    ".zlogin",
];

/// Is this line a shell-startup complaint rather than the command's output?
///
/// SCHED-494's command is `bash -lc "..."`, so a login shell sources
/// ~/.bash_profile first and prints "/Users/owner/.bash_profile: line 32:
/// /Users/owner/google-cloud-sdk/path.bash.inc: No such file or directory" to
/// stderr on EVERY run. The note kept stderr's head, so three hours of preflight
/// failures all read as that one line (AMUX-5241). The command owns `-l`, so
/// the spawn cannot drop it; the fix is to recognise the noise.
///
/// Narrow on purpose: the line must START with a path ending in a known rc
/// file, followed by bash's `: line N:` or zsh's `:N:`. A command that prints
/// the word ".bashrc" in its own output is not matched.
pub fn is_shell_startup_noise(line: &str) -> bool {
    let line = line.trim_start_matches(['-']).trim_start();
    let line = line
        .strip_prefix("bash: ")
        .or_else(|| line.strip_prefix("zsh: "))
        .unwrap_or(line);
    if !(line.starts_with('/') || line.starts_with('~')) {
        return false;
    }
    let Some(colon) = line.find(':') else {
        return false;
    };
    let (path, rest) = (&line[..colon], &line[colon + 1..]);
    if !SHELL_STARTUP_FILES
        .iter()
        .any(|f| path.ends_with(&format!("/{f}")))
    {
        return false;
    }
    let rest = rest.strip_prefix(" line ").unwrap_or(rest);
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && rest[digits..].starts_with(':')
}

/// The run row's `output_tail`: the last `max` bytes of combined output with
/// startup noise removed. Every cut is SAID in the text (no silent caps): the
/// number of noise lines dropped and whether earlier output was truncated.
pub fn shell_output_tail(raw: &[u8], dropped_front: usize, max: usize) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut noise = 0usize;
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| {
            let n = is_shell_startup_noise(l);
            noise += n as usize;
            !n
        })
        .collect();
    let body = kept.join("\n");
    let body = body.trim_end();
    let mut truncated = dropped_front > 0;
    let body = if body.len() > max {
        truncated = true;
        let mut start = body.len() - max;
        while !body.is_char_boundary(start) {
            start += 1;
        }
        // Start on a line boundary when one is near, so the first line is whole.
        match body[start..].find('\n') {
            Some(nl) if nl < 200 => &body[start + nl + 1..],
            _ => &body[start..],
        }
    } else {
        body
    };
    let mut out = String::new();
    if truncated {
        out.push_str("[earlier output not kept here; full log under ~/.amux/shell-runs/]\n");
    }
    if noise > 0 {
        out.push_str(&format!("[{noise} shell-startup noise line(s) removed]\n"));
    }
    out.push_str(body);
    out
}

/// The note's failure excerpt: the END of the filtered output, because that is
/// where a failing command says why. The old code kept stderr's HEAD, which for
/// a `bash -lc` command is the login noise.
fn failure_excerpt(stdout: &str, stderr: &str, code: i32, chars: usize) -> String {
    let clean = |t: &str| -> String {
        t.lines()
            .filter(|l| !is_shell_startup_noise(l))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string()
    };
    let (e, o) = (clean(stderr), clean(stdout));
    let raw = if !e.is_empty() { e } else { o };
    let n = raw.chars().count();
    let raw: String = if n <= chars {
        raw
    } else {
        raw.chars().skip(n - chars).collect()
    };
    if raw.is_empty() {
        format!("exit {code}")
    } else {
        format!("exit {code}: {raw}")
    }
}

/// Result of atomically claiming a manual shell run. A second tap while the
/// first process is alive returns the existing row instead of launching the
/// same side effect twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellRunClaim {
    Started { run_id: i64, ran_at: i64 },
    AlreadyRunning { run_id: i64, ran_at: i64 },
}

impl ShellRunClaim {
    pub fn run_id(self) -> i64 {
        match self {
            Self::Started { run_id, .. } | Self::AlreadyRunning { run_id, .. } => run_id,
        }
    }

    pub fn ran_at(self) -> i64 {
        match self {
            Self::Started { ran_at, .. } | Self::AlreadyRunning { ran_at, .. } => ran_at,
        }
    }

    pub fn started(self) -> bool {
        matches!(self, Self::Started { .. })
    }
}

/// Where a shell run's output goes: `~/.amux/shell-runs/<schedule>/<start_ms>.log`.
/// Keeps the newest `SHELL_RUN_LOGS_KEPT` per schedule. `None` if the dir
/// cannot be made (the run still happens; only the live view is lost).
pub const SHELL_RUN_LOGS_KEPT: usize = 30;
pub const SHELL_RUN_LOG_CAP: u64 = 2 * 1024 * 1024;
pub fn shell_runs_dir(schedule_id: &str) -> std::path::PathBuf {
    let safe: String = schedule_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    crate::config::amux_home().join("shell-runs").join(safe)
}
/// Append-only, size-capped writer; silently inert when there is no file.
pub(crate) struct ShellRunLog { f: Option<std::fs::File>, written: u64, capped: bool }
impl ShellRunLog {
    /// Start the log empty (a fresh run, or an adopted one rebuilt from its raw output).
    pub(crate) fn create(p: Option<&std::path::Path>) -> Self {
        if let Some(p) = p { let _ = std::fs::write(p, b""); }
        Self::open(p)
    }
    pub(crate) fn open(p: Option<&std::path::Path>) -> Self {
        let f = p.and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
        let written = f.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
        Self { f, written, capped: false }
    }
    pub(crate) fn write(&mut self, b: &[u8]) {
        use std::io::Write;
        let Some(f) = self.f.as_mut() else { return };
        if self.written >= SHELL_RUN_LOG_CAP {
            if !self.capped { let _ = f.write_all(b"\n[output past 2 MB not kept]\n"); self.capped = true; }
            return;
        }
        let _ = f.write_all(b);
        self.written += b.len() as u64;
    }
}

/// Create the durable `running` row before a long shell process starts.
///
/// This is one transaction with the overlap lookup. UI-only button disabling
/// cannot stop the same user pressing Run Now in another tab, which produced
/// four concurrent SCHED-173 signup ticks on 2026-09-03. A recent running row
/// is the cross-tab/process lock and the visible progress record at once.
/// A one-off run by hand is done, as a scheduled fire makes it (enabled=0 and
/// a one-shot reason). mixpeek-meta-worker, 12-12: SCHED-4241 (the owner's
/// 8:30 report) was run by hand at 13:32:47Z because it had not fired, stayed
/// due, and fired again on its own at 13:35:32Z, so the report posted twice.
/// True when it consumed the row; a recurring or already-done row is untouched.
pub fn consume_once_on_manual_run(conn: &Connection, schedule_id: &str, now: i64) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE schedules SET enabled=0, updated=?1, disabled_reason=?3 \
         WHERE id=?2 AND sched_type='once' AND COALESCE(enabled,1)=1",
        rusqlite::params![now, schedule_id,
            format!("one-shot: run by hand at {}", fmt_minute(Local::now()))],
    )?;
    if n > 0 {
        tracing::info!(schedule = schedule_id, measured = true, n_considered = 1,
            verdict = "once_consumed_by_manual_run", "a one-off run by hand is done; it will not fire again at its time");
    }
    Ok(n > 0)
}

pub fn claim_manual_shell_run(
    conn: &Connection,
    schedule_id: &str,
    source: &str,
) -> rusqlite::Result<ShellRunClaim> {
    claim_shell_run(conn, schedule_id, source, false)
}

/// [`claim_manual_shell_run`], and for an event-triggered run (`per_event`)
/// a run of its own even while another is in flight.
///
/// The overlap lock exists so a second Run now tap attaches to the run already
/// going instead of repeating its side effect. An event is not a repeat: the
/// subscription engine already deduped it (dedupe key and cooldown), so a
/// DIFFERENT event arriving while the first one's run is still going is a new
/// occurrence. Attaching it to the running row dropped it: the run handler
/// answered 202 "attached to the existing run", the fire read `triggered`, and
/// the second event's command never ran (two workers deleted back to back
/// cleaned up only the first, 2026-12-15). Each event now gets its own row; a
/// hook that must not overlap itself serializes inside its script (`flock`).
pub fn claim_shell_run(
    conn: &Connection,
    schedule_id: &str,
    source: &str,
    per_event: bool,
) -> rusqlite::Result<ShellRunClaim> {
    let now = chrono::Utc::now().timestamp();
    // A goal check may run longer than the default (shell_timeout_for), and a
    // Run now pressed during it must not mark that live run as dead.
    let (managed_by, session): (String, String) = conn
        .query_row(
            "SELECT COALESCE(managed_by, ''), COALESCE(session, '') FROM schedules WHERE id=?1",
            [schedule_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or_default();
    let stale_before = now - shell_timeout_for(&managed_by, &session) as i64 - 30;
    conn.execute(
        "UPDATE schedule_runs
         SET status='error', note='server stopped or the shell timeout elapsed before a result was recorded',
             delivery='shell', submission=NULL
         WHERE schedule_id=?1 AND status='running' AND ran_at < ?2",
        rusqlite::params![schedule_id, stale_before],
    )?;
    let existing = match conn.query_row(
        "SELECT id, ran_at FROM schedule_runs
         WHERE schedule_id=?1 AND status='running' AND ran_at >= ?2
         ORDER BY id DESC LIMIT 1",
        rusqlite::params![schedule_id, stale_before],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    ) {
        Ok(row) => Some(row),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e),
    };
    match existing {
        Some((run_id, ran_at)) if !per_event => return Ok(ShellRunClaim::AlreadyRunning { run_id, ran_at }),
        Some((run_id, _)) => {
            tracing::info!(schedule = schedule_id, source, overlaps_run = run_id, measured = true, n_considered = 1,
                verdict = "schedule_event_run_overlaps",
                "an event-triggered shell run started while another run of the same schedule is going");
        }
        None => {}
    }

    let source: String = source.chars().take(64).collect();
    conn.execute(
        "INSERT INTO schedule_runs
             (schedule_id, ran_at, status, note, source, delivery, submission)
         VALUES (?1, ?2, 'running', 'started on host; result pending', ?3, 'shell', NULL)",
        rusqlite::params![schedule_id, now, source],
    )?;
    let run_id = conn.last_insert_rowid();
    emit_run_event(conn, run_id, false);
    conn.execute(
        "UPDATE schedules SET run_count=COALESCE(run_count,0)+1, last_run=?1, updated=?1
         WHERE id=?2",
        rusqlite::params![now, schedule_id],
    )?;
    consume_once_on_manual_run(conn, schedule_id, now)?;
    Ok(ShellRunClaim::Started {
        run_id,
        ran_at: now,
    })
}

/// Replace a manual shell run's provisional row with its actual exit verdict.
pub fn finish_manual_shell_run(
    conn: &Connection,
    run_id: i64,
    outcome: &RunOutcome,
) -> rusqlite::Result<usize> {
    let note = outcome
        .note()
        .map(|s| s.chars().take(500).collect::<String>());
    let n = conn.execute(
        "UPDATE schedule_runs SET status=?1, note=?2, delivery=?3, submission=?4,
                exit_code=?6, output_tail=?7
         WHERE id=?5 AND status='running'",
        rusqlite::params![
            outcome.status(),
            note,
            outcome.delivery(),
            outcome.submission(),
            run_id,
            outcome.shell_output().map(|o| o.exit_code),
            outcome.shell_output().map(|o| o.tail.as_str()),
        ],
    )?;
    // AF-648 parity: cron fires and record_run stamp the schedule row with the
    // latest outcome; a manual Run did not, so a passing rerun of SCHED-646
    // (2026-10-18) left the schedule reading last_delivery=error beside a
    // green run row and failure_streak 0.
    if n > 0 {
        emit_run_event(conn, run_id, true);
        conn.execute(
            "UPDATE schedules SET last_delivery=?1, last_refusal_reason=?2
             WHERE id=(SELECT schedule_id FROM schedule_runs WHERE id=?3)",
            rusqlite::params![outcome.status(), outcome.refusal_reason(), run_id],
        )?;
        tracing::info!(run_id, status = outcome.status(), measured = true, n_considered = 1,
            verdict = "manual_shell_run_outcome_stamped",
            "manual shell run finished; its outcome is stamped on the schedule row");
    }
    Ok(n)
}

/// Replace a cron fire's provisional row with what delivery actually did (AF-515).
///
/// Guarded on `status='running'` so it cannot overwrite a row a reconciler has
/// already failed, and cannot resurrect one another path finished. Returns the
/// rows updated: 0 means the row disappeared OR was already finalized. The
/// caller inserts only when it disappeared; reconciliation is never duplicated.
pub fn finish_cron_run(
    conn: &Connection,
    run_id: i64,
    outcome: &RunOutcome,
    extra_note: Option<&str>,
) -> rusqlite::Result<usize> {
    let note: Option<String> = match (extra_note.filter(|s| !s.is_empty()), outcome.note()) {
        (Some(a), Some(b)) => Some(format!("{a} · {b}")),
        (Some(a), None) => Some(a.to_string()),
        (None, b) => b,
    }
    .map(|s| s.chars().take(500).collect());
    conn.execute(
        "UPDATE schedule_runs SET status=?1, note=?2, delivery=?3, submission=?4, \
                exit_code=?6, output_tail=?7, queue_id=?8 \
         WHERE id=?5 AND status='running'",
        rusqlite::params![
            outcome.status(),
            note,
            outcome.delivery(),
            outcome.submission(),
            run_id,
            outcome.shell_output().map(|o| o.exit_code),
            outcome.shell_output().map(|o| o.tail.as_str()),
            // The cron path finishes its provisional row here, not through
            // insert_run, so the queue id has to be written here too (0102;
            // SCHED-544's 05:02Z fire stayed `queued` without it).
            outcome.queue_id(),
        ],
    )
    .inspect(|n| {
        if *n > 0 {
            emit_run_event(conn, run_id, true);
        }
    })
}

/// A cron fire's provisional row cannot survive the process that was delivering
/// it (AF-515). Reconcile on startup, so a restart mid-delivery leaves a row
/// saying what is actually known — the fire happened, the outcome is not — and
/// never a permanent `running`.
///
/// Distinguished from the shell reconciler by `delivery IS NULL`: a provisional
/// cron row has no delivery verdict yet, a shell row is stamped `'shell'` at
/// insert. Without that, one reconciler would claim the other's rows.
pub fn fail_orphaned_cron_runs(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE schedule_runs \
         SET status='interrupted', \
             note='interrupted: server restarted before this fire recorded a delivery outcome', \
             delivery='unknown', submission=NULL \
         WHERE status='running' AND delivery IS NULL",
        [],
    )
}

/// A provisional manual shell row cannot survive the server process that owns
/// its child. Reconcile those rows on scheduler startup so a restart never
/// leaves a permanent yellow "running" dot.
pub fn fail_orphaned_manual_shell_runs(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE schedule_runs
         SET status='interrupted', note='interrupted: server restarted before the shell result was recorded',
             delivery='shell', submission=NULL
         WHERE status='running' AND delivery='shell'",
        [],
    )
}

/// A running shell row a starting server takes over instead of failing.
#[derive(Debug)]
pub struct ShellAdoption {
    pub run_id: i64,
    pub schedule_id: String,
    /// A cron fire's row (finished by `finish_cron_run`), not a Run-now row.
    pub cron: bool,
    /// The provisional row's note, kept beside the outcome for a cron row.
    pub note: Option<String>,
    pub files: super::shell_detached::RunFiles,
    pub meta: super::shell_detached::RunMeta,
    /// The exit code was already on disk: it ended while no server watched.
    pub finished_while_down: bool,
}

/// What [`reconcile_shell_runs_at_startup`] decided.
#[derive(Debug, Default)]
pub struct ShellReconcile {
    pub adopted: Vec<ShellAdoption>,
    /// Rows marked interrupted: no files, or a dead process with no exit code.
    pub lost: Vec<(i64, String)>,
    /// Rows this same process is still watching (the loop restarted in-process).
    pub watched: Vec<(i64, String)>,
}

/// THE STARTUP SWEEP FOR SHELL RUNS (cicd-two-minutes item 1). A shell run is
/// a detached process with its result in files (shell_detached.rs), so a
/// `running` shell row at startup is usually NOT lost: if its process is alive
/// or its exit code is on disk, adopt it and record the real result. Only a
/// row whose process is gone with no exit code, or that has no run files at
/// all, is marked `interrupted`. Covers Run-now rows (`delivery='shell'`) and
/// cron fires of shell schedules (`delivery IS NULL`, schedule `kind='shell'`);
/// cron rows of tmux schedules stay with [`fail_orphaned_cron_runs`].
///
/// An adopted cron row is stamped `delivery='shell'` so the cron reconciler,
/// which runs after this, leaves it alone.
pub fn reconcile_shell_runs_at_startup(conn: &Connection) -> rusqlite::Result<ShellReconcile> {
    let rows: Vec<(i64, String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT r.id, r.schedule_id, r.delivery, r.note FROM schedule_runs r
             LEFT JOIN schedules s ON s.id = r.schedule_id
             WHERE r.status='running'
               AND (r.delivery='shell' OR (r.delivery IS NULL AND s.kind='shell'))
             ORDER BY r.id",
        )?;
        let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        it.collect::<rusqlite::Result<_>>()?
    };
    let mut out = ShellReconcile::default();
    for (run_id, schedule_id, delivery, note) in rows {
        let cron = delivery.is_none();
        if super::shell_detached::is_watched(run_id) {
            if cron {
                conn.execute("UPDATE schedule_runs SET delivery='shell' WHERE id=?1 AND status='running'", [run_id])?;
            }
            out.watched.push((run_id, schedule_id));
            continue;
        }
        match super::shell_detached::inspect(&shell_runs_dir(&schedule_id), run_id) {
            Some(found) => {
                if cron {
                    conn.execute("UPDATE schedule_runs SET delivery='shell' WHERE id=?1 AND status='running'", [run_id])?;
                }
                tracing::info!(run_id, schedule = %schedule_id, pid = ?found.pid, exit_code = ?found.rc,
                    attempt = found.meta.attempt, measured = true, n_considered = 1, verdict = "shell_run_adopted",
                    "startup: a shell run survived the restart; this server records its result");
                out.adopted.push(ShellAdoption {
                    run_id,
                    schedule_id,
                    cron,
                    note: note.filter(|n| cron && n != "fired; delivery pending"),
                    finished_while_down: found.rc.is_some(),
                    files: found.files,
                    meta: found.meta,
                });
            }
            None => {
                conn.execute(
                    "UPDATE schedule_runs
                     SET status='interrupted', note='interrupted: the shell run''s process ended during a server restart without recording an exit code',
                         delivery='shell', submission=NULL
                     WHERE id=?1 AND status='running'",
                    [run_id],
                )?;
                tracing::warn!(run_id, schedule = %schedule_id, measured = true, n_considered = 1, verdict = "shell_run_lost",
                    "startup: a shell run's process is gone with no exit code (or it left no run files); recorded interrupted");
                out.lost.push((run_id, schedule_id));
            }
        }
    }
    tracing::info!(adopted = out.adopted.len(), lost = out.lost.len(), watched = out.watched.len(),
        measured = true, n_considered = out.adopted.len() + out.lost.len() + out.watched.len(),
        verdict = "shell_runs_reconciled_at_startup",
        "startup: shell runs in flight at the restart were adopted, or recorded lost when their process was gone");
    Ok(out)
}

/// Remove the leftovers of shell runs nobody waits on, AFTER the startup
/// reconcile's write has committed (disk and server RCA, 12-05). It used to run
/// inside that write: a read of every run file under ~/.amux/shell-runs (802
/// schedule dirs, ~14,000 entries) on a loaded disk held the store's one writer
/// for 101 s after a restart, and every request that writes waited behind it,
/// which the dashboard read as "the server is unreachable". The caller runs it
/// before the scheduler's first tick, so no new run's files exist yet.
pub fn sweep_after_reconcile(keep: &[i64]) -> usize {
    let t0 = std::time::Instant::now();
    let root = crate::config::amux_home().join("shell-runs");
    // What the sweep looked at, so a sweep that removed nothing still reads as
    // run (land review F1): the schedule folders under the root.
    let considered = std::fs::read_dir(&root).map(|d| d.count()).unwrap_or(0);
    let swept = super::shell_detached::sweep_leftovers(&root, keep);
    tracing::info!(swept, elapsed_ms = t0.elapsed().as_millis() as u64, measured = true, n_considered = considered,
        verdict = "shell_runs_swept_at_startup",
        "startup: leftover shell-run files swept, outside the store's write");
    swept
}

/// Record an adopted shell run's real result on its row, once. Guarded on
/// `status='running'` by both finish functions, so a row another path already
/// finished is never overwritten. Returns the rows updated.
pub fn finish_adopted_shell_run(conn: &Connection, a: &ShellAdoption, outcome: &RunOutcome) -> rusqlite::Result<usize> {
    if !a.cron {
        return finish_manual_shell_run(conn, a.run_id, outcome);
    }
    let n = finish_cron_run(conn, a.run_id, outcome, a.note.as_deref())?;
    if n > 0 {
        conn.execute(
            "UPDATE schedules SET last_delivery=?1, last_refusal_reason=?2 WHERE id=?3",
            rusqlite::params![outcome.status(), outcome.refusal_reason(), a.schedule_id],
        )?;
    }
    Ok(n)
}

/// Watch an adopted run to its end and record it. A deliverer that cannot
/// adopt (a test stub) records the row lost rather than leaving it running.
pub async fn complete_adopted_shell_run(store: SharedStore, deliverer: std::sync::Arc<dyn Deliverer>, a: ShellAdoption) {
    let sched = store.read().ok().and_then(|c| get_schedule(&c, &a.schedule_id).ok().flatten());
    let outcome = match &sched {
        Some(s) => deliverer.adopt_shell(s, a.files.clone(), a.meta.clone()).await,
        None => None,
    }
    .unwrap_or_else(|| RunOutcome::Failed {
        reason: "interrupted: the server restarted and this run could not be adopted".into(),
    });
    let status = outcome.status();
    let for_notice = outcome.clone();
    let (run_id, sid, finished_while_down) = (a.run_id, a.schedule_id.clone(), a.finished_while_down);
    let files = a.files.clone();
    let res = store
        .write_async(move |conn| {
            let n = finish_adopted_shell_run(conn, &a, &outcome)?;
            Ok(WriteOutcome {
                applied: n > 0,
                events: vec![PendingEvent {
                    entity_type: EntityType::Schedule,
                    entity_id: a.schedule_id.clone(),
                    mutation: MutationKind::Updated,
                    payload: None,
                }],
            })
        })
        .await;
    match res {
        Ok(r) => {
            files.remove_all_but_log();
            tracing::info!(run_id, schedule = %sid, status, recorded = r.applied, finished_while_down,
                measured = true, n_considered = 1, verdict = "shell_run_adopted_recorded",
                "an adopted shell run's real result is on its row");
            if r.applied {
                if let Some(s) = &sched {
                    super::schedule_failure::on_run_outcome(&store, s, &for_notice, "cron-rs").await;
                }
            }
        }
        Err(e) => tracing::error!(run_id, schedule = %sid, error = %e, verdict = "shell_run_adopted_unrecorded",
            measured = true, n_considered = 1, "could not record an adopted shell run's result"),
    }
}

/// Delivers through the REAL send path.
///
/// Two kinds, one type: `kind=shell` runs the command as a subprocess and
/// `kind=tmux` (everything else, and the default) hands it to the target
/// session via [`crate::api::session_verbs::deliver_automated`]. Neither branch
/// can produce a status the other could — a shell exit code is not a delivery
/// verdict and vice versa — which is the point of returning [`RunOutcome`]
/// rather than a bool.
pub struct LiveDeliverer {
    state: crate::api::AppState,
}

impl LiveDeliverer {
    pub fn new(state: crate::api::AppState) -> Self {
        LiveDeliverer { state }
    }

    /// Python's `_run_schedule` shell branch: run it, then map the exit code
    /// through `exit_actions`. An unmapped non-zero exit is an error; a mapped
    /// `noop`/`log` is not, and the ACTION is stamped into the note — an
    /// alert-dispatched run that reads identically to a generic failure is why
    /// mvs-infra concluded dispatch was bypassed when it had run (rule 4).
    async fn run_shell(&self, sched: &DurableSchedule) -> RunOutcome {
        self.run_shell_from(sched, None).await
    }

    /// Finish a shell run a previous server process started: watch it to its
    /// end (or read the exit code it already wrote), then map it through the
    /// schedule's `exit_actions` exactly as a run this process started is.
    pub async fn adopt_shell_run(&self, sched: &DurableSchedule, files: super::shell_detached::RunFiles, meta: super::shell_detached::RunMeta) -> RunOutcome {
        self.run_shell_from(sched, Some((files, meta))).await
    }

    async fn run_shell_from(
        &self,
        sched: &DurableSchedule,
        adopted: Option<(super::shell_detached::RunFiles, super::shell_detached::RunMeta)>,
    ) -> RunOutcome {
        use super::shell_detached as det;
        let command = sched.str_field("command").to_string();
        if adopted.is_none() && command.trim().is_empty() {
            return RunOutcome::Refused {
                reason: "shell schedule has no command".into(),
            };
        }
        let actions: Map<String, Value> =
            serde_json::from_str::<Value>(sched.str_field("exit_actions"))
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();

        // OUTPUT IS STREAMED TO A FILE AS IT IS PRODUCED (The owner 2026-09-25:
        // "i need to be able to see it ... maybe there should be a shell tab
        // assigned to each worker"). Each run's stdout and stderr are copied,
        // redacted, to ~/.amux/shell-runs/<schedule>/<start_ms>.log, which the
        // worker's Shell tab tails.
        //
        // THE RUN OUTLIVES THIS PROCESS (cicd-two-minutes item 1). The child is
        // detached (its own session, output in files, exit code in a file), so
        // a deploy that restarts the server no longer kills it and no longer
        // has to wait for it: the next server adopts it (shell_detached.rs).
        let sched_id = sched.id().to_string();
        // The run speaks AS the schedule's owner. Without this a shell run had
        // no AMUX_SESSION, and the CLI's tmux fallback named whichever session
        // was most recently active: SCHED-550 (amux-helper's) sent 55 messages
        // stamped amux, canvas-app-use-cases, amux-app and gainz (2026-10-04).
        let owner = sched.str_field("session").trim().to_string();
        let managed_by = sched.str_field("managed_by").trim().to_string();
        let timeout_s = shell_timeout_for(&managed_by, &owner);
        let lane_env = std::sync::Arc::new(goal_check_lane_env(&managed_by, &owner));
        if timeout_s != SHELL_TIMEOUT_S || !lane_env.is_empty() {
            tracing::info!(schedule = %sched_id, session = %owner, timeout_s, lane_env_keys = lane_env.len(),
                verdict = "goal_check_run_scoped", measured = true, n_considered = 1,
                "goal-check run uses its lane's timeout and environment");
        }
        // The owner's vault secrets (AMUX-5375), resolved at every run so a
        // rotation applies to the next fire. They go into the child's
        // environment, never argv, and are masked out of every byte of output
        // amux stores, so a command that echoes one does not write it into
        // the run log or the run row. An unowned schedule gets none: it is no
        // worker's, so no worker's grant covers it.
        let vault_vals: std::sync::Arc<Vec<(String, String)>> = std::sync::Arc::new(if owner.is_empty() {
            Vec::new()
        } else {
            match crate::api::vault_secrets::deliver(
                &crate::config::amux_home(),
                &owner,
                crate::api::vault_secrets::DeliveryPath::ShellSchedule,
            ) {
                Ok(d) => d.values,
                Err(error) => {
                    tracing::warn!(schedule = %sched_id, session = %owner, %error, measured = false, n_considered = 0,
                        verdict = "vault_delivery_failed",
                        "vault: a shell schedule runs without its owner's secrets (AMUX-5375)");
                    Vec::new()
                }
            }
        });
        // A run fired by an event gets it as AMUX_EVENT (the event view as
        // JSON) and AMUX_EVENT_TYPE. A clock or manual fire sets neither.
        let event_env: std::sync::Arc<Vec<(String, String)>> = std::sync::Arc::new(
            crate::api::schedule_trigger::event_of(sched)
                .map(|ev| {
                    vec![
                        ("AMUX_EVENT".to_string(), ev.to_string()),
                        ("AMUX_EVENT_TYPE".to_string(), ev.get("type").and_then(Value::as_str).unwrap_or("").to_string()),
                    ]
                })
                .unwrap_or_default(),
        );
        let run_id = adopted.as_ref().and_then(|(_, m)| m.run_id).or_else(det::current_run_id);
        // One attempt: spawn it (or take over the adopted one) and watch it.
        let run_once = |cmd: String, attempt: u32, adopt: Option<(det::RunFiles, det::RunMeta)>| {
            let sid = sched_id.clone();
            let owner = owner.clone();
            let vault_vals = vault_vals.clone();
            let lane_env = lane_env.clone();
            let event_env = event_env.clone();
            async move {
                let _in_flight = ShellRunInFlight::enter(&sid);
                let _watched = det::Watched::enter(run_id);
                let (files, meta, proc, mut log) = match adopt {
                    Some((files, meta)) => {
                        // Rebuild the log from the raw files when they are
                        // still there; otherwise keep what the old process wrote.
                        let raw_kept = files.stdout().exists() || files.stderr().exists();
                        let log = if raw_kept { ShellRunLog::create(Some(&files.log())) } else { ShellRunLog::open(Some(&files.log())) };
                        let pid = files.read_pid().unwrap_or(0);
                        (files, meta, det::Proc::Pid(pid), log)
                    }
                    None => {
                        let files = det::new_run_files(&shell_runs_dir(&sid), SHELL_RUN_LOGS_KEPT)
                            .ok_or_else(|| format!("could not create {}", shell_runs_dir(&sid).display()))?;
                        let mut command = det::detached_command(&cmd, &files)
                            .map_err(|e| format!("could not prepare the run's output files: {e}"))?;
                        // The lane's env first, so the owner's secrets and the
                        // run identity set below win over a same-named key.
                        for (k, v) in lane_env.iter() {
                            command.env(k, v);
                        }
                        for (k, v) in vault_vals.iter() {
                            command.env(k, v);
                        }
                        for (k, v) in event_env.iter() {
                            command.env(k, v);
                        }
                        if owner.is_empty() {
                            command.env_remove("AMUX_SESSION");
                        } else {
                            command.env("AMUX_SESSION", &owner);
                        }
                        // Its own worker token for the life of the run (rule
                        // 10). Kept on disk past this process, so an adopted
                        // run keeps its identity; removed when it is recorded.
                        let token = (!owner.is_empty())
                            .then(|| crate::api::worker_identity::mint_run(&crate::config::amux_home(), &owner))
                            .flatten();
                        match &token {
                            Some(t) => { command.env(crate::api::worker_identity::TOKEN_ENV, &t.value); }
                            None => { command.env_remove(crate::api::worker_identity::TOKEN_ENV); }
                        }
                        let meta = det::RunMeta {
                            run_id,
                            schedule_id: sid.clone(),
                            started_ms: chrono::Utc::now().timestamp_millis(),
                            attempt,
                            token_path: token.map(|t| t.keep()),
                        };
                        if let Err(e) = files.write_meta(&meta) {
                            // Unadoptable but still runnable: say so, and run.
                            tracing::warn!(schedule = %sid, error = %e, verdict = "shell_run_meta_unwritten", measured = true, n_considered = 1,
                                "shell run starts without its meta file; a restart during it will record it lost");
                        }
                        let log = ShellRunLog::create(Some(&files.log()));
                        let child = match command.spawn() {
                            Ok(c) => c,
                            Err(e) => {
                                if let Some(t) = &meta.token_path { let _ = std::fs::remove_file(t); }
                                files.remove_all_but_log();
                                return Err(format!("could not spawn /bin/bash: {e}"));
                            }
                        };
                        (files, meta, det::Proc::Child(child), log)
                    }
                };
                let end = det::watch(&files, meta.started_ms, proc, vault_vals.clone(), &mut log, timeout_s,
                    SHELL_COMBINED_KEEP, SHELL_OUTPUT_TAIL_BYTES).await;
                if let Some(t) = &meta.token_path {
                    let _ = std::fs::remove_file(t);
                }
                // Raw output may hold a vault value; the redacted log stays.
                files.remove_raw();
                if run_id.is_none() {
                    files.remove_all_but_log();
                }
                if !vault_vals.is_empty() {
                    // A value split across two reads escaped the per-chunk
                    // mask; one pass over the whole file catches it.
                    if let Ok(bytes) = std::fs::read(files.log()) {
                        let clean = crate::api::vault_secrets::redact_bytes(&bytes, &vault_vals);
                        if clean != bytes {
                            let _ = std::fs::write(files.log(), clean);
                        }
                    }
                }
                match end {
                    det::WatchEnd::Exited(code, o, e, tail) => Ok::<_, String>((code, o, e, tail)),
                    det::WatchEnd::TimedOut => {
                        tracing::warn!(schedule = %sid, verdict = "shell_schedule_timed_out_group_killed", measured = true, n_considered = 1,
                            "shell schedule timed out after {timeout_s}s; killed its whole process group, so nothing it started keeps running");
                        Err(format!("timed out after {timeout_s}s"))
                    }
                    det::WatchEnd::Vanished => {
                        tracing::warn!(schedule = %sid, verdict = "shell_run_lost", measured = true, n_considered = 1,
                            "shell run's process ended without writing an exit code");
                        Err("the run's process ended without recording an exit code".into())
                    }
                }
            }
        };

        let first_attempt = adopted.as_ref().map(|(_, m)| m.attempt).unwrap_or(1);
        let (mut code, mut stdout, mut stderr, mut tail) = match run_once(command.clone(), first_attempt, adopted).await {
            Ok(t) => t,
            Err(e) => return RunOutcome::Failed { reason: e },
        };
        let mut act = actions
            .get(&code.to_string())
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if first_attempt >= 2 {
            // Adopted the retry of `retry_once_then_alert`: the first attempt
            // already failed, so this one decides alert or noop.
            act = if code != 0 { "alert".into() } else { "noop".into() };
        } else if act == "retry_once_then_alert" && code != 0 {
            match run_once(command, 2, None).await {
                Ok(t) => {
                    (code, stdout, stderr, tail) = t;
                    act = if code != 0 {
                        "alert".into()
                    } else {
                        "noop".into()
                    };
                }
                Err(e) => return RunOutcome::Failed { reason: e },
            }
        }
        let reason = |s: usize| -> String { failure_excerpt(&stdout, &stderr, code, s) };
        let output = Some(ShellOutput {
            exit_code: code,
            tail: tail.clone(),
        });
        tracing::info!(
            schedule = %sched.id(),
            exit_code = code,
            tail_bytes = tail.len(),
            verdict = if code == 0 { "shell_run_output_recorded" } else { "shell_run_failed_output_recorded" },
            "shell schedule finished; exit code and filtered output tail stored on the run row (AMUX-5241)"
        );
        // `wake`: the run's stdout is a message for the schedule's own lane
        // (scripts/wake-watch.py prints one and exits 10 when a watched file or
        // CI run fires). Delivered like a tmux schedule's command, so it reaches
        // an isolated lane as that lane's own schedule and is refused for a
        // paused, archived or unregistered one.
        if act == "wake" {
            return self.shell_wake(sched, code, &stdout, &vault_vals, output).await;
        }
        if act == "alert" || (act.is_empty() && code != 0 && !actions.is_empty()) {
            let why = reason(400);
            // `why` already leads with "exit N"; keep the action tag beside it.
            let detail = why
                .strip_prefix(&format!("exit {code}"))
                .unwrap_or(&why)
                .trim_start_matches(':')
                .trim_start()
                .to_string();
            // The owning worker is told by `schedule_failure::on_run_outcome`
            // once the run is recorded, for this and every other failure.
            return RunOutcome::ShellError {
                note: format!(
                    "exit {code} [{}] {detail}",
                    if act.is_empty() {
                        "alert-default"
                    } else {
                        &act
                    }
                ),
                output,
            };
        }
        if act == "noop" || act == "log" || (!actions.is_empty() && code == 0) {
            let body: String = stdout.chars().take(400).collect();
            return RunOutcome::ShellOk {
                note: Some(format!(
                    "exit {code} [{}] {body}",
                    if act.is_empty() { "ok" } else { &act }
                )),
                output,
            };
        }
        if code != 0 {
            return RunOutcome::ShellError {
                note: reason(480),
                output,
            };
        }
        RunOutcome::ShellOk {
            note: Some(stdout.chars().take(480).collect::<String>())
                .filter(|s| !s.trim().is_empty()),
            output,
        }
    }
}

impl LiveDeliverer {
    /// Deliver a `wake` run's stdout to the schedule's own lane, retrying a
    /// failed (not refused) delivery up to [`shell_wake_attempts`] times. This
    /// is the only retry layer on the path: the script that printed the text
    /// has already closed the watch, so it never re-sends.
    async fn shell_wake(&self, sched: &DurableSchedule, code: i32, stdout: &str, vault: &[(String, String)], output: Option<ShellOutput>) -> RunOutcome {
        let session = sched.str_field("session").trim().to_string();
        let text = match shell_wake_text(&session, stdout, vault) {
            Ok(t) => t,
            Err(why) => {
                tracing::warn!(schedule = %sched.id(), session = %session, exit_code = code, measured = true, n_considered = 1,
                    verdict = "shell_wake_unsendable", why = %why, "wake exit action had nothing it could deliver");
                return RunOutcome::ShellError { note: format!("exit {code} [wake] {why}"), output };
            }
        };
        // `:wake`: each wake is a distinct message, never folded into the last (AF-1047).
        let guard = format!("sched:{}{}", sched.id(), crate::api::session_verbs::WAKE_GUARD_SUFFIX);
        let started = std::time::Instant::now();
        let (d, attempts) = shell_wake_with_retry(shell_wake_attempts(), std::time::Duration::from_secs(shell_wake_backoff_s()), || {
            crate::api::session_verbs::deliver_automated(&self.state, &session, &text, &guard)
        })
        .await;
        let outcome = shell_wake_outcome(d);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let verdict = match &outcome {
            RunOutcome::Delivered { .. } => "shell_wake_delivered",
            RunOutcome::Queued { .. } => "shell_wake_queued",
            RunOutcome::Refused { .. } => "shell_wake_refused",
            _ => "shell_wake_failed",
        };
        if matches!(outcome, RunOutcome::Delivered { .. } | RunOutcome::Queued { .. }) {
            tracing::info!(schedule = %sched.id(), session = %session, exit_code = code, attempts, elapsed_ms, chars = text.chars().count(),
                status = outcome.status(), measured = true, n_considered = 1, verdict, "wake exit action delivered the run's output to its lane");
        } else {
            tracing::warn!(schedule = %sched.id(), session = %session, exit_code = code, attempts, elapsed_ms, status = outcome.status(),
                measured = true, n_considered = 1, verdict, outcome = ?outcome, "wake exit action could not deliver the run's output to its lane");
        }
        if let RunOutcome::Delivered { .. } = &outcome {
            let origin = schedule_message_origin(sched.str_field("title"), sched.id(), "wake");
            crate::api::session_verbs::cmd_hist_record_schedule(&self.state, &session, &text, &origin).await;
        }
        outcome
    }
}

/// Characters of a wake run's stdout delivered; the rest is cut with a marker.
pub const SHELL_WAKE_MAX_CHARS: usize = 4000;

/// Delivery attempts for one wake run (`AMUX_SHELL_WAKE_ATTEMPTS`, 1..=5, default 3).
pub fn shell_wake_attempts() -> u32 {
    std::env::var("AMUX_SHELL_WAKE_ATTEMPTS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(3u32).clamp(1, 5)
}

/// Seconds between wake delivery attempts (`AMUX_SHELL_WAKE_BACKOFF_S`, 0..=30, default 5).
pub fn shell_wake_backoff_s() -> u64 {
    std::env::var("AMUX_SHELL_WAKE_BACKOFF_S").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(5u64).min(30)
}

/// The message a wake run delivers, or why there is none.
///
/// The text goes into a lane's prompt, so it is masked with the run's vault
/// values (`[vault:KEY]`) HERE, at the delivery boundary, with the redactor the
/// run log uses. `run_shell` already masks the stdout it returns; this does not
/// rely on that, so a later change to how stdout is captured cannot put a vault
/// value into a prompt.
pub fn shell_wake_text(session: &str, stdout: &str, vault: &[(String, String)]) -> Result<String, String> {
    if session.trim().is_empty() {
        return Err("the schedule has no session to wake".into());
    }
    let masked = crate::api::vault_secrets::redact(stdout, vault);
    let t = masked.trim();
    if t.is_empty() {
        return Err("the run printed nothing to deliver".into());
    }
    if t.chars().count() <= SHELL_WAKE_MAX_CHARS {
        return Ok(t.to_string());
    }
    let cut: String = t.chars().take(SHELL_WAKE_MAX_CHARS).collect();
    Ok(format!("{cut}\n[cut at {SHELL_WAKE_MAX_CHARS} chars; the full output is in this schedule's Shell tab]"))
}

/// Is this delivery a failure worth another attempt? A refusal is a policy
/// answer (paused, archived, unregistered) and a queued one is pending, so
/// neither is retried.
pub(crate) fn shell_wake_retryable(d: &crate::api::session_verbs::AutoDelivery) -> bool {
    !d.refused && d.queue_id.is_none() && d.submitted == Some(false)
}

/// Run `attempt` until it is not retryable or `max` attempts are spent.
/// Returns the last delivery and how many attempts were made.
pub(crate) async fn shell_wake_with_retry<F, Fut>(
    max: u32,
    backoff: std::time::Duration,
    mut attempt: F,
) -> (crate::api::session_verbs::AutoDelivery, u32)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = crate::api::session_verbs::AutoDelivery>,
{
    let max = max.max(1);
    let mut n = 0;
    loop {
        n += 1;
        let d = attempt().await;
        if !shell_wake_retryable(&d) || n >= max {
            return (d, n);
        }
        tracing::warn!(attempt = n, max, measured = true, n_considered = 1, verdict = "shell_wake_retry",
            message = %d.message, "wake delivery failed; retrying");
        tokio::time::sleep(backoff).await;
    }
}

/// The run outcome for a wake delivery, mapped exactly as a tmux fire maps it.
pub(crate) fn shell_wake_outcome(d: crate::api::session_verbs::AutoDelivery) -> RunOutcome {
    if d.refused {
        return RunOutcome::Refused { reason: format!("[wake] {}", d.message) };
    }
    if let Some(queue_id) = d.queue_id {
        return RunOutcome::Queued { queue_id, detail: format!("[wake] {}", d.message) };
    }
    match d.submitted {
        Some(false) => RunOutcome::Failed { reason: format!("[wake] {}", d.message) },
        _ => RunOutcome::Delivered { submission: d.submission.to_string(), detail: format!("[wake] {}", d.message) },
    }
}

/// The text a session actually receives.
///
/// An off-cadence fire is prefixed with WHY, in the delivered text itself.
/// Recording it only on the run row was not enough: a session lives in its
/// terminal, and there a manual tap is byte-identical to the 9am cron fire, so
/// "read the tag" means "poll an endpoint you have no reason to poll"
/// (AMUX-1998). Cron fires are left untouched — they are the overwhelming
/// majority and nothing about them is ambiguous.
pub fn delivered_text(command: &str, source: &str) -> String {
    if source.is_empty() || source == "cron" || source == "cron-rs" {
        return command.to_string();
    }
    let why = if let Some(t) = source.strip_prefix("event:") {
        format!("[amux] Fired by the event {t}, not the clock. The event is at the end of this message.")
    } else if let Some(who) = source.strip_prefix("manual:") {
        format!(
            "[amux] Run-now, triggered by {} just now — NOT the scheduled fire. Treat this as an \
             active ask for a fresh look, not a duplicate to decline.",
            if who.is_empty() { "someone" } else { who }
        )
    } else {
        format!("[amux] Off-cadence fire ({source}) — not the scheduled cron fire.")
    };
    format!("{why}\n\n{command}")
}

/// Messages origin for a confirmed schedule delivery. The id is always
/// present even when titles collide, and remains a plain `SCHED-N` token that
/// the dashboard linkifier can open.
pub fn schedule_message_origin(title: &str, id: &str, source: &str) -> String {
    let title = if title.is_empty() { id } else { title };
    if source == "cron-rs" {
        format!("[{id}] {title}")
    } else {
        format!("[{id}] [{source}] {title}")
    }
}

/// Does the background reserve gate a fire from this `source`?
///
/// Extracted so the rule is testable without a live usage probe — `deliver`
/// asks the network, this asks the string, and the string is the whole
/// decision (owner, 2026-08-26: "if i manually send a scheduler to run now it
/// should override this").
///
/// `manual:` WITH THE PREFIX. `run_now` builds `format!("manual:{by}")` so the
/// row carries who tapped it, and `delivered_text` already reads it that way.
/// An `== "manual"` check matches nothing and leaves run-now gated exactly as
/// before — a silent no-op that reads as a fix, which is why this has a test
/// over the REAL source strings rather than invented ones.
pub fn reserve_applies_to(source: &str) -> bool {
    !source.starts_with("manual:")
}

#[async_trait::async_trait]
impl Deliverer for LiveDeliverer {
    async fn adopt_shell(
        &self,
        sched: &DurableSchedule,
        files: super::shell_detached::RunFiles,
        meta: super::shell_detached::RunMeta,
    ) -> Option<RunOutcome> {
        Some(self.adopt_shell_run(sched, files, meta).await)
    }

    async fn deliver(&self, sched: &DurableSchedule, source: &str) -> RunOutcome {
        // Inspect the full command before a long brief becomes a pointer.
        // Adoption of an already-running shell never calls deliver again.
        crate::api::owner_direction::review_schedule(&self.state, sched.str_field("session").trim(),
            sched.id(), sched.str_field("command")).await;
        if sched.str_field("kind") == "shell" {
            // NOT GATED BY THE RESERVE, and the exemption is the point: a shell
            // schedule wakes no model turn, so it consumes none of the plan
            // window the reserve protects. Gating it would stop work that costs
            // the human nothing — the same distinction AF-216's kind_note and
            // AMUX-3546's cadence note both draw.
            return self.run_shell(sched).await;
        }
        // THE BACKGROUND RESERVE (AMUX-3545). The owner's call: 30%, so a tmux
        // schedule stops firing once the plan window is 70% used.
        //
        // PAUSE, NOT THROTTLE. A throttle spreads the same total spend over more
        // time and still arrives at zero; the customer's complaint was never
        // that background work was fast, it was that it left nothing. The
        // schedule keeps its next_run and fires normally once the window rolls.
        //
        // Refused, not Err: nothing is broken, and a failure count would make a
        // working reserve look like an outage.
        // A MANUAL RUN-NOW IS NOT BACKGROUND WORK (owner, 2026-08-26: "if i
        // manually send a scheduler to run now it should override this").
        //
        // The reserve protects the human's plan window FROM AUTOMATION — its own
        // note says so: "Background work stops here so a prompt you type still
        // has room; direct sends are never gated." Pressing Run now IS the human
        // spending their own reserve, deliberately, on a thing they chose. amux
        // refusing that is amux deciding something that is the human's to decide
        // (ethos rule 8), and it does it at exactly the moment they most want
        // control — the window is nearly full and they are picking what the last
        // of it goes on.
        //
        // The discriminator already existed and was already threaded here.
        // `source` is the same field AMUX-0032 added because a manual run and a
        // cron fire were byte-identical rows and a session read three Run-now
        // taps as the scheduler re-firing. It was recorded for the audit trail
        // and never read for a decision. This is the decision it was for.
        //
        // Scheduled (cron) fires stay gated: nobody typed those.
        //
        // `manual:` with the PREFIX, not an equality check: `run_now` builds
        // `format!("manual:{by}")` so the row carries WHO tapped it, and
        // `delivered_text` two hundred lines up already reads it that way
        // (`source.strip_prefix("manual:")`). An `== "manual"` here would have
        // matched nothing and left the reserve gating run-now exactly as before
        // — a silent no-op that reads as a fix.
        if reserve_applies_to(source) && crate::api::usage::background_should_pause_now().await {
            return RunOutcome::Refused {
                reason: crate::api::usage::reserve_pause_note("schedule"),
            };
        }
        let command = sched.str_field("command").trim().to_string();
        if command.is_empty() {
            return RunOutcome::Refused {
                reason: "schedule has no command to deliver".into(),
            };
        }

        // Fan-out path: treat the command as priorities and call the launch endpoint
        if sched.i64_field("fan_out", 0) != 0 {
            tracing::warn!(schedule=%sched.id(), measured=true, n_considered=1,
                verdict="retired_fan_out_refused", "use Projects for decomposed work");
            return RunOutcome::Refused {
                reason: "Fan-out schedules are retired; use Projects".into(),
            };
        }

        // Wake economics (schedule_wake.rs): a goal-continuation fire obeys the
        // goal keeper's rules, a long brief becomes a pointer while unchanged,
        // and held receipts ride along instead of waking the worker themselves.
        if let Some(reason) = super::schedule_wake::goal_gate(&self.state, sched, source).await {
            return RunOutcome::Refused { reason };
        }
        let session = sched.str_field("session").to_string();
        let brief = super::schedule_wake::brief(
            &super::schedule_wake::briefs_dir(),
            sched.id(),
            &session,
            &command,
            source,
            super::schedule_wake::brief_min_chars(),
        );
        let home = crate::api::session_verbs::home();
        // A fire by an event carries the event, after the prompt (schedule_trigger.rs).
        let base = super::schedule_wake::with_when_output(&brief.text, sched);
        let base = match crate::api::schedule_trigger::event_of(sched) {
            Some(ev) => format!("{base}\n\n{}", crate::api::schedule_trigger::prompt_block(ev)),
            None => base,
        };
        let (text, carried) = super::receipts::attach(&home, &session, &delivered_text(&base, source));
        let d = crate::api::session_verbs::deliver_automated(
            &self.state,
            &session,
            &text,
            &format!("sched:{}", sched.id()),
        )
        .await;
        if d.refused {
            return RunOutcome::Refused { reason: d.message };
        }
        if d.submitted != Some(false) {
            super::schedule_wake::brief_delivered(&brief);
            super::receipts::consume(&home, &session, carried);
            if super::schedule_wake::is_goal_continuation(sched.str_field("title"), &command) {
                super::goal_keeper::note_wake(
                    &session,
                    crate::config::now_f64(),
                    &format!("sched:{}", sched.id()),
                );
            }
        }
        if let Some(queue_id) = d.queue_id {
            return RunOutcome::Queued {
                queue_id,
                detail: d.message,
            };
        }
        // `ok` is not "delivered" — read the SUBMISSION verdict. `Some(false)`
        // is the AMUX-2629 specimen: the keys landed and Claude Code never took
        // the message, which the old code would have written down as `ok`.
        match d.submitted {
            Some(false) => RunOutcome::Failed { reason: d.message },
            _ => {
                // Record it in Messages history so a peek shows scheduled
                // commands distinctly. The exact schedule id is part of the
                // origin so the row is clickable and the health audit can
                // prove this specific delivered run produced a message rather
                // than guessing from a possibly-duplicated title.
                let origin = schedule_message_origin(sched.str_field("title"), sched.id(), source);
                crate::api::session_verbs::cmd_hist_record_schedule(
                    &self.state,
                    &session,
                    &text,
                    &origin,
                )
                .await;
                RunOutcome::Delivered {
                    submission: d.submission.to_string(),
                    detail: d.message,
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The shadow/firing loop
// ---------------------------------------------------------------------------

/// What one tick did — returned so tests (and logs) verify behavior instead
/// of inferring it from silence.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TickReport {
    pub due: usize,
    pub fired: usize,
    /// Started asynchronously; completion is reported by its durable run row.
    pub dispatched: usize,
    pub shadowed: usize,
    /// Due schedules whose shadow event was already journaled for this
    /// occurrence (in-memory dedupe hit).
    pub deduped: usize,
    pub errors: usize,
    /// Due fires held back because the host was critical. They stay due
    /// (`next_run` untouched) and fire on a later tick.
    pub deferred: usize,
}

/// One scheduler pass. `firing=false` is SHADOW MODE (see module docs):
/// journal-only, no `schedules`/`schedule_runs` writes. `shadow_seen` is
/// the (schedule id -> next_run string) dedupe map; in-memory by design —
/// after a restart at most one duplicate shadow event per due schedule is
/// journaled, which the Phase 11 diff tolerates.
pub async fn scheduler_tick(
    store: &SharedStore,
    firing: bool,
    policy: MissedRunPolicy,
    shadow_seen: &mut HashMap<String, String>,
    deliverer: &dyn Deliverer,
) -> anyhow::Result<TickReport> {
    scheduler_tick_inner(store, firing, policy, shadow_seen, deliverer, None).await
}

/// Runs of each kind (shell, prompt) the scheduler starts at once.
const DISPATCH_SLOTS: usize = 4;
/// Slots beyond DISPATCH_SLOTS that only a one-off (`once`) schedule may take.
/// A one-off names a time, and a recurring run comes back on its next
/// occurrence. mixpeek-meta-worker, 12-12: SCHED-4212 (once 10:05Z) and
/// SCHED-4241 (the owner's 8:30 report, once 13:30Z) waited behind four
/// recurring shell runs and ran only when started by hand.
const ONE_OFF_RESERVE: usize = 2;
/// A due schedule still waiting this many minutes past its time logs
/// schedule_overdue once, so a missed one-off is a WARN, not a silence.
const OVERDUE_WARN_MIN: i64 = 5;

/// Production dispatch is bounded independently for shell and provider jobs.
/// One slow shell must not consume the provider slots or stop future ticks.
#[derive(Default)]
struct FireDispatch {
    tasks: tokio::task::JoinSet<anyhow::Result<bool>>,
    active: HashMap<tokio::task::Id, (String, bool)>,
    /// Runs admitted as critical. They pass the cap, so they do not count
    /// against it either: twelve critical runs held "all 4 shell slots" on
    /// 12-12 while only four ordinary ones could ever start.
    critical: std::collections::HashSet<tokio::task::Id>,
    /// Runs admitted as one-offs. They fill the ONE_OFF_RESERVE first, so they
    /// take an ordinary slot only when the reserve is full (land review F1:
    /// counting them in the ordinary pool held a recurring run back while an
    /// ordinary slot stood free).
    one_off: std::collections::HashSet<tokio::task::Id>,
}

impl FireDispatch {
    fn reap(&mut self) {
        while let Some(result) = self.tasks.try_join_next_with_id() {
            let (id, verdict) = match result {
                Ok((id, result)) => (id, result.map(|fired| if fired { "finished" } else { "raced" })),
                Err(e) => (e.id(), Err(anyhow::anyhow!(e))),
            };
            self.critical.remove(&id);
            self.one_off.remove(&id);
            let schedule = self.active.remove(&id).map(|(id, _)| id).unwrap_or_default();
            match verdict {
                Ok(verdict) => tracing::info!(schedule, verdict, measured = true, n_considered = 1,
                    "scheduler dispatch completed; durable result recorded"),
                Err(e) => tracing::warn!(schedule, error = %e, verdict = "schedule_dispatch_failed",
                    "scheduler dispatch failed; provisional receipt remains authoritative"),
            }
        }
    }

    #[cfg(test)]
    fn admit(&self, id: &str, shell: bool) -> bool {
        self.admit_why(id, shell, false, false).is_none()
    }

    /// None when `id` may start now; else why it waits. A `critical` shell
    /// schedule passes the slot cap (it still never runs twice at once), and a
    /// `one_off` may also take the ONE_OFF_RESERVE slots past it.
    /// mixpeek-meta-worker, 12-10: SCHED-3727, `every 1m` shell, fired every
    /// 3-5 minutes while four other shell runs held the slots, and the tick
    /// only bumped a count, so nothing on the row or in the log named it.
    fn admit_why(&self, id: &str, shell: bool, critical: bool, one_off: bool) -> Option<String> {
        if self.active.values().any(|(active, _)| active == id) {
            return Some("its previous run is still going".into());
        }
        let busy: Vec<&str> = self.active.iter()
            .filter(|(task, (_, kind))| *kind == shell && !self.critical.contains(*task))
            .map(|(_, (i, _))| i.as_str()).collect();
        let one_offs = self.active.iter()
            .filter(|(task, (_, kind))| *kind == shell && self.one_off.contains(*task) && !self.critical.contains(*task))
            .count();
        // Ordinary slots in use: recurring runs, plus one-offs past the reserve.
        let ordinary = busy.len() - one_offs + one_offs.saturating_sub(ONE_OFF_RESERVE);
        if shell && critical || ordinary < DISPATCH_SLOTS || (one_off && one_offs < ONE_OFF_RESERVE) {
            return None;
        }
        let cap = DISPATCH_SLOTS + if one_off { ONE_OFF_RESERVE } else { 0 };
        Some(format!("all {cap} {} slots{} are running: {}", if shell { "shell" } else { "prompt" },
            if one_off { " (with the one-off reserve)" } else { "" }, busy.join(", ")))
    }
}

/// What lets a schedule marked `critical` past a critical host: `"shell"` for
/// a shell command, `"when"` for a prompt schedule whose wake condition runs
/// first. `None` for an unmarked row, and for a prompt schedule with no check
/// (a hand-edited row can hold the flag; it stays held like any other).
fn critical_gate(sched: &DurableSchedule) -> Option<&'static str> {
    if sched.raw.get("critical").and_then(Value::as_i64).unwrap_or(0) == 0 {
        return None;
    }
    if sched.str_field("kind") == "shell" {
        Some("shell")
    } else {
        super::schedule_wake::when_check_of(sched).map(|_| "when")
    }
}

async fn scheduler_tick_inner(
    store: &SharedStore,
    firing: bool,
    policy: MissedRunPolicy,
    shadow_seen: &mut HashMap<String, String>,
    deliverer: &dyn Deliverer,
    mut dispatch: Option<(&mut FireDispatch, std::sync::Arc<dyn Deliverer>)>,
) -> anyhow::Result<TickReport> {
    if let Some((queue, _)) = dispatch.as_mut() { queue.reap(); }
    let now = Local::now();
    let now_str = fmt_minute(now);
    let store_read = store.clone();
    let ns = now_str.clone();
    let due: Vec<DurableSchedule> = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store_read.read()?;
        Ok(due_schedules(&conn, &ns)?)
    })
    .await??;
    let due: Vec<DurableSchedule> = due
        .into_iter()
        .filter(|s| {
            let held = fall_back_held(s.str_field("next_run"), s.i64_field("last_run", 0), now);
            if held {
                tracing::info!(id = s.id(), next_run = s.str_field("next_run"), verdict = "schedule_fall_back_held", "schedule waits for the second occurrence of a repeated hour");
            }
            !held
        })
        .collect();

    let mut report = TickReport {
        due: due.len(),
        ..Default::default()
    };
    // One starved schedule per tick fires through a critical host (below).
    let mut floor_used = false;

    for sched in due {
        let id = sched.id().to_string();
        let due_at = sched.str_field("next_run").to_string();
        if !firing {
            if shadow_seen.get(&id) == Some(&due_at) {
                report.deduped += 1;
                continue;
            }
            // Journal-only write: no table rows change, but the event is a
            // real state change (the journal IS the artifact shadow mode
            // exists to produce), so applied=true is honest.
            let (eid, edue) = (id.clone(), due_at.clone());
            let res = store
                .write_async(move |_conn| {
                    Ok(WriteOutcome {
                        applied: true,
                        events: vec![PendingEvent {
                            entity_type: EntityType::Other("schedule_shadow".into()),
                            entity_id: eid,
                            // The occurrence rides IN the event so the Phase
                            // 11 diff never has to guess which fire this
                            // shadow corresponds to (ethos rule 4).
                            mutation: MutationKind::StatusChanged {
                                from: edue,
                                to: "would-fire".into(),
                            },
                            payload: None,
                        }],
                    })
                })
                .await;
            match res {
                Ok(_) => {
                    shadow_seen.insert(id, due_at);
                    report.shadowed += 1;
                }
                Err(e) => {
                    report.errors += 1;
                    tracing::warn!(schedule = %id, error = %e, "shadow event write failed");
                }
            }
            continue;
        }

        // HOST GUARD, BEFORE fire_one. fire_one advances next_run and records a
        // run inside its claim transaction before delivering, so a gate any
        // later would record a refused run instead of deferring one. Here the
        // row simply stays due. A deferral long enough to cross another
        // occurrence is reported by the existing missed-run note, honestly.
        //
        // A STARVATION FLOOR: on a host that stays critical (mixpeek-dev, a CI
        // box at about 13 load per core, 2026-11-23: 2,951 deferrals and 33 due
        // fired 0 in 3.5 hours, the lane keeper and account rotation included)
        // nothing would ever run again, and the busier the box the less it keeps
        // itself running. A schedule held past AMUX_HOST_DEFER_FLOOR_MIN (default
        // 30; 0 turns the floor off) fires anyway, ONE per tick, oldest first (the
        // due list is in next_run order), so load still sheds the rest.
        let floor = host_defer_floor_min();
        let held_min = minutes_overdue(&due_at, now);
        if !floor_used && floor > 0 && held_min.is_some_and(|m| m >= floor) && crate::runtime_jobs::host_guard::critical_now().is_some() {
            floor_used = true;
            tracing::warn!(schedule = %id, held_min = held_min.unwrap_or(0), floor_min = floor, measured = true, n_considered = 1,
                verdict = "host_pressure_floor_fire", "host is critical, but this schedule has waited past the floor; it fires (one per tick)");
        } else if let Some(gated_by) = critical_gate(&sched) {
            // CRITICAL: an opt-in for a finish-path watcher or a rare-event
            // trigger. A shell command has no model turn behind it; a prompt
            // schedule qualifies only with a `when` check, which runs on time
            // and lets the prompt through only when it passes (the API refuses
            // the flag on a prompt schedule without one). On a critical host it
            // fires on time and says so; on a calm one nothing is logged.
            if let Some(why) = crate::runtime_jobs::host_guard::critical_now() {
                tracing::warn!(schedule = %id, why = %why, gated_by, measured = true, n_considered = 1,
                    verdict = "host_pressure_critical_fire", "host is critical; this schedule is marked critical and fires anyway");
            }
        } else if !crate::runtime_jobs::host_guard::admit_automation("schedules") {
            report.deferred += 1;
            // A DEFERRAL IS STAMPED ON THE SCHEDULE (mxp-presales, 12-07:
            // SCHED-3156, a once shell step due 15:55Z, read enabled with no
            // run and no refusal at 16:00Z; the tick logged "deferred=103" with
            // no ids). Once per due time, the row says why it waits and how it
            // gets out, so the API shows it; a later fire's record_run
            // overwrites the stamp.
            let key = format!("defer:{id}");
            if shadow_seen.get(&key) != Some(&due_at) {
                shadow_seen.insert(key, due_at.clone());
                let why = format!(
                    "deferred: the host is critical ({}); a held schedule fires after {floor} min, one per tick, oldest first; set critical=1 on a shell schedule that must run on time",
                    crate::runtime_jobs::host_guard::critical_now().unwrap_or_else(|| "automation paused".into())
                );
                let (wid, wwhy) = (id.clone(), why.clone());
                if let Err(e) = store
                    .write_async(move |c| {
                        c.execute(
                            "UPDATE schedules SET last_delivery='deferred', last_refusal_reason=?1 WHERE id=?2",
                            rusqlite::params![wwhy, wid],
                        )?;
                        Ok(WriteOutcome { applied: true, events: vec![] })
                    })
                    .await
                {
                    tracing::warn!(schedule = %id, error = %e, verdict = "schedule_host_deferred_unrecorded",
                        "a deferral reason could not be written to the schedule row");
                }
                tracing::info!(schedule = %id, due = %due_at, why = %why, measured = true, n_considered = 1,
                    verdict = "schedule_host_deferred", "a due schedule waits for host load; its row says why");
            }
            continue;
        }

        if let Some((queue, live)) = dispatch.as_mut() {
            let shell = sched.str_field("kind") == "shell";
            let critical = critical_gate(&sched) == Some("shell");
            let one_off = sched.str_field("sched_type") == "once";
            if let Some(why) = queue.admit_why(&id, shell, critical, one_off) {
                // A wait past OVERDUE_WARN_MIN is its own WARN, once per due time.
                let late = minutes_overdue(&due_at, now).unwrap_or(0);
                let okey = format!("overdue:{id}");
                if late >= OVERDUE_WARN_MIN && shadow_seen.get(&okey) != Some(&due_at) {
                    shadow_seen.insert(okey, due_at.clone());
                    tracing::warn!(schedule = %id, due = %due_at, late_min = late, one_off, why = %why, measured = true,
                        n_considered = 1, verdict = "schedule_overdue",
                        "a due schedule is still waiting for a slot past its time");
                }
                report.deferred += 1;
                // Once per due time: the row and the log say why it waits.
                let key = format!("slot:{id}");
                if shadow_seen.get(&key) != Some(&due_at) {
                    shadow_seen.insert(key, due_at.clone());
                    let reason = format!("waiting for a dispatch slot: {why}; set critical=1 on a shell schedule that must run on time");
                    let (wid, wwhy) = (id.clone(), reason.clone());
                    if let Err(e) = store
                        .write_async(move |c| {
                            c.execute(
                                "UPDATE schedules SET last_delivery='deferred', last_refusal_reason=?1 WHERE id=?2",
                                rusqlite::params![wwhy, wid],
                            )?;
                            Ok(WriteOutcome { applied: true, events: vec![] })
                        })
                        .await
                    {
                        tracing::warn!(schedule = %id, error = %e, verdict = "schedule_slot_wait_unrecorded",
                            "a slot wait could not be written to the schedule row");
                    }
                    tracing::warn!(schedule = %id, due = %due_at, why = %why, measured = true, n_considered = 1,
                        verdict = "schedule_waiting_for_slot", "a due schedule waits for a dispatch slot; its row says why");
                }
                continue;
            }
            let owned_store = store.clone();
            let owned_deliverer = live.clone();
            let owned_id = id.clone();
            let task = queue.tasks.spawn(async move {
                fire_recorded(&owned_store, owned_deliverer.as_ref(), &owned_id, now, policy).await
            });
            if shell && critical {
                queue.critical.insert(task.id());
            } else if one_off {
                queue.one_off.insert(task.id());
            }
            queue.active.insert(task.id(), (id.clone(), shell));
            report.dispatched += 1;
            tracing::info!(schedule = %id, shell, verdict = "schedule_dispatched",
                measured = true, n_considered = 1, "due schedule dispatched without blocking the next tick");
            continue;
        }
        match fire_recorded(store, deliverer, &id, now, policy).await {
            Ok(true) => report.fired += 1,
            Ok(false) => {},
            Err(_) => report.errors += 1,
        }
    }
    Ok(report)
}

/// Preserve the same poison-entry receipt in synchronous and dispatched paths.
async fn fire_recorded(
    store: &SharedStore,
    deliverer: &dyn Deliverer,
    id: &str,
    now: DateTime<Local>,
    policy: MissedRunPolicy,
) -> anyhow::Result<bool> {
    use futures::FutureExt;
    // Governance PR 13: the creator must still have authority over the worker
    // this fires as. `report` fires and counts; `enforce` pauses and asks.
    if crate::api::schedule_authority::gate(store, id).await == crate::api::schedule_authority::Gate::Paused {
        return Ok(false);
    }
    // A firing is an origin: it starts its own trace, and everything the
    // delivery records (the message row, the worker's trace file) descends
    // from it (api/trace.rs).
    let trace = crate::api::trace::TraceCtx::mint(format!("schedule:{id}"));
    let fire = crate::api::trace::CURRENT.scope(trace.clone(), fire_one(store, deliverer, id, now, policy));
    let result = std::panic::AssertUnwindSafe(fire)
        .catch_unwind().await.unwrap_or_else(|_| {
            tracing::warn!(schedule = id, verdict = "schedule_consumer_panicked",
                measured = true, n_considered = 1, "schedule consumer panicked; outcome remains unknown");
            Err(anyhow::anyhow!("schedule consumer panicked; delivery outcome unknown"))
        });
    // The firing is the root of its trace: record it, so the delivery that
    // descends from it has a parent in the ledger rather than an orphan span.
    if !matches!(result, Ok(false)) && crate::api::trace::enabled() {
        let ev = crate::api::ledger::Event {
            event_id: format!("sched:{id}:{}", trace.span_id),
            ts_ms: chrono::Utc::now().timestamp_millis(),
            kind: "schedule".into(),
            actor: "policy:scheduler".into(),
            authority: Some("schedule".into()),
            action: Some("fire".into()),
            resource: Some(format!("schedule:{id}")),
            decision: Some(if result.is_ok() { "allowed" } else { "failed" }.into()),
            outcome: Some(if result.is_ok() { "fired" } else { "failed" }.into()),
            trace_id: Some(trace.trace_id.clone()),
            span_id: Some(trace.span_id.clone()),
            trace_source: Some(crate::api::trace::MINTED.into()),
            ..Default::default()
        };
        if let Err(e) = store.write_async(move |conn| {
            crate::api::ledger::append(conn, &ev);
            Ok(WriteOutcome { applied: false, events: vec![] })
        }).await {
            tracing::warn!(error = %e, verdict = "ledger_append_failed", "the schedule fire was not recorded in the ledger");
        }
    }
    if let Err(e) = &result {
        tracing::warn!(schedule = id, error = %e, "fire failed");
        let eid = id.to_owned();
        let bump = fmt_minute(now + ChronoDuration::minutes(15));
        let emsg: String = format!("fire aborted: {e}").chars().take(500).collect();
        store.write_async(move |conn| {
            let finalized = conn.execute(
                "UPDATE schedule_runs SET status='error', note=?1, delivery='unknown', submission=NULL                  WHERE schedule_id=?2 AND source='cron-rs' AND status='running'",
                rusqlite::params![emsg, eid])?;
            if finalized == 0 {
                insert_run(conn, &eid, chrono::Utc::now().timestamp(),
                    &RunOutcome::Failed { reason: emsg }, "cron-rs", None)?;
            }
            conn.execute("UPDATE schedules SET next_run=?1, updated=?2 WHERE id=?3",
                rusqlite::params![bump, chrono::Utc::now().timestamp(), eid])?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).await?;
        let (rid, reason) = (id.to_string(), format!("fire aborted: {e}"));
        if let Ok(Some(sched)) = store.read_async(move |c| Ok(get_schedule(c, &rid)?)).await {
            super::schedule_failure::on_run_outcome(store, &sched, &RunOutcome::Failed { reason }, "cron-rs").await;
        }
    }
    result
}

/// What the claim transaction handed back: the row we won, and one note per
/// occurrence it owes a run row for.
struct Claim {
    sched: DurableSchedule,
    notes: Vec<Option<String>>,
    /// AF-515: the `schedule_runs` row inserted for each occurrence INSIDE the
    /// claim transaction, so the fire is on record before delivery is
    /// attempted. RECORD updates these by id instead of inserting.
    run_ids: Vec<i64>,
    /// The claim disabled the row because this was its last fire (a one-shot,
    /// or a bound reached). A reserve refusal re-arms exactly these.
    ended_by_claim: bool,
    /// The `disabled_reason` that claim wrote. A re-arm re-enables only a row
    /// still disabled for this reason and not locked by the owner: a row
    /// something else disabled in between (the owner, a failure streak, a
    /// retired worker) stays off (implicit state machines inventory #13).
    claim_reason: String,
}

/// Fire one due schedule: CLAIM the occurrence, DELIVER outside the write
/// lock, then RECORD what delivery actually did. Returns Ok(false) when the
/// row was no longer due at claim time (deleted, disabled, or its next_run
/// moved — i.e. someone else got there first; skipping is the safe answer).
///
/// The three-phase shape is forced by the fix (AMUX-2647): delivery is tmux
/// I/O that can block for seconds, and the old single-transaction fire could
/// not perform it — which is precisely why it wrote `ok` for a fire that never
/// left the server. Doing it inside the writer thread would instead hold the
/// single write lock across every send on the fleet.
///
/// The failure window is deliberate and points the safe way: if the process
/// dies between CLAIM and RECORD, the occurrence is consumed and its run row is
/// missing — a fire that is unrecorded rather than one that fires twice. A
/// missing row is visible (the run history has a hole against `run_count`); a
/// double delivery is not undoable.
pub(crate) async fn fire_one(
    store: &SharedStore,
    deliverer: &dyn Deliverer,
    id: &str,
    now: DateTime<Local>,
    policy: MissedRunPolicy,
) -> anyhow::Result<bool> {
    let id = id.to_string();
    let now_str = fmt_minute(now);
    let slot: std::sync::Arc<std::sync::Mutex<Option<Claim>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot_w = slot.clone();
    // A claim that only applied a lifecycle bound (ended the row, or moved its
    // first fire to `not_before`) commits without firing.
    let bound_only = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let bound_only_w = bound_only.clone();
    let reply = store
        .write_async(move |conn| {
            let Some(sched) = get_schedule(conn, &id)? else {
                return Ok(WriteOutcome {
                    applied: false,
                    events: vec![],
                });
            };
            let stored_next = sched.str_field("next_run").to_string();
            if sched.is_deleted()
                || !sched.enabled()
                || stored_next.is_empty()
                || stored_next.as_str() > now_str.as_str()
                || fall_back_held(&stored_next, sched.i64_field("last_run", 0), now)
            {
                return Ok(WriteOutcome {
                    applied: false,
                    events: vec![],
                });
            }

            let now_ts = chrono::Utc::now().timestamp();
            let expr = sched
                .schedule_expr()
                .and_then(|e| ScheduleExpr::parse(e).ok());

            // LIFECYCLE BOUNDS (GS-12 finding 5), before anything fires. A
            // bound reached while the row sat due ends it here; a first fire
            // earlier than `not_before` moves to the first one at or after it.
            let bounds = super::schedule_lifecycle::Bounds::of(&sched);
            let bound_event = || PendingEvent {
                entity_type: EntityType::Schedule,
                entity_id: sched.id().to_string(),
                mutation: MutationKind::Updated,
                payload: None,
            };
            if let Some(reason) = bounds.end_reason(Some(&stored_next)) {
                super::schedule_lifecycle::end_schedule(conn, sched.id(), &reason)?;
                bound_only_w.store(true, std::sync::atomic::Ordering::SeqCst);
                return Ok(WriteOutcome { applied: true, events: vec![bound_event()] });
            }
            if bounds.too_early(&stored_next) {
                let next = expr
                    .as_ref()
                    .and_then(|e| bounds.first_after(e, now))
                    .map(fmt_minute)
                    .or_else(|| bounds.not_before.clone())
                    .unwrap_or_else(|| stored_next.clone());
                conn.execute(
                    "UPDATE schedules SET next_run=?1, updated=?2 WHERE id=?3",
                    rusqlite::params![next, now_ts, sched.id()],
                )?;
                tracing::info!(schedule = %sched.id(), next_run = %next,
                    not_before = ?bounds.not_before, verdict = "schedule_bound_deferred_start",
                    measured = true, n_considered = 1,
                    "schedule was due before its not_before; moved to the first fire after it");
                bound_only_w.store(true, std::sync::atomic::Ordering::SeqCst);
                return Ok(WriteOutcome { applied: true, events: vec![bound_event()] });
            }
            let prev = parse_minute(&stored_next).unwrap_or(now);

            // Occurrences due in (anchor, now]. The anchor sits one step
            // before the stored due time so the stored occurrence itself is
            // included: intervals step back one interval, calendar forms one
            // minute (their resolution).
            let due = match &expr {
                Some(e) => {
                    let anchor = match e {
                        ScheduleExpr::Interval { every } => prev - *every,
                        _ => prev - ChronoDuration::minutes(1),
                    };
                    // Replaying an identical model prompt ten times buys ten
                    // context reads, not ten different occurrences. Shell
                    // backfills retain the explicitly selected catch-up policy.
                    let effective = if sched.str_field("kind") == "shell" { policy } else { MissedRunPolicy::Skip };
                    runs_due(e, anchor, now, effective)
                }
                None => DueRuns {
                    runs: vec![now],
                    overflow: 0,
                    truncated_scan: false,
                },
            };
            let fallback = [now];
            let occurrences: &[DateTime<Local>] = if due.runs.is_empty() {
                &fallback
            } else {
                &due.runs
            };

            let mut events = Vec::new();
            let mut notes = Vec::with_capacity(occurrences.len());
            for (i, occ) in occurrences.iter().enumerate() {
                let is_catch_up = occurrences.len() > 1 && i + 1 < occurrences.len();
                notes.push(if is_catch_up {
                    Some(format!(
                        "catch-up for missed occurrence {}",
                        fmt_minute(*occ)
                    ))
                } else if due.overflow > 0 {
                    Some(format!(
                        "{}{} missed occurrence(s) not replayed (policy={:?})",
                        if due.truncated_scan { ">=" } else { "" },
                        due.overflow,
                        policy
                    ))
                } else {
                    None
                });
            }
            // `cron_runs` counts scheduled fires against `max_runs` (0125); a
            // reserve refusal gives its count back in RECORD below.
            conn.execute(
                "UPDATE schedules SET run_count = COALESCE(run_count,0) + ?1, \
                 cron_runs = COALESCE(cron_runs,0) + ?1 WHERE id=?2",
                rusqlite::params![occurrences.len() as i64, sched.id()],
            )?;
            let mut ended_by_claim = false;
            let mut claim_reason = String::new();

            if sched.str_field("sched_type") == "once" {
                claim_reason = format!("one-shot: fired at {now_str}");
                conn.execute(
                    "UPDATE schedules SET enabled=0, last_run=?1, updated=?1, disabled_reason=?3 WHERE id=?2",
                    rusqlite::params![now_ts, sched.id(), claim_reason],
                )?;
                // run-once disable is audited exactly like Python's
                // ("run-once" source; ours is suffixed for the dual period).
                insert_audit(conn, sched.id(), "enabled", "1", "0", "run-once-rs", "")?;
                ended_by_claim = true;
            } else {
                let next = expr
                    .as_ref()
                    .and_then(|e| e.next_run_after(now))
                    .map(fmt_minute)
                    .or_else(|| {
                        legacy_next_run(
                            sched.str_field("sched_type"),
                            Some(sched.str_field("recurrence")).filter(|s| !s.is_empty()),
                            Some(sched.str_field("run_at")).filter(|s| !s.is_empty()),
                            now,
                        )
                    })
                    // Could not compute one: push out a fixed step rather
                    // than leave it due (Python parity — never wedge).
                    .unwrap_or_else(|| fmt_minute(now + ChronoDuration::minutes(15)));
                conn.execute(
                    "UPDATE schedules SET last_run=?1, next_run=?2, updated=?1 WHERE id=?3",
                    rusqlite::params![now_ts, next, sched.id()],
                )?;
                // This fire may be the last one its bounds allow: end it now so
                // the row reads disabled, with the reason, from this moment on.
                let after = super::schedule_lifecycle::Bounds {
                    cron_runs: bounds.cron_runs + occurrences.len() as i64,
                    ..bounds.clone()
                };
                if let Some(reason) = after.end_reason(Some(&next)) {
                    ended_by_claim = super::schedule_lifecycle::end_schedule(conn, sched.id(), &reason)?;
                    if ended_by_claim {
                        claim_reason = reason;
                    }
                }
            }

            events.push(PendingEvent {
                entity_type: EntityType::Schedule,
                entity_id: sched.id().to_string(),
                mutation: MutationKind::Updated,
                payload: None,
            });
            events.push(PendingEvent {
                entity_type: EntityType::Other("schedule_fire".into()),
                entity_id: sched.id().to_string(),
                mutation: MutationKind::StatusChanged {
                    from: stored_next,
                    to: "fired".into(),
                },
                payload: None,
            });
            if due.overflow > 0 {
                events.push(PendingEvent {
                    entity_type: EntityType::Other("schedule_missed".into()),
                    entity_id: sched.id().to_string(),
                    mutation: MutationKind::StatusChanged {
                        from: due.overflow.to_string(),
                        to: format!("{policy:?}").to_lowercase(),
                    },
                    payload: None,
                });
            }
            // AF-515: RECORD THE FIRE BEFORE ATTEMPTING DELIVERY.
            //
            // `last_run`/`next_run`/`run_count` are advanced above, in THIS
            // transaction. The run row used to be inserted in a SECOND
            // transaction after delivery, so anything between the two — a lost
            // delivery, a panic, a restart — left the clock advanced and the
            // ledger silent, and every readable surface then said the schedule
            // ran. Measured on SCHED-321, 2026-09-05: last_run advanced to
            // 10:26:23Z, zero run rows for that schedule that day, 192 rows for
            // other schedules the same day. Nothing was lost; the row was never
            // written.
            //
            // A schedule that never fires goes visibly stale. One that fires and
            // drops its turn looked HEALTHIER than one that refused, which is
            // why it took a human noticing a missing daily doc to catch it.
            //
            // Provisional first, updated in place after — the exact protocol
            // `claim_manual_shell_run` / `finish_manual_shell_run` already use
            // for shell runs, applied to the cron path that lacked it. Status
            // `running` reuses the vocabulary the runs endpoint already renders
            // distinctly from `delivered`, and `fail_orphaned_cron_runs` below
            // reconciles rows whose process died mid-delivery.
            let mut run_ids = Vec::with_capacity(notes.len());
            for note in &notes {
                conn.execute(
                    "INSERT INTO schedule_runs \
                         (schedule_id, ran_at, status, note, source, delivery, submission) \
                     VALUES (?1, ?2, 'running', ?3, 'cron-rs', NULL, NULL)",
                    rusqlite::params![
                        sched.id(),
                        now_ts,
                        note.clone()
                            .unwrap_or_else(|| "fired; delivery pending".into()),
                    ],
                )?;
                run_ids.push(conn.last_insert_rowid());
                emit_run_event(conn, conn.last_insert_rowid(), false);
            }
            *slot_w.lock().expect("claim slot poisoned") = Some(Claim {
                sched,
                notes,
                run_ids,
                ended_by_claim,
                claim_reason,
            });
            Ok(WriteOutcome {
                applied: true,
                events,
            })
        })
        .await?;
    if !reply.applied || bound_only.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(false);
    }
    let Some(claim) = slot.lock().expect("claim slot poisoned").take() else {
        // applied without a claim is not reachable, but a silent `true` here
        // would be a fire nobody can account for.
        anyhow::bail!("fire claimed a schedule but produced no claim record");
    };

    // ---- DELIVER (outside the write lock) ----
    // WAKE CONDITION (`when`, schedule_wake.rs): a tmux schedule's shell check
    // runs once per scheduled fire, before any delivery or gate. A failing
    // check skips the fire; it is not a delivery attempt, so it spends no
    // max_runs and wakes nobody. Run now never reaches here, so it skips it.
    let when_check = super::schedule_wake::when_check_of(&claim.sched);
    let (when_skip, when_output): (Option<String>, String) = match &when_check {
        Some(c) => match super::schedule_wake::when_gate(&claim.sched, c).await {
            Ok(out) => (None, out),
            Err(reason) => (Some(reason), String::new()),
        },
        None => (None, String::new()),
    };
    // The passing check's output rides on this fire's copy of the row, and the
    // tmux delivery appends it after the brief (schedule_wake::with_when_output).
    let mut fire_sched = claim.sched.clone();
    if !when_output.trim().is_empty() {
        fire_sched.set(super::schedule_wake::WHEN_OUTPUT_KEY, Value::from(when_output));
    }
    let mut outcomes: Vec<RunOutcome> = Vec::with_capacity(claim.notes.len());
    for i in 0..claim.notes.len() {
        outcomes.push(match (&when_skip, claim.run_ids.get(i)) {
            (Some(reason), _) => RunOutcome::Refused { reason: reason.clone() },
            // The row id travels with the delivery, so a shell run's files
            // name the row a restarted server finishes (shell_detached.rs).
            (None, Some(id)) => {
                super::shell_detached::SHELL_RUN_ID
                    .scope(*id, deliverer.deliver(&fire_sched, "cron-rs"))
                    .await
            }
            (None, None) => deliverer.deliver(&fire_sched, "cron-rs").await,
        });
    }
    let when_skipped_all = when_skip.is_some();
    // The check passed and the prompt is delivered or pending: a `when_once`
    // schedule has done its job.
    let when_met_once = when_check.is_some()
        && !when_skipped_all
        && claim.sched.i64_field("when_once", 1) != 0
        && outcomes.iter().any(|o| matches!(o, RunOutcome::Delivered { .. } | RunOutcome::Queued { .. }));
    let bounds_before = super::schedule_lifecycle::Bounds::of(&claim.sched);
    let is_once_row = claim.sched.str_field("sched_type") == "once";

    // ---- RECORD what actually happened ----
    let sid = claim.sched.id().to_string();
    // A fire the background reserve refused consumed no input. It gives its
    // `cron_runs` back, and a ONE-SHOT is deferred rather than lost: a
    // `once` row, a row this fire ended by a bound, or a fixed-date cron whose
    // next fire is a year away. Seven GS-12 one-offs were fixed-date crons and
    // lost their only fire this way because only `sched_type=once` retried.
    let reserve_refused_all = !outcomes.is_empty()
        && outcomes.iter().all(|o| matches!(o, RunOutcome::Refused { reason } if reason.starts_with("schedule PAUSED: the plan window")));
    let ended_by_claim = claim.ended_by_claim;
    let claim_reason = claim.claim_reason.clone();
    let fixed_date = claim
        .sched
        .schedule_expr()
        .is_some_and(super::schedule_lifecycle::is_fixed_date_cron);
    let retry_once = reserve_refused_all && (ended_by_claim || fixed_date);
    // Read the reset once, after delivery: the refusal itself may have just
    // probed the window and recorded a fresh one.
    let (retry_target, retry_verdict) = reserve_retry_target(
        claim.sched.id(),
        now,
        if reserve_refused_all { deliverer.window_reset() } else { None },
    );
    // A RECURRING refusal keeps its natural next fire unless the window resets
    // sooner; then it is pulled forward to the reset (never delayed, and never
    // on the 15-minute fallback, which would turn a cron into a poll). The
    // target always lies past the reset, so the retry lands in the NEXT window
    // and a refused recurring fire retries at most once per window.
    let pull_forward = reserve_refused_all && !retry_once && retry_verdict == "reserve_retry_at_reset";
    let last_run_id = claim.run_ids.last().copied();
    let occurrences_n = outcomes.len() as i64;
    let expected_version = claim.sched.i64_field("version", 0);
    let expected_command = claim.sched.str_field("command").to_string();
    let expected_session = claim.sched.str_field("session").to_string();
    let notes = claim.notes;
    let run_ids = claim.run_ids;
    let all_lost = should_warn_undelivered(&outcomes);
    let statuses: Vec<&'static str> = outcomes.iter().map(|o| o.status()).collect();
    let for_notice = outcomes.clone();
    store
        .write_async(move |conn| {
            let now_ts = chrono::Utc::now().timestamp();
            for (i, (outcome, note)) in outcomes.iter().zip(notes.iter()).enumerate() {
                // UPDATE the provisional row this fire already wrote. Guarded on
                // `status='running'` so a reconciler that already failed the row
                // is not overwritten, and so this cannot resurrect a row some
                // other path finished.
                let updated = match run_ids.get(i) {
                    Some(id) => finish_cron_run(conn, *id, outcome, note.as_deref())?,
                    None => 0,
                };
                // Fall back to an INSERT only if the provisional row is gone —
                // never silently drop the outcome. Without this a reconciled row
                // would leave the real verdict unrecorded, which is the same
                // silence one layer along.
                let receipt_exists = match run_ids.get(i) {
                    Some(id) => conn.query_row("SELECT EXISTS(SELECT 1 FROM schedule_runs WHERE id=?1)", [id], |r| r.get::<_, bool>(0))?,
                    None => false,
                };
                if updated == 0 && !receipt_exists {
                    insert_run(conn, &sid, now_ts, outcome, "cron-rs", note.as_deref())?;
                }
            }
            // Definite reserve refusal consumed no input. Preserve a one-off
            // until capacity returns; never replay queued/unknown delivery or
            // resurrect a schedule its owner changed while delivery was running.
            if reserve_refused_all {
                conn.execute(
                    "UPDATE schedules SET cron_runs = MAX(0, COALESCE(cron_runs,0) - ?1) WHERE id=?2",
                    rusqlite::params![occurrences_n, sid],
                )?;
            }
            // A fire skipped by its wake condition is not a fire: its run rows
            // read `skipped` (not counted as failures), it gives its max_runs
            // count back, and a recurring row the claim ended only because
            // that count reached max_runs is re-armed. Only cron_runs and the
            // bound end are touched: the reserve retry logic does not apply.
            if when_skipped_all {
                for id in &run_ids {
                    conn.execute(
                        "UPDATE schedule_runs SET status='skipped', delivery='skipped' WHERE id=?1",
                        [id],
                    )?;
                }
                conn.execute(
                    "UPDATE schedules SET cron_runs = MAX(0, COALESCE(cron_runs,0) - ?1) WHERE id=?2",
                    rusqlite::params![occurrences_n, sid],
                )?;
                if ended_by_claim && !is_once_row {
                    let next: String = conn
                        .query_row("SELECT COALESCE(next_run,'') FROM schedules WHERE id=?1", [&sid], |r| r.get(0))
                        .unwrap_or_default();
                    if bounds_before.end_reason(Some(&next)).is_none() {
                        let changed = conn.execute(
                            "UPDATE schedules SET enabled=1, disabled_reason=NULL WHERE id=?1 AND enabled=0 AND deleted IS NULL AND version=?2 AND command=?3 AND session=?4 \
                             AND COALESCE(disabled_reason,'') = ?5 AND COALESCE(locked_by,'') = ''",
                            rusqlite::params![sid, expected_version, expected_command, expected_session, claim_reason])?;
                        if changed > 0 {
                            insert_audit(conn, &sid, "enabled", "0", "1", "wake-condition-rs", "")?;
                        }
                    }
                }
            }
            if when_met_once {
                let changed = conn.execute(
                    "UPDATE schedules SET enabled=0, updated=?1, disabled_reason=?2 WHERE id=?3 AND enabled=1",
                    rusqlite::params![now_ts, format!("wake condition met: delivered at {}", fmt_minute(Local::now())), sid],
                )?;
                if changed > 0 {
                    insert_audit(conn, &sid, "enabled", "1", "0", "wake-condition-rs", "")?;
                }
                tracing::info!(schedule = %sid, verdict = "schedule_when_disabled", measured = true, n_considered = 1,
                    "wake condition met and the prompt delivered; when_once schedule disabled");
            }
            let retry_at = fmt_minute(retry_target);
            let mut retried = false;
            if retry_once {
                let changed = if ended_by_claim {
                    conn.execute(
                        "UPDATE schedules SET enabled=1, next_run=?1, disabled_reason=NULL WHERE id=?2 AND enabled=0 AND deleted IS NULL AND version=?3 AND command=?4 AND session=?5 \
                         AND COALESCE(disabled_reason,'') = ?6 AND COALESCE(locked_by,'') = ''",
                        rusqlite::params![retry_at, sid, expected_version, expected_command, expected_session, claim_reason])?
                } else {
                    // A fixed-date cron is still enabled; only its next fire moves.
                    conn.execute(
                        "UPDATE schedules SET next_run=?1 WHERE id=?2 AND enabled=1 AND deleted IS NULL AND version=?3 AND command=?4 AND session=?5",
                        rusqlite::params![retry_at, sid, expected_version, expected_command, expected_session])?
                };
                if changed > 0 {
                    if ended_by_claim {
                        insert_audit(conn, &sid, "enabled", "0", "1", "capacity-retry-rs", "")?;
                    }
                    tracing::info!(schedule = %sid, retry_at, fixed_date, measured = true, n_considered = 1,
                        verdict = "schedule_capacity_deferred", "undelivered one-off retained for capacity recovery");
                    retried = true;
                }
            } else if pull_forward {
                // `next_run > ?1`: only ever SOONER than the natural next fire
                // the claim already wrote (minute strings sort as times).
                let changed = conn.execute(
                    "UPDATE schedules SET next_run=?1 WHERE id=?2 AND enabled=1 AND deleted IS NULL AND next_run > ?1 AND version=?3 AND command=?4 AND session=?5",
                    rusqlite::params![retry_at, sid, expected_version, expected_command, expected_session])?;
                retried = changed > 0;
            }
            if retried {
                tracing::info!(schedule = %sid, retry_at, verdict = retry_verdict, recurring = pull_forward,
                    measured = true, n_considered = 1, "reserve-refused fire rescheduled");
                if let Some(id) = last_run_id {
                    let basis = if retry_verdict == "reserve_retry_at_reset" { "at window reset" } else { "fallback 15m" };
                    conn.execute(
                        "UPDATE schedule_runs SET note = substr(COALESCE(note || ' · ', '') || ?1, 1, 500) WHERE id=?2",
                        rusqlite::params![format!("retry at {retry_at} ({basis}; {retry_verdict})"), id])?;
                }
            }
            // AF-648: last_run/run_count already advanced in the CLAIM phase
            // above (deliberately, AF-515) and are NOT touched here. This
            // stamps the MOST RECENT occurrence's outcome so a reader of the
            // schedule object itself — not the run history — can see a
            // refusal/failure without last_run masquerading as health.
            if let Some(last_outcome) = outcomes.last() {
                let status = if when_skipped_all { "skipped" } else { last_outcome.status() };
                conn.execute(
                    "UPDATE schedules SET last_delivery=?1, last_refusal_reason=?2 WHERE id=?3",
                    rusqlite::params![status, last_outcome.refusal_reason(), sid],
                )?;
            }
            Ok(WriteOutcome {
                applied: true,
                events: vec![],
            })
        })
        .await?;
    // An empty outcome set still warns — nothing was delivered because nothing
    // was attempted, which is the same silence from a reader's side.
    // A wake-condition skip is a deliberate no-op: no "nothing was delivered"
    // warning (it would fire every check interval) and no pass-check
    // scheduling. `schedule_when_skipped` already logged it. The failure
    // router still hears it once: a check that answered "not yet" passes, and
    // a broken one counts toward its notice (schedule_failure::WHEN_BROKEN_AFTER).
    if when_skipped_all {
        if let Some(o) = for_notice.first() {
            super::schedule_failure::on_run_outcome(store, &claim.sched, o, "cron-rs").await;
        }
        return Ok(true);
    }
    if all_lost {
        // Loud, because it is the AMUX-2647 shape: the schedule fired and the
        // command did not reach anyone. It is on the run row too, but a fleet
        // going quiet must be greppable in the log without opening the DB.
        tracing::warn!(
            schedule = %claim.sched.id(), title = %claim.sched.str_field("title"),
            session = %claim.sched.str_field("session"), outcomes = ?statuses,
            "schedule fired but nothing was delivered"
        );
    }
    // Tell the owning worker (or the owner) when a run failed, once per streak.
    for outcome in &for_notice {
        super::schedule_failure::on_run_outcome(store, &claim.sched, outcome, "cron-rs").await;
    }
    Ok(true)
}

/// The scheduler loop: ticks every [`SCHEDULER_TICK_SECS`]. `enabled=false`
/// (the default deployment — see module docs) is shadow mode. Failed ticks
/// retry per [`RetryPolicy`] before waiting for the next tick.
pub async fn run_scheduler(
    store: SharedStore,
    enabled: bool,
    deliverer: std::sync::Arc<dyn Deliverer>,
) {
    let adoptions: std::sync::Arc<std::sync::Mutex<Vec<ShellAdoption>>> = Default::default();
    let adoptions_w = adoptions.clone();
    let reconciled = store
        .write_async(move |conn| {
            // GS-12 finding 5: 276 runs in flight at a restart read as `error`,
            // the word a real failure uses. They are `interrupted` now, and each
            // schedule gets its own WARN line and a stamp on its row.
            let mut affected = super::schedule_lifecycle::running_rows_by_schedule(conn)?;
            // A shell run survives a restart (shell_detached.rs): adopt the
            // ones whose process lives on or whose exit code is on disk, and
            // fail only the ones that are really gone. Adopted and still
            // watched rows are not interrupted, so their schedules are not
            // stamped as if they were.
            let shell = reconcile_shell_runs_at_startup(conn)?;
            for (sid, _) in shell.adopted.iter().map(|a| (&a.schedule_id, a.run_id)).chain(shell.watched.iter().map(|(id, s)| (s, *id))) {
                if let Some(row) = affected.iter_mut().find(|r| &r.0 == sid) {
                    row.1 -= 1;
                }
            }
            affected.retain(|(_, n)| *n > 0);
            let n = shell.lost.len();
            *adoptions_w.lock().unwrap_or_else(|e| e.into_inner()) = shell.adopted;
            // AF-515: cron fires now write a provisional row too, so a restart
            // mid-delivery can orphan one of those as well. Counted separately
            // because the two mean different things: a shell orphan lost a child
            // process, a cron orphan lost a DELIVERY, and only the second says a
            // lane may not have received its turn.
            let c = fail_orphaned_cron_runs(conn)?;
            super::schedule_lifecycle::stamp_interrupted(conn, &affected)?;
            if c > 0 {
                tracing::warn!(
                    orphaned_cron_runs = c,
                    "scheduler startup: fires whose delivery outcome was never recorded — \
                     each is a turn that may not have reached its lane (AF-515)"
                );
            }
            // AF-678: unrelated to scheduling, but this is the one reliable
            // "runs once at boot regardless of shadow/firing mode" moment
            // this file already establishes for exactly this class of
            // orphan (a manual shell run is a different subsystem too, and
            // shares this same block).
            let s = crate::api::session_verbs::reconcile_orphaned_steering_claims(conn)?;
            if s > 0 {
                tracing::warn!(
                    orphaned_steering_claims = s,
                    "startup: steering messages claimed but never finalized before a restart — \
                     moved to steering_history as interrupted rather than retried (AF-678)"
                );
            }
            Ok(WriteOutcome {
                applied: n > 0 || c > 0 || s > 0,
                events: vec![],
            })
        })
        .await;
    match reconciled {
        Ok(r) if r.applied => {
            tracing::warn!("scheduler startup marked orphaned provisional runs as interrupted")
        }
        Err(e) => tracing::error!(error = %e, "scheduler could not reconcile orphaned runs"),
        _ => {}
    }
    // The sweep runs here, after the write and before the first tick, off the
    // async runtime: it reads every run file on disk.
    {
        let keep: Vec<i64> = adoptions.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|a| a.run_id).collect();
        if let Err(e) = tokio::task::spawn_blocking(move || sweep_after_reconcile(&keep)).await {
            tracing::warn!(error = %e, verdict = "shell_runs_sweep_failed",
                "startup: the leftover shell-run sweep did not finish; the next restart sweeps again");
        }
    }
    for a in std::mem::take(&mut *adoptions.lock().unwrap_or_else(|e| e.into_inner())) {
        tokio::spawn(complete_adopted_shell_run(store.clone(), deliverer.clone(), a));
    }
    let policy = missed_policy_from_env();
    let retry = RetryPolicy::default();
    let mut shadow_seen: HashMap<String, String> = HashMap::new();
    let mut dispatch = FireDispatch::default();
    let mut moot_ticks: u64 = 0;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(SCHEDULER_TICK_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tracing::info!(
        firing = enabled,
        policy = ?policy,
        "schedule loop starting ({})",
        if enabled { "FIRING — ensure the Python scheduler is stopped" } else { "shadow mode" }
    );
    loop {
        tick.tick().await;
        // The loop with ZERO call sites (AMUX-2647) now says so itself:
        // /api/system-jobs shows this tick's age, and a firing loop that
        // stopped reads as STALLED instead of as a quiet fleet.
        super::registry::tick(super::registry::ids::SCHEDULER);
        let mut attempt = 0u32;
        loop {
            match scheduler_tick_inner(
                &store,
                enabled,
                policy,
                &mut shadow_seen,
                deliverer.as_ref(),
                Some((&mut dispatch, deliverer.clone())),
            )
            .await
            {
                Ok(r) => {
                    if r.due > 0 {
                        tracing::info!(
                            due = r.due,
                            fired = r.fired,
                            dispatched = r.dispatched,
                            deferred = r.deferred,
                            shadowed = r.shadowed,
                            deduped = r.deduped,
                            errors = r.errors,
                            "scheduler tick"
                        );
                    }
                    break;
                }
                Err(e) => {
                    attempt += 1;
                    if attempt >= retry.max_attempts {
                        tracing::warn!(error = %e, attempts = attempt, "scheduler tick failed; giving up until next tick");
                        break;
                    }
                    tracing::warn!(error = %e, attempt, "scheduler tick failed; retrying");
                    tokio::time::sleep(retry.delay(attempt)).await;
                }
            }
        }
        // Pass/fail schedules: check the due ones, re-fire the failing ones
        // (schedule_check.rs). Firing mode only: a re-fire is a fire.
        if enabled {
            super::schedule_check::spawn_sweep(store.clone(), deliverer.clone());
            // Failure cards a delete or disable already answered, every ~10 min.
            moot_ticks += 1;
            if moot_ticks % super::schedule_failure::MOOT_SWEEP_TICKS == 1 {
                super::schedule_failure::spawn_moot_sweep(store.clone());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests — all DB tests run against a temp-file Store, never ~/.amux.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod shell_output_tests {
    use super::*;

    /// The exact stderr SCHED-494 stored as its whole run record on 2026-09-26.
    const BASH_PROFILE_NOISE: &str = "/Users/owner/.bash_profile: line 32: /Users/owner/google-cloud-sdk/path.bash.inc: No such file or directory\n/Users/owner/.bash_profile: line 33: /Users/owner/google-cloud-sdk/completion.bash.inc: No such file or directory\n";

    #[test]
    fn startup_noise_is_recognised_narrowly() {
        for l in BASH_PROFILE_NOISE.lines() {
            assert!(is_shell_startup_noise(l), "{l}");
        }
        assert!(is_shell_startup_noise("/Users/x/.zshrc:12: command not found: nvm"));
        assert!(is_shell_startup_noise("bash: /Users/x/.bashrc: line 4: foo: command not found"));
        // A command's own output that merely mentions an rc file is kept.
        for keep in [
            "sourcing ~/.bashrc failed earlier",
            "FAIL: gate 7 (shard metrics)",
            "/Users/x/project/.bashrc.example: line 3: not an rc file",
            "/Users/x/.bash_profile has been updated",
        ] {
            assert!(!is_shell_startup_noise(keep), "{keep}");
        }
    }

    /// The pre-fix shape: stderr is ONLY the noise, the real failure is on
    /// stdout. The old note kept stderr's head and showed only the noise.
    #[test]
    fn the_sched_494_shape_yields_the_real_failure() {
        let stdout = "== preflight (seed 1)\n== FAIL: 14 of 15 gates passed; gate 7 timed out\n";
        let note = failure_excerpt(stdout, BASH_PROFILE_NOISE, 1, 480);
        assert!(note.starts_with("exit 1: "), "{note}");
        assert!(note.contains("gate 7 timed out"), "{note}");
        assert!(!note.contains(".bash_profile"), "{note}");

        let combined = format!("{BASH_PROFILE_NOISE}{stdout}");
        let tail = shell_output_tail(combined.as_bytes(), 0, SHELL_OUTPUT_TAIL_BYTES);
        assert!(tail.contains("[2 shell-startup noise line(s) removed]"), "{tail}");
        assert!(tail.ends_with("gate 7 timed out"), "{tail}");
        assert!(!tail.contains("google-cloud-sdk"), "{tail}");
        // Nothing at all: the exit code alone, never an empty note.
        assert_eq!(failure_excerpt("", BASH_PROFILE_NOISE, 2, 480), "exit 2");
    }

    /// Bounded, and the cut is SAID rather than silent.
    #[test]
    fn the_tail_is_bounded_and_says_when_it_cut() {
        let big: String = (0..2000).map(|i| format!("line {i}\n")).collect();
        let tail = shell_output_tail(big.as_bytes(), 0, 4096);
        assert!(tail.len() <= 4096 + 100, "{}", tail.len());
        assert!(tail.starts_with("[earlier output not kept here"), "{}", &tail[..80]);
        assert!(tail.ends_with("line 1999"));
        // Bytes dropped while the run was live are also announced.
        let small = shell_output_tail(b"ok\n", 10, 4096);
        assert!(small.starts_with("[earlier output not kept here"));
        // A short clean run is stored verbatim.
        assert_eq!(shell_output_tail(b"all good\n", 0, 4096), "all good");
        // A multi-byte boundary cannot panic.
        let wide = "\u{00e9}".repeat(5000);
        let _ = shell_output_tail(wide.as_bytes(), 0, 4097);
    }

    /// Exit code and tail land in the row, through the real insert.
    #[test]
    fn a_run_emits_started_and_finished_with_its_schedule() {
        let d = tempfile::tempdir().unwrap();
        let _store = crate::db::Store::open(&d.path().join("t.db")).unwrap();
        let conn = rusqlite::Connection::open(d.path().join("t.db")).unwrap();
        conn.execute("INSERT INTO schedules (id, title, session, command, created, updated, kind) VALUES ('SCHED-7', 'nightly', 'w1', 'true', 1, 1, 'shell')", []).unwrap();
        crate::api::amux_events::take_emitted();
        let ShellRunClaim::Started { run_id, .. } = claim_manual_shell_run(&conn, "SCHED-7", "manual").unwrap() else {
            panic!("the run was not claimed");
        };
        let out = RunOutcome::ShellError { note: "exit 2".into(), output: Some(ShellOutput { exit_code: 2, tail: "x".into() }) };
        assert_eq!(finish_manual_shell_run(&conn, run_id, &out).unwrap(), 1);
        let got = crate::api::amux_events::take_emitted();
        let types: Vec<&str> = got.iter().map(|g| g.0.as_str()).collect();
        assert_eq!(types, ["schedule.run.started", "schedule.run.finished"]);
        assert_eq!(got[1].1, "w1");
        assert_eq!(got[1].2["title"], "nightly");
        assert_eq!(got[1].2["kind"], "shell");
        assert_eq!(got[1].2["exit_code"], 2);
        assert_eq!(got[1].2["status"], "error");
        assert!(got[1].2["secs"].is_number());
    }

    #[test]
    fn insert_run_stores_exit_code_and_tail() {
        let d = tempfile::tempdir().unwrap();
        // Store::open runs the real migrations (0088 included); then write
        // through a plain connection, the way the API test does.
        let _store = crate::db::Store::open(&d.path().join("t.db")).unwrap();
        let conn = rusqlite::Connection::open(d.path().join("t.db")).unwrap();
        let out = RunOutcome::ShellError {
            note: "exit 1: boom".into(),
            output: Some(ShellOutput {
                exit_code: 1,
                tail: "boom".into(),
            }),
        };
        insert_run(&conn, "SCHED-1", 1, &out, "cron-rs", None).unwrap();
        let (code, tail): (Option<i64>, Option<String>) = conn
            .query_row(
                "SELECT exit_code, output_tail FROM schedule_runs WHERE schedule_id='SCHED-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(code, Some(1));
        assert_eq!(tail.as_deref(), Some("boom"));
    }
}

#[cfg(test)]
mod tests {
    /// The schedule_audit fold (primitive integrity audit 2026-11-26, P2):
    /// every audited change has a ledger record keyed by its row id, a harness
    /// change is the scheduler's, an API change is the proven principal's, and
    /// the ledger holds hashes of the REDACTED values, never the values.
    #[test]
    fn every_schedule_audit_row_has_a_ledger_record_with_hashes_not_values() {
        use crate::api::ledger::{sha256_hex, Principal};
        let conn = crate::db::migrate::test_memdb();
        super::insert_audit(&conn, "SCHED-7", "enabled", "1", "0", "wake-condition-rs", "").unwrap();
        let owner = Principal { actor: "owner".into(), claimed: None, on_behalf_of: None, authority: "owner_credential".into() };
        // Assembled at runtime so the source holds no key-shaped literal.
        let secret = format!("export CLERK_SECRET_KEY={}{}", "sk_li", "ve_abcdefghijklmnop1234567890");
        super::insert_audit_as(&conn, "SCHED-7", "command", "old cmd", &secret, "api-patch", "owner", Some(&owner)).unwrap();

        let rows: Vec<(i64, String, String)> = conn
            .prepare("SELECT id, field, COALESCE(new_value,'') FROM schedule_audit WHERE schedule_id='SCHED-7' ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2, "the working view keeps both values");
        for (id, field, new_redacted) in &rows {
            let (kind, actor, authority, claimed, resource, action, out_hash, src): (String, String, String, Option<String>, String, String, String, String) = conn
                .query_row(
                    "SELECT kind, actor, authority, claimed, resource, action, output_hash, source_id FROM _amux_ledger WHERE event_id = ?1",
                    [format!("{}{id}", super::SCHEDULE_AUDIT_EVENT_PREFIX)],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
                )
                .unwrap_or_else(|e| panic!("schedule_audit row {id} has no ledger record: {e}"));
            assert_eq!(kind, "schedule_audit");
            assert_eq!(resource, "schedule:SCHED-7");
            assert_eq!(&action, field);
            assert_eq!(src, id.to_string());
            assert_eq!(out_hash, sha256_hex(new_redacted.as_bytes()), "the hash is of the redacted value");
            if field == "enabled" {
                assert_eq!(actor, "policy:scheduler");
                assert_eq!(authority, "harness:wake-condition-rs");
                assert_eq!(claimed, None);
            } else {
                assert_eq!(actor, "owner", "an API change is the proven principal's");
                assert_eq!(authority, "owner_credential");
            }
        }
        let leaked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _amux_ledger WHERE (COALESCE(action,'')||COALESCE(outcome,'')||COALESCE(decision,'')||COALESCE(resource,'')) GLOB '*old cmd*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0, "no value reaches the ledger, only its hash");
        assert!(!rows[1].2.contains("sk_live_abcdefghijklmnop"), "premise: the working view is redacted too");
    }

    /// AF-1082: the startup reconcile's three status='running' statements run
    /// inside the single writer; on the migrated schema they use the partial
    /// index instead of scanning every run (149,741 rows, held up to 42 s).
    #[test]
    fn the_startup_reconcile_reads_running_runs_through_their_index() {
        let conn = crate::db::migrate::test_memdb();
        for sql in [
            "SELECT schedule_id, COUNT(*) FROM schedule_runs WHERE status='running' GROUP BY schedule_id ORDER BY schedule_id",
            "UPDATE schedule_runs SET status='interrupted' WHERE status='running' AND delivery IS NULL",
            "UPDATE schedule_runs SET status='interrupted' WHERE status='running' AND delivery='shell'",
        ] {
            let plan: Vec<String> = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(plan.iter().any(|p| p.contains("idx_schedule_runs_running")), "{sql}: {plan:?}");
        }
    }

    #[test]
    fn firing_defaults_on_and_only_explicit_off_words_disable_it() {
        use super::firing_from;
        assert!(firing_from(None), "unset must fire: the cloud servers never set it");
        for on in ["1", "true", "yes", "", "on"] {
            assert!(firing_from(Some(on)), "{on:?} fires");
        }
        for off in ["0", "false", "OFF", " no "] {
            assert!(!firing_from(Some(off)), "{off:?} is shadow mode");
        }
    }


    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the pid exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Spawns a schedule shell that backgrounds a sleeper and waits on it, as
    /// `bash "$R" | tail -60` leaves the script under the top bash. Returns
    /// the child and the sleeper's pid.
    async fn shell_with_grandchild() -> (tokio::process::Child, i32) {
        use tokio::io::AsyncBufReadExt;
        let mut child = shell_schedule_command("sleep 60 & echo $!; wait")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut line = String::new();
        tokio::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).await.unwrap();
        (child, line.trim().parse().unwrap())
    }

    #[tokio::test]
    async fn a_schedule_shell_leads_its_own_process_group() {
        let (child, _sleeper) = shell_with_grandchild().await;
        let pid = child.id().unwrap() as i32;
        // SAFETY: getpgid reads the group of a live child.
        assert_eq!(unsafe { libc::getpgid(pid) }, pid, "the run's bash must lead a new group, or a timeout cannot stop what it started");
    }

    #[tokio::test]
    async fn a_timed_out_run_kills_what_its_shell_started_and_a_finished_one_does_not() {
        // Timed out: the watcher kills the run's whole group.
        let (child, sleeper) = shell_with_grandchild().await;
        super::super::shell_detached::kill_group(child.id().unwrap() as i32);
        drop(child);
        let mut gone = false;
        for _ in 0..50 {
            if !alive(sleeper) { gone = true; break; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(gone, "pid {sleeper}, started by a timed-out run, is still running");

        // Finished: nothing kills the group, so a daemon it started outlives it.
        let (child, sleeper) = shell_with_grandchild().await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(alive(sleeper), "a finished run must not kill a daemon it started");
        // SAFETY: the sleeper is this test's own grandchild.
        unsafe { libc::kill(sleeper, libc::SIGKILL); }
        drop(child);
    }

    #[tokio::test]
    async fn reserve_refusal_preserves_a_one_off_but_never_replays_uncertain_delivery() {
        for outcome in [RunOutcome::Refused { reason: "schedule PAUSED: the plan window is 99% used".into() },
            RunOutcome::Queued { queue_id: "q".into(), detail: "queued".into() },
            RunOutcome::Failed { reason: "delivery unknown".into() },
            RunOutcome::Refused { reason: "target archived".into() }] {
            let (store, _dir) = store();
            store.write(|conn| { insert_schedule(conn, &make_row("ONCE", "lane", None, "2020-01-01T00:00"))?; Ok(WriteOutcome { applied: true, events: vec![] }) }).unwrap();
            let now = Local::now();
            let reserve = matches!(&outcome, RunOutcome::Refused {reason} if reason.starts_with("schedule PAUSED"));
            let stub = StubDeliverer::new(outcome);
            fire_one(&store, &stub, "ONCE", now, MissedRunPolicy::Skip).await.unwrap();
            assert_eq!(stub.calls(), 1);
            let sched = get_schedule(&store.read().unwrap(), "ONCE").unwrap().unwrap();
            assert_eq!(sched.enabled(), reserve);
            if reserve {
                assert_eq!(sched.str_field("next_run"), fmt_minute(now + ChronoDuration::minutes(15)));
                drop(store);
                let reopened = std::sync::Arc::new(crate::db::Store::open(&_dir.path().join("sched-test.db")).unwrap());
                let confirmed = StubDeliverer::confirmed();
                fire_one(&reopened, &confirmed, "ONCE", now + ChronoDuration::minutes(16), MissedRunPolicy::Skip).await.unwrap();
                assert_eq!(confirmed.calls(), 1);
                assert!(!get_schedule(&reopened.read().unwrap(), "ONCE").unwrap().unwrap().enabled());
            }
        }
    }

    // ---- GS-12 finding 5: lifecycle bounds on the fire path ----------------

    fn put_row(store: &SharedStore, row: DurableSchedule) {
        store.write(move |conn| { insert_schedule(conn, &row)?; Ok(WriteOutcome { applied: true, events: vec![] }) }).unwrap();
    }

    fn exec(store: &SharedStore, sql: String) {
        store.write(move |conn| { conn.execute(&sql, [])?; Ok(WriteOutcome { applied: true, events: vec![] }) }).unwrap();
    }

    fn reserve_refusal() -> RunOutcome {
        RunOutcome::Refused { reason: "schedule PAUSED: the plan window is 99% used".into() }
    }

    fn lifecycle_cols(store: &SharedStore, id: &str) -> (bool, i64, String, String) {
        let s = get_schedule(&store.read().unwrap(), id).unwrap().unwrap();
        (s.enabled(), s.i64_field("cron_runs", -1), s.str_field("disabled_reason").to_string(), s.str_field("next_run").to_string())
    }

    #[tokio::test]
    async fn max_runs_ends_a_recurring_schedule_and_a_reserve_refusal_does_not_spend_it() {
        let (store, _dir) = store();
        let now = Local::now();
        let due = fmt_minute(now - ChronoDuration::minutes(1));
        let mut row = make_row("MAX", "lane", Some("every 10m"), &due);
        row.set("max_runs", Value::from(2));
        put_row(&store, row);

        let refused = StubDeliverer::new(reserve_refusal());
        fire_one(&store, &refused, "MAX", now, MissedRunPolicy::Skip).await.unwrap();
        let (en, runs, _, _) = lifecycle_cols(&store, "MAX");
        assert!(en && runs == 0, "a reserve refusal consumed no input, so it spends no run: enabled={en} cron_runs={runs}");

        let ok = StubDeliverer::confirmed();
        for n in 1..=2 {
            exec(&store, format!("UPDATE schedules SET next_run='{due}' WHERE id='MAX'"));
            fire_one(&store, &ok, "MAX", now, MissedRunPolicy::Skip).await.unwrap();
            let (en, runs, why, _) = lifecycle_cols(&store, "MAX");
            assert_eq!(runs, n);
            assert_eq!(en, n < 2, "fire {n} of max_runs 2");
            if n == 2 {
                assert!(why.contains("max_runs 2 reached"), "the row says why it ended: {why}");
            }
        }
        assert_eq!(ok.calls(), 2);
        let audit: i64 = store.read().unwrap().query_row(
            "SELECT COUNT(*) FROM schedule_audit WHERE schedule_id='MAX' AND source='schedule-bound-rs' AND field='enabled'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(audit, 1, "the harness's own disable is in the audit trail");
        // Even if something re-arms next_run, a spent budget does not fire.
        exec(&store, format!("UPDATE schedules SET next_run='{due}', enabled=1 WHERE id='MAX'"));
        assert!(!fire_one(&store, &ok, "MAX", now, MissedRunPolicy::Skip).await.unwrap());
        assert_eq!(ok.calls(), 2, "a spent max_runs ends the row at claim instead of firing");
    }

    fn run_statuses(store: &SharedStore, id: &str) -> Vec<String> {
        let conn = store.read().unwrap();
        let mut st = conn.prepare("SELECT status FROM schedule_runs WHERE schedule_id=?1 ORDER BY id").unwrap();
        st.query_map([id], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect()
    }

    /// `when` (0141): a failing wake condition skips the fire. Nothing is
    /// delivered, the run reads `skipped` (not a failure), and the fire gives
    /// its max_runs count back, so a max_runs 1 row the claim ended is re-armed.
    #[tokio::test]
    async fn a_failing_wake_condition_skips_the_fire_and_spends_no_run() {
        let (store, _dir) = store();
        let now = Local::now();
        let due = fmt_minute(now - ChronoDuration::minutes(1));
        let mut row = make_row("WHEN", "lane", Some("every 2m"), &due);
        row.set("max_runs", Value::from(1));
        row.set("when_check", Value::from("echo not yet; exit 1"));
        put_row(&store, row);
        let ok = StubDeliverer::confirmed();
        for _ in 0..2 {
            exec(&store, format!("UPDATE schedules SET next_run='{due}' WHERE id='WHEN'"));
            assert!(fire_one(&store, &ok, "WHEN", now, MissedRunPolicy::Skip).await.unwrap());
        }
        assert_eq!(ok.calls(), 0, "a failing check delivers nothing");
        let (en, runs, why, _) = lifecycle_cols(&store, "WHEN");
        assert!(en, "max_runs 1 is not spent by a skipped fire: {why}");
        assert_eq!(runs, 0);
        assert_eq!(run_statuses(&store, "WHEN"), vec!["skipped", "skipped"]);
        let s = get_schedule(&store.read().unwrap(), "WHEN").unwrap().unwrap();
        assert_eq!(s.str_field("last_delivery"), "skipped");
        let reason = s.str_field("last_refusal_reason").to_string();
        assert!(reason.starts_with(super::super::schedule_wake::WHEN_PREFIX) && reason.contains("exited 1"), "{reason}");
        let streak = s.i64_field("failure_streak", 0);
        assert_eq!(streak, 0, "a skip is not a failure");

        // A check that crashes (exit 2) is skipped the same way, and counted.
        for _ in 0..2 {
            exec(&store, format!("UPDATE schedules SET next_run='{due}', when_check='echo 404 >&2; exit 2' WHERE id='WHEN'"));
            assert!(fire_one(&store, &ok, "WHEN", now, MissedRunPolicy::Skip).await.unwrap());
        }
        assert_eq!(ok.calls(), 0);
        let s = get_schedule(&store.read().unwrap(), "WHEN").unwrap().unwrap();
        assert!(s.str_field("last_refusal_reason").starts_with(super::super::schedule_wake::WHEN_BROKEN_PREFIX));
        assert_eq!(s.i64_field("failure_streak", 0), 2, "a broken check counts toward its notice");
        assert_eq!(run_statuses(&store, "WHEN").last().map(String::as_str), Some("skipped"));
        exec(&store, "UPDATE schedules SET when_check='echo not yet; exit 1' WHERE id='WHEN'".to_string());
        exec(&store, format!("UPDATE schedules SET next_run='{due}' WHERE id='WHEN'"));
        assert!(fire_one(&store, &ok, "WHEN", now, MissedRunPolicy::Skip).await.unwrap());
        let s = get_schedule(&store.read().unwrap(), "WHEN").unwrap().unwrap();
        assert_eq!(s.i64_field("failure_streak", 0), 0, "a check that answers again ends the streak");

        // The condition comes true: one delivery, then the row ends.
        exec(&store, format!("UPDATE schedules SET next_run='{due}', when_check='true' WHERE id='WHEN'"));
        assert!(fire_one(&store, &ok, "WHEN", now, MissedRunPolicy::Skip).await.unwrap());
        assert_eq!(ok.calls(), 1);
        let (en, runs, why, _) = lifecycle_cols(&store, "WHEN");
        assert!(!en && runs == 1, "delivered once: enabled={en} cron_runs={runs}");
        assert!(why.starts_with("wake condition met: delivered at") || why.contains("max_runs"), "{why}");
        assert_eq!(run_statuses(&store, "WHEN").last().map(String::as_str), Some("delivered"));
    }

    #[tokio::test]
    async fn a_passing_wake_condition_delivers_once_and_disables_the_row() {
        let (store, _dir) = store();
        let now = Local::now();
        let due = fmt_minute(now - ChronoDuration::minutes(1));
        let mut row = make_row("MET", "lane", Some("every 2m"), &due);
        row.set("when_check", Value::from("test \"$AMUX_SESSION\" = lane"));
        put_row(&store, row);
        let ok = StubDeliverer::confirmed();
        assert!(fire_one(&store, &ok, "MET", now, MissedRunPolicy::Skip).await.unwrap());
        assert_eq!(ok.calls(), 1, "the check ran as the owner and passed");
        let (en, _, why, _) = lifecycle_cols(&store, "MET");
        assert!(!en, "when_once (the default) disables after the delivery");
        assert!(why.starts_with("wake condition met: delivered at"), "{why}");
        let audit: i64 = store.read().unwrap().query_row(
            "SELECT COUNT(*) FROM schedule_audit WHERE schedule_id='MET' AND source='wake-condition-rs' AND field='enabled'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(audit, 1);
        // Re-armed by hand, it does not fire again: it is disabled.
        assert!(!fire_one(&store, &ok, "MET", now, MissedRunPolicy::Skip).await.unwrap());

        // when_once off: it keeps firing while the check passes.
        let mut keep = make_row("KEEP", "lane", Some("every 2m"), &due);
        keep.set("when_check", Value::from("true"));
        keep.set("when_once", Value::from(0));
        put_row(&store, keep);
        assert!(fire_one(&store, &ok, "KEEP", now, MissedRunPolicy::Skip).await.unwrap());
        assert!(lifecycle_cols(&store, "KEEP").0, "when_once=0 stays enabled");

        // A check that passes but whose delivery is refused does not end it.
        let mut held = make_row("HELD", "lane", Some("every 2m"), &due);
        held.set("when_check", Value::from("true"));
        put_row(&store, held);
        let refused = StubDeliverer::new(reserve_refusal());
        fire_one(&store, &refused, "HELD", now, MissedRunPolicy::Skip).await.unwrap();
        assert_eq!(refused.calls(), 1);
        assert!(lifecycle_cols(&store, "HELD").0, "nothing was delivered, so the wake is still pending");
    }

    #[test]
    fn a_shell_schedule_has_no_wake_condition() {
        let mut row = make_row("SH", "lane", Some("every 2m"), "2026-01-01T00:00");
        row.set("when_check", Value::from("true"));
        assert_eq!(super::super::schedule_wake::when_check_of(&row).as_deref(), Some("true"));
        row.set("kind", Value::from("shell"));
        assert_eq!(super::super::schedule_wake::when_check_of(&row), None);
        row.set("kind", Value::from("tmux"));
        row.set("when_check", Value::from("  "));
        assert_eq!(super::super::schedule_wake::when_check_of(&row), None);
    }

    #[tokio::test]
    async fn until_ends_the_schedule_after_its_last_allowed_fire() {
        let (store, _dir) = store();
        let now = Local::now();
        let mut row = make_row("UNTIL", "lane", Some("every 10m"), &fmt_minute(now - ChronoDuration::minutes(1)));
        row.set("until", Value::from(fmt_minute(now + ChronoDuration::minutes(5))));
        put_row(&store, row);
        let ok = StubDeliverer::confirmed();
        assert!(fire_one(&store, &ok, "UNTIL", now, MissedRunPolicy::Skip).await.unwrap());
        assert_eq!(ok.calls(), 1, "the fire inside the window happens");
        let (en, _, why, _) = lifecycle_cols(&store, "UNTIL");
        assert!(!en, "the next fire would be past until, so the row ends now");
        assert!(why.contains("until"), "{why}");
    }

    #[tokio::test]
    async fn not_before_holds_the_first_fire_until_its_start() {
        let (store, _dir) = store();
        let now = Local::now();
        let start = fmt_minute(now + ChronoDuration::days(2));
        let mut row = make_row("AFTER", "lane", Some("daily at 09:00"), &fmt_minute(now - ChronoDuration::minutes(1)));
        row.set("not_before", Value::from(start.clone()));
        put_row(&store, row);
        let ok = StubDeliverer::confirmed();
        assert!(!fire_one(&store, &ok, "AFTER", now, MissedRunPolicy::Skip).await.unwrap());
        assert_eq!(ok.calls(), 0, "nothing fires before not_before");
        let (en, _, _, next) = lifecycle_cols(&store, "AFTER");
        assert!(en);
        assert!(next >= start && next.ends_with("09:00"), "first fire moved to the first 09:00 at or after {start}: {next}");
    }

    #[tokio::test]
    async fn a_fixed_date_cron_refused_by_the_reserve_is_deferred_rather_than_a_year_late() {
        let (store, _dir) = store();
        let now = Local::now();
        let mut row = make_row("FIXED", "lane", Some("5 0 3 10 *"), &fmt_minute(now - ChronoDuration::minutes(1)));
        row.set("sched_type", Value::from("recurring"));
        put_row(&store, row);
        let refused = StubDeliverer::new(reserve_refusal());
        fire_one(&store, &refused, "FIXED", now, MissedRunPolicy::Skip).await.unwrap();
        let (en, _, _, next) = lifecycle_cols(&store, "FIXED");
        assert!(en);
        assert_eq!(next, fmt_minute(now + ChronoDuration::minutes(15)), "deferred 15 minutes, not to next year");
        let ok = StubDeliverer::confirmed();
        fire_one(&store, &ok, "FIXED", now + ChronoDuration::minutes(16), MissedRunPolicy::Skip).await.unwrap();
        assert_eq!(ok.calls(), 1, "the deferred one-off fires once capacity returns");
        let (_, _, _, next) = lifecycle_cols(&store, "FIXED");
        assert!(next > fmt_minute(now + ChronoDuration::days(1)), "after it lands, the cron's own next date applies: {next}");
    }


    // ---- reserve retry aimed at the window reset --------------------------

    fn last_run_note(store: &SharedStore, id: &str) -> String {
        store.read().unwrap().query_row(
            "SELECT COALESCE(note,'') FROM schedule_runs WHERE schedule_id=?1 ORDER BY id DESC LIMIT 1",
            [id], |r| r.get(0)).unwrap()
    }

    fn fixed_now() -> DateTime<Local> {
        Local.with_ymd_and_hms(2030, 6, 1, 12, 0, 20).single().unwrap()
    }

    #[test]
    fn reserve_retry_target_aims_at_reset_plus_jitter_and_falls_back_otherwise() {
        let now = fixed_now();
        let reset = (now + ChronoDuration::minutes(97)).with_timezone(&chrono::Utc);
        for sid in ["A", "B", "SCHED-1", "SCHED-999"] {
            let (t, v) = reserve_retry_target(sid, now, Some(reset));
            assert_eq!(v, "reserve_retry_at_reset");
            let lead = (t.with_timezone(&chrono::Utc) - reset).num_seconds();
            assert!((30..=150).contains(&lead), "{sid}: at least 30s of jitter, rounded up to a minute: {lead}s");
            assert_eq!(t.second(), 0, "minute resolution");
        }
        let (t, v) = reserve_retry_target("A", now, None);
        assert_eq!((t, v), (now + ChronoDuration::minutes(15), "reserve_retry_fallback_15m"));
        let passed = (now - ChronoDuration::minutes(1)).with_timezone(&chrono::Utc);
        let (t, v) = reserve_retry_target("A", now, Some(passed));
        assert_eq!((t, v), (now + ChronoDuration::minutes(15), "reserve_retry_fallback_15m"), "a reset already passed is no target");
    }

    #[tokio::test]
    async fn a_refused_one_off_retries_at_the_known_reset_not_every_15_minutes() {
        let (store, _dir) = store();
        let now = fixed_now();
        put_row(&store, make_row("ONE", "lane", None, &fmt_minute(now - ChronoDuration::minutes(1))));
        let reset = (now + ChronoDuration::minutes(140)).with_timezone(&chrono::Utc);
        let refused = StubDeliverer::new(reserve_refusal()).with_reset(reset);
        fire_one(&store, &refused, "ONE", now, MissedRunPolicy::Skip).await.unwrap();
        let (en, _, _, next) = lifecycle_cols(&store, "ONE");
        let (want, _) = reserve_retry_target("ONE", now, Some(reset));
        assert!(en, "the one-off is kept");
        assert_eq!(next, fmt_minute(want), "aimed at the reset");
        assert_ne!(next, fmt_minute(now + ChronoDuration::minutes(15)));
        let note = last_run_note(&store, "ONE");
        assert!(note.contains("reserve_retry_at_reset") && note.contains(&next), "the run row says why: {note}");
    }

    #[tokio::test]
    async fn a_refused_one_off_with_no_or_a_passed_reset_keeps_the_15_minute_fallback() {
        let now = fixed_now();
        for reset in [None, Some((now - ChronoDuration::minutes(3)).with_timezone(&chrono::Utc))] {
            let (store, _dir) = store();
            put_row(&store, make_row("ONE", "lane", None, &fmt_minute(now - ChronoDuration::minutes(1))));
            let mut refused = StubDeliverer::new(reserve_refusal());
            refused.reset = reset;
            fire_one(&store, &refused, "ONE", now, MissedRunPolicy::Skip).await.unwrap();
            let (en, _, _, next) = lifecycle_cols(&store, "ONE");
            assert!(en);
            assert_eq!(next, fmt_minute(now + ChronoDuration::minutes(15)), "reset {reset:?}");
            assert!(last_run_note(&store, "ONE").contains("reserve_retry_fallback_15m"));
        }
    }

    #[tokio::test]
    async fn a_refused_recurring_fire_is_pulled_to_a_sooner_reset_once_and_never_delayed() {
        let now = fixed_now();
        let due = fmt_minute(now - ChronoDuration::minutes(1));
        // Daily at 09:00: the natural next fire is tomorrow, the reset is in 2h.
        let (s1, _d1) = store();
        put_row(&s1, make_row("DAILY", "lane", Some("daily at 09:00"), &due));
        let reset = (now + ChronoDuration::minutes(120)).with_timezone(&chrono::Utc);
        let refused = StubDeliverer::new(reserve_refusal()).with_reset(reset);
        fire_one(&s1, &refused, "DAILY", now, MissedRunPolicy::Skip).await.unwrap();
        let (en, _, _, next) = lifecycle_cols(&s1, "DAILY");
        let (want, _) = reserve_retry_target("DAILY", now, Some(reset));
        assert!(en);
        assert_eq!(next, fmt_minute(want), "pulled forward to the reset");
        assert!(last_run_note(&s1, "DAILY").contains("reserve_retry_at_reset"));
        // The retry fires in the new window and is refused again on a reading
        // that still names the reset just passed: no second retry this window,
        // the cron's own next date applies.
        let at = want + ChronoDuration::seconds(10);
        fire_one(&s1, &refused, "DAILY", at, MissedRunPolicy::Skip).await.unwrap();
        assert_eq!(refused.calls(), 2);
        let (_, _, _, next) = lifecycle_cols(&s1, "DAILY");
        assert!(next.ends_with("09:00") && next > fmt_minute(at), "back on its natural cadence: {next}");

        // Every 10m: the natural next fire is sooner than the reset, so it stays.
        let (st2, _d2) = store();
        put_row(&st2, make_row("TEN", "lane", Some("every 10m"), &due));
        let refused = StubDeliverer::new(reserve_refusal()).with_reset(reset);
        fire_one(&st2, &refused, "TEN", now, MissedRunPolicy::Skip).await.unwrap();
        let (_, _, _, next) = lifecycle_cols(&st2, "TEN");
        assert!(next <= fmt_minute(now + ChronoDuration::minutes(10)), "never delayed to the reset: {next}");

        // No known reset: a recurring refusal does not start a 15-minute poll.
        let (st3, _d3) = store();
        put_row(&st3, make_row("NORESET", "lane", Some("daily at 09:00"), &due));
        fire_one(&st3, &StubDeliverer::new(reserve_refusal()), "NORESET", now, MissedRunPolicy::Skip).await.unwrap();
        let (_, _, _, next) = lifecycle_cols(&st3, "NORESET");
        assert!(next.ends_with("09:00"), "{next}");
    }

    #[tokio::test]
    async fn a_run_in_flight_at_restart_is_recorded_interrupted_and_stamped_on_its_schedule() {
        let (store, _dir) = store();
        put_row(&store, make_row("INFLIGHT", "lane", Some("every 10m"), "2020-01-01T00:00"));
        exec(&store, "INSERT INTO schedule_runs (schedule_id, ran_at, status, note, source, delivery) VALUES ('INFLIGHT', 1, 'running', 'fired', 'cron-rs', NULL)".into());
        store.write(|conn| {
            let affected = super::super::schedule_lifecycle::running_rows_by_schedule(conn)?;
            assert_eq!(affected, vec![("INFLIGHT".to_string(), 1)]);
            assert_eq!(fail_orphaned_cron_runs(conn)?, 1);
            super::super::schedule_lifecycle::stamp_interrupted(conn, &affected)?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let conn = store.read().unwrap();
        let st: String = conn.query_row("SELECT status FROM schedule_runs WHERE schedule_id='INFLIGHT'", [], |r| r.get(0)).unwrap();
        assert_eq!(st, "interrupted");
        let s = get_schedule(&conn, "INFLIGHT").unwrap().unwrap();
        assert_eq!(s.str_field("last_delivery"), "interrupted", "the schedule row says its last run was interrupted");
    }

    #[tokio::test]
    async fn a_late_delivery_cannot_duplicate_reconciled_receipts_or_resurrect_owner_edits() {
        struct Racing { store: SharedStore, mode: &'static str }
        #[async_trait::async_trait]
        impl Deliverer for Racing {
            async fn deliver(&self, _sched: &DurableSchedule, _source: &str) -> RunOutcome {
                let mode = self.mode;
                self.store.write_async(move |conn| {
                    match mode {
                        "reconciled" => { fail_orphaned_cron_runs(conn)?; },
                        "missing" => { conn.execute("DELETE FROM schedule_runs", [])?; },
                        "owner-edit" => { conn.execute("UPDATE schedules SET version=COALESCE(version,0)+1,command='owner replacement' WHERE id='RACE'", [])?; },
                        _ => unreachable!(),
                    }
                    Ok(WriteOutcome { applied:true, events:vec![] })
                }).await.unwrap();
                if mode == "owner-edit" { RunOutcome::Refused { reason:"schedule PAUSED: the plan window is 99% used".into() } }
                else { RunOutcome::Delivered { submission:"confirmed".into(), detail:"late confirmed delivery".into() } }
            }
        }
        for mode in ["reconciled", "missing", "owner-edit"] {
            let (store, _dir) = store();
            store.write(|conn| { insert_schedule(conn, &make_row("RACE", "lane", None, "2020-01-01T00:00"))?; Ok(WriteOutcome { applied:true, events:vec![] }) }).unwrap();
            fire_one(&store, &Racing { store:store.clone(), mode }, "RACE", Local::now(), MissedRunPolicy::Skip).await.unwrap();
            let conn = store.read().unwrap();
            let (count, status): (i64, String) = conn.query_row("SELECT COUNT(*),status FROM schedule_runs WHERE schedule_id='RACE'", [], |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
            assert_eq!(count, 1, "{mode}: one attempt cannot produce two receipts");
            assert_eq!(status, match mode { "reconciled"=>"interrupted", "missing"=>"delivered", _=>"refused" });
            assert!(!get_schedule(&conn, "RACE").unwrap().unwrap().enabled(), "owner changes must fence the capacity retry");
        }
    }

    #[tokio::test]
    async fn missed_model_prompts_coalesce_while_shell_backfills_keep_their_policy() {
        for kind in ["tmux", "shell"] {
            let (store, _dir) = store();
            let now = Local::now();
            let due = fmt_minute(now - ChronoDuration::minutes(60));
            let mut row = make_row("CATCHUP", "lane", Some("every 10m"), &due);
            row.raw.insert("kind".into(), Value::from(kind));
            store.write(move |conn| { insert_schedule(conn, &row)?; Ok(WriteOutcome { applied: true, events: vec![] }) }).unwrap();
            let stub = StubDeliverer::confirmed();
            fire_one(&store, &stub, "CATCHUP", now, MissedRunPolicy::CatchUp).await.unwrap();
            assert_eq!(stub.calls(), if kind == "shell" { 7 } else { 1 });
            let conn = store.read().unwrap();
            let note: String = conn.query_row("SELECT note FROM schedule_runs WHERE schedule_id='CATCHUP' AND note LIKE '%missed occurrence%' ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).unwrap();
            assert!(note.contains("missed occurrence"), "{note}");
        }
    }

    #[tokio::test]
    async fn shell_pipeline_failure_is_not_hidden_by_a_successful_tail() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::api::settings::test_env::set_home(home.path());
        let (store, _dir) = store();
        let state = crate::api::AppState { store, started: std::time::Instant::now(), build_hash: "test".into(), auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)) };
        let live = LiveDeliverer::new(state);
        for (command, success) in [("(echo failure; exit 37) | tail -1", false), ("echo measured | tail -1", true), ("(exit 37) | tail -1 || echo explicitly-handled", true)] {
            let mut row = make_row("PIPE", "", None, "2020-01-01T00:00");
            row.raw.insert("kind".into(), Value::from("shell"));
            row.raw.insert("command".into(), Value::from(command));
            let out = live.run_shell(&row).await;
            assert_eq!(matches!(out, RunOutcome::ShellOk { .. }), success, "{out:?}");
            if !success { assert!(matches!(out, RunOutcome::ShellError { .. }), "{out:?}"); }
        }
    }
    fn wake_delivery(refused: bool, submitted: Option<bool>, queue_id: Option<&str>) -> crate::api::session_verbs::AutoDelivery {
        crate::api::session_verbs::AutoDelivery {
            message: format!("refused={refused} submitted={submitted:?}"),
            submitted,
            submission: "test",
            queue_id: queue_id.map(String::from),
            refused,
        }
    }

    /// wake-watch: a failed delivery is retried, a success stops the loop, and
    /// the attempts are bounded. A refusal is final on the first attempt.
    #[tokio::test]
    async fn shell_wake_retries_a_failed_delivery_and_stops_at_the_bound() {
        let zero = std::time::Duration::ZERO;
        // Fails twice, then lands: three attempts, delivered.
        let mut calls = 0;
        let (d, n) = shell_wake_with_retry(3, zero, || {
            calls += 1;
            let ok = calls >= 3;
            async move { wake_delivery(false, Some(ok), None) }
        })
        .await;
        assert_eq!((n, calls), (3, 3));
        assert!(matches!(shell_wake_outcome(d), RunOutcome::Delivered { .. }));
        // Never lands: stops at the bound and is recorded as a failure.
        let mut calls = 0;
        let (d, n) = shell_wake_with_retry(3, zero, || {
            calls += 1;
            async { wake_delivery(false, Some(false), None) }
        })
        .await;
        assert_eq!((n, calls), (3, 3), "bounded at max attempts");
        assert_eq!(shell_wake_outcome(d).status(), "error");
        // A refusal is a policy answer: one attempt, recorded refused.
        let mut calls = 0;
        let (d, n) = shell_wake_with_retry(3, zero, || {
            calls += 1;
            async { wake_delivery(true, Some(false), None) }
        })
        .await;
        assert_eq!((n, calls), (1, 1));
        assert_eq!(shell_wake_outcome(d).status(), "refused");
        // Queued is pending, not failed: no retry.
        let (d, n) = shell_wake_with_retry(3, zero, || async { wake_delivery(false, None, Some("Q-1")) }).await;
        assert_eq!(n, 1);
        assert_eq!(shell_wake_outcome(d).queue_id(), Some("Q-1"));
    }

    #[test]
    fn shell_wake_text_refuses_empty_output_and_caps_long_output() {
        assert!(shell_wake_text("", "hello", &[]).is_err());
        assert!(shell_wake_text("lane", "  \n ", &[]).is_err());
        assert_eq!(shell_wake_text("lane", " hi\n", &[]).unwrap(), "hi");
        let long = "x".repeat(SHELL_WAKE_MAX_CHARS + 10);
        let t = shell_wake_text("lane", &long, &[]).unwrap();
        assert!(t.starts_with(&"x".repeat(SHELL_WAKE_MAX_CHARS)) && t.contains("[cut at"), "{t}");
    }

    /// A wake delivers into a lane's prompt, so a vault value the run printed
    /// arrives masked as `[vault:KEY]`, never as the value.
    #[test]
    fn shell_wake_text_masks_vault_values_before_delivery() {
        let vault = vec![("GH_PAT".to_string(), "ghp_s3cretVALUE123".to_string())];
        let t = shell_wake_text("lane", "wake-watch: fired, token=ghp_s3cretVALUE123 done\n", &vault).unwrap();
        assert!(!t.contains("ghp_s3cretVALUE123"), "vault value reached the delivered text: {t}");
        assert_eq!(t, "wake-watch: fired, token=[vault:GH_PAT] done");
    }

    /// The exit action is honoured on the shipped path: exit 10 mapped to
    /// `wake` goes to delivery (refused here: the lane is not registered, and
    /// a paused lane is refused too), never to a plain shell ok/error.
    #[tokio::test]
    async fn a_wake_exit_action_delivers_instead_of_recording_shell_output() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::api::settings::test_env::set_home(home.path());
        let (store, _dir) = store();
        let state = crate::api::AppState { store, started: std::time::Instant::now(), build_hash: "test".into(), auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)) };
        let live = LiveDeliverer::new(state);
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/paused-lane.env"), "CC_PAUSED=1\n").unwrap();
        for lane in ["ghost-lane", "paused-lane"] {
            let mut row = make_row("WAKE", lane, None, "2020-01-01T00:00");
            row.raw.insert("kind".into(), Value::from("shell"));
            row.raw.insert("command".into(), Value::from("echo 'wake-watch: W-1 fired'; exit 10"));
            row.raw.insert("exit_actions".into(), Value::from(r#"{"10":"wake"}"#));
            let out = live.run_shell(&row).await;
            assert!(matches!(out, RunOutcome::Refused { .. }), "{lane}: {out:?}");
        }
        // Empty output has nothing to deliver: an error, not a silent ok.
        let mut row = make_row("WAKE", "ghost-lane", None, "2020-01-01T00:00");
        row.raw.insert("kind".into(), Value::from("shell"));
        row.raw.insert("command".into(), Value::from("exit 10"));
        row.raw.insert("exit_actions".into(), Value::from(r#"{"10":"wake"}"#));
        assert!(matches!(live.run_shell(&row).await, RunOutcome::ShellError { .. }));
    }
    /// AMUX-3546: a cadence has a number, and it is the number nobody saw.
    ///
    /// From the live board when the card was filed: 165 schedules enabled, ~1,650
    /// turns/day from 34 rows. `every 15m` is eleven characters and is 96 turns a
    /// day; five were enabled.
    /// AMUX-3741: a manual Run-now overrides the background reserve.
    ///
    /// The reserve protects the human's plan window FROM AUTOMATION — its own
    /// note says "direct sends are never gated". Pressing Run now IS the human
    /// spending their own reserve on a thing they chose, and refusing it is amux
    /// deciding what is the human's to decide, at exactly the moment they most
    /// want control: the window is nearly full and they are picking what the
    /// last of it goes on.
    ///
    /// THE SOURCE STRINGS HERE ARE THE REAL ONES, not invented. `run_now` builds
    /// `format!("manual:{by}")` and the cron path passes "cron-rs". My first cut
    /// compared `source != "manual"`, which matches NEITHER and would have left
    /// run-now gated exactly as before — a silent no-op that reads as a fix.
    /// That is the whole reason this test exists rather than a comment.
    #[test]
    fn a_manual_run_now_is_exempt_from_the_reserve_but_cron_is_not() {
        // The exact string run_now builds.
        assert!(!reserve_applies_to("manual:owner-gh"));
        assert!(!reserve_applies_to("manual:amux"));
        // The exact strings the cron path passes. These MUST stay gated —
        // nobody typed them, and exempting them would delete the reserve.
        assert!(reserve_applies_to("cron-rs"));
        assert!(reserve_applies_to("cron"));
        assert!(reserve_applies_to(""));
        // A bare "manual" is NOT the shape run_now produces. Pinned so a future
        // caller that emits it is caught here rather than silently gated.
        assert!(reserve_applies_to("manual"));
    }

    #[test]
    fn fires_per_day_counts_every_expression_shape() {
        let f =
            |e: &str| super::fires_per_day(&ScheduleExpr::parse(e).expect(e)).expect("countable");
        // The card's own census, expression by expression.
        assert_eq!(
            f("every 15m"),
            96.0,
            "the eleven characters that motivated this card"
        );
        assert_eq!(f("every 10m"), 144.0);
        assert_eq!(f("every 30m"), 48.0);
        assert_eq!(f("every 1h"), 24.0);
        assert_eq!(f("every 6h"), 4.0);
        assert_eq!(f("daily at 9am"), 1.0);

        // Sub-daily shapes are per-DAY too, so every arm shares one unit and a
        // caller never has to ask which it got.
        assert!(
            (f("every weekday at 9am") - 5.0 / 7.0).abs() < 1e-9,
            "Mon-Fri is 5/7 per day"
        );
        assert!((f("weekly on Monday at 9am") - 1.0 / 7.0).abs() < 1e-9);
        // Mean Gregorian month, not a flat 30: that would over-report a monthly
        // schedule by 1.4%, which is invisible and wrong rather than approximate
        // and honest.
        assert!((f("monthly on 1 at 9am") - 12.0 / 365.2425).abs() < 1e-9);

        // CRON IS COUNTED, not pattern-matched. Reimplementing cron to read a
        // rate off the field shapes is how the count and the firing disagree.
        assert_eq!(f("0 9 * * *"), 1.0, "daily cron");
        assert_eq!(
            f("*/15 * * * *"),
            96.0,
            "quarter-hourly cron matches `every 15m`"
        );
        assert_eq!(f("0 * * * *"), 24.0, "hourly cron");

        // THE CONTROL, and it is the one that matters: this must not return a
        // plausible number for something it cannot count. A floor wearing the
        // authority of a measurement is worse than no number, because the
        // caller acts on it.
        assert!(
            super::fires_per_day(&ScheduleExpr::Interval {
                every: ChronoDuration::seconds(0)
            })
            .is_none(),
            "a zero interval fires unboundedly — reporting 0/day would put the noisiest \
             possible schedule behind the quietest label"
        );
    }

    use super::*;
    use crate::db::Store;
    use std::sync::Arc;

    fn store() -> (SharedStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("sched-test.db")).unwrap();
        (Arc::new(s), dir)
    }

    #[tokio::test]
    async fn dispatched_consumer_panic_finishes_its_durable_claim_and_releases_capacity() {
        struct Panics;
        #[async_trait::async_trait]
        impl Deliverer for Panics {
            async fn deliver(&self, _: &DurableSchedule, _: &str) -> RunOutcome { panic!("injected consumer panic"); }
        }
        let (store, _dir) = store();
        let at = fmt_minute(Local::now() - ChronoDuration::minutes(1));
        store.write(move |conn| {
            let mut row = make_row("PANIC-CLAIM", "lane", None, &at);
            row.raw.insert("kind".into(), Value::from("shell"));
            insert_schedule(conn, &row)?;
            Ok(WriteOutcome { applied:true, events:vec![] })
        }).unwrap();
        let mut queue = FireDispatch::default();
        let mut seen = HashMap::new();
        let deliverer = Arc::new(Panics);
        let tick = scheduler_tick_inner(&store, true, MissedRunPolicy::Skip, &mut seen,
            deliverer.as_ref(), Some((&mut queue, deliverer.clone()))).await.unwrap();
        assert_eq!(tick.dispatched, 1);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !queue.tasks.is_empty() { queue.reap(); tokio::task::yield_now().await; }
        }).await.unwrap();
        assert!(queue.admit("PANIC-CLAIM", true), "panicked consumer cannot retain a dispatch slot");
        let conn = store.read().unwrap();
        let runs: Vec<(String, String, String)> = conn.prepare("SELECT status,note,delivery FROM schedule_runs WHERE schedule_id='PANIC-CLAIM'").unwrap()
            .query_map([], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(runs.len(),1,"finalize the original claim instead of duplicating it");
        assert_eq!(runs[0].0,"error");
        assert!(runs[0].1.contains("delivery outcome unknown"));
        assert_eq!(runs[0].2,"unknown");
        assert!(!get_schedule(&conn,"PANIC-CLAIM").unwrap().unwrap().enabled(), "uncertain one-off work is not replayed");
    }

    // mixpeek-meta-worker, 12-10 (SCHED-3727): a full shell slot set used to
    // skip a due schedule silently. Now the wait names the runs holding the
    // slots, and a critical shell schedule passes the cap.
    #[tokio::test]
    async fn a_full_slot_set_says_who_holds_it_and_a_critical_shell_passes() {
        let mut queue = FireDispatch::default();
        for i in 0..DISPATCH_SLOTS {
            let h = queue.tasks.spawn(async { tokio::time::sleep(std::time::Duration::from_secs(30)).await; Ok(true) });
            queue.active.insert(h.id(), (format!("LONG-{i}"), true));
        }
        let why = queue.admit_why("EVERY-1M", true, false, false).expect("four running shells fill the slots");
        assert!(why.contains("all 4 shell slots") && why.contains("LONG-0") && why.contains("LONG-3"), "{why}");
        assert_eq!(queue.admit_why("EVERY-1M", true, true, false), None, "a critical shell schedule passes the cap");
        assert_eq!(queue.admit_why("PROMPT-1", false, false, false), None, "prompt slots are counted apart");
        assert!(queue.admit_why("LONG-1", true, true, false).is_some(), "never twice at once, critical or not");
        queue.tasks.abort_all();
    }

    // mixpeek-meta-worker, 12-12: two one-offs (SCHED-4212, SCHED-4241, the
    // owner's 8:30 report) waited behind four recurring shell runs, and the
    // "4 slots" message listed twelve runs because critical ones counted too.
    #[tokio::test]
    async fn a_one_off_takes_the_reserve_and_critical_runs_do_not_fill_the_slots() {
        let mut queue = FireDispatch::default();
        let long = || async { tokio::time::sleep(std::time::Duration::from_secs(30)).await; Ok(true) };
        for i in 0..2 {
            let h = queue.tasks.spawn(long());
            queue.critical.insert(h.id());
            queue.active.insert(h.id(), (format!("CRIT-{i}"), true));
        }
        for i in 0..DISPATCH_SLOTS - 1 {
            let h = queue.tasks.spawn(long());
            queue.active.insert(h.id(), (format!("EVERY-{i}"), true));
        }
        assert_eq!(queue.admit_why("EVERY-9", true, false, false), None, "critical runs do not take an ordinary slot");
        let h = queue.tasks.spawn(long());
        queue.active.insert(h.id(), ("EVERY-3".into(), true));
        let why = queue.admit_why("EVERY-9", true, false, false).expect("four ordinary runs fill the slots");
        assert!(!why.contains("CRIT-"), "the wait names only what holds the slots: {why}");
        assert_eq!(queue.admit_why("ONCE-1", true, false, true), None, "a one-off takes the reserve");
        for i in 0..ONE_OFF_RESERVE {
            let h = queue.tasks.spawn(long());
            queue.one_off.insert(h.id());
            queue.active.insert(h.id(), (format!("ONCE-{i}"), true));
        }
        let why = queue.admit_why("ONCE-9", true, false, true).expect("a full reserve and full slots wait too");
        assert!(why.contains("one-off reserve"), "{why}");
        // Land review F1: one-offs in the reserve leave the ordinary slots to
        // recurring runs. Free one ordinary slot: a recurring run takes it.
        let gone = queue.active.iter().find(|(_, (i, _))| i == "EVERY-3").map(|(t, _)| *t).unwrap();
        queue.active.remove(&gone);
        assert_eq!(queue.admit_why("EVERY-9", true, false, false), None,
            "three ordinary runs and two one-offs in the reserve leave an ordinary slot");
        queue.tasks.abort_all();
    }

    #[tokio::test]
    async fn dispatched_shell_capacity_does_not_consume_provider_slots_or_duplicate_claims() {
        struct Held {
            calls: std::sync::atomic::AtomicUsize,
            release: tokio::sync::Notify,
        }
        #[async_trait::async_trait]
        impl Deliverer for Held {
            async fn deliver(&self, _: &DurableSchedule, _: &str) -> RunOutcome {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.release.notified().await;
                RunOutcome::Delivered { submission: "confirmed".into(), detail: "actual held consumer released".into() }
            }
        }
        let (store, _dir) = store();
        store.write(|conn| {
            // Recurring rows: a one-off may take the reserve past the cap
            // (ONE_OFF_RESERVE), which is the last part of this test.
            for n in 0..6 {
                let mut row = make_row(&format!("DISPATCH-{n}"), "alpha", Some("*/5 * * * *"), "2020-01-01T00:00");
                row.raw.insert("kind".into(), Value::from(if n < 5 { "shell" } else { "tmux" }));
                insert_schedule(conn, &row)?;
            }
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let held = Arc::new(Held { calls: std::sync::atomic::AtomicUsize::new(0), release: tokio::sync::Notify::new() });
        let mut queue = FireDispatch::default();
        let mut seen = HashMap::new();
        let first = tokio::time::timeout(std::time::Duration::from_secs(1),
            scheduler_tick_inner(&store, true, MissedRunPolicy::Skip, &mut seen, held.as_ref(), Some((&mut queue, held.clone())))).await.unwrap().unwrap();
        assert_eq!(first.dispatched, 5, "four held shells and an independent provider slot");
        assert_eq!(first.deferred, 1);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while held.calls.load(std::sync::atomic::Ordering::SeqCst) < 5 { tokio::task::yield_now().await; }
        }).await.unwrap();
        let second = scheduler_tick_inner(&store, true, MissedRunPolicy::Skip, &mut seen, held.as_ref(), Some((&mut queue, held.clone()))).await.unwrap();
        assert_eq!(second.dispatched, 0, "a full shell pool leaves the fifth occurrence due");
        let conn = store.read().unwrap();
        let running: i64 = conn.query_row("SELECT count(*) FROM schedule_runs WHERE status='running'", [], |r| r.get(0)).unwrap();
        assert_eq!(running, 5, "repeated discovery cannot duplicate the active claims");
        let provider: i64 = conn.query_row("SELECT count(*) FROM schedule_runs WHERE schedule_id='DISPATCH-5'", [], |r| r.get(0)).unwrap();
        assert_eq!(provider, 1, "provider made progress while all shell slots were occupied");
        drop(conn);
        // A one-off due now starts though the four ordinary slots are full
        // (mixpeek-meta-worker 12-12: the owner's 8:30 report waited).
        store.write(|conn| {
            let mut row = make_row("DISPATCH-ONCE", "alpha", None, "2020-01-01T00:00");
            row.raw.insert("kind".into(), Value::from("shell"));
            insert_schedule(conn, &row)?;
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let third = scheduler_tick_inner(&store, true, MissedRunPolicy::Skip, &mut seen, held.as_ref(), Some((&mut queue, held.clone()))).await.unwrap();
        assert_eq!(third.dispatched, 1, "the one-off takes the reserve while the recurring fifth still waits");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while held.calls.load(std::sync::atomic::Ordering::SeqCst) < 6 { tokio::task::yield_now().await; }
        }).await.unwrap();
        held.release.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !queue.tasks.is_empty() { queue.reap(); tokio::task::yield_now().await; }
        }).await.unwrap();
        let third = scheduler_tick_inner(&store, true, MissedRunPolicy::Skip, &mut seen, held.as_ref(), Some((&mut queue, held.clone()))).await.unwrap();
        assert_eq!(third.dispatched, 1, "the deferred shell recovers when capacity returns");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while held.calls.load(std::sync::atomic::Ordering::SeqCst) < 7 { tokio::task::yield_now().await; }
        }).await.unwrap();
        held.release.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !queue.tasks.is_empty() { queue.reap(); tokio::task::yield_now().await; }
        }).await.unwrap();
        let conn = store.read().unwrap();
        let completed: i64 = conn.query_row("SELECT count(*) FROM schedule_runs WHERE status='delivered'", [], |r| r.get(0)).unwrap();
        assert_eq!(completed, 7, "six recurring runs and the one-off");
    }

    /// A deliverer that returns whatever verdict a test needs, and COUNTS its
    /// calls — so "the loop fired" and "the command was delivered" are separate
    /// assertions. Conflating those two is the bug (AMUX-2647): the old firing
    /// path incremented `fired` and wrote `ok` while delivering nothing, and
    /// every test passed.
    struct StubDeliverer {
        outcome: RunOutcome,
        calls: std::sync::atomic::AtomicUsize,
        reset: Option<DateTime<chrono::Utc>>,
    }

    impl StubDeliverer {
        fn new(outcome: RunOutcome) -> Self {
            StubDeliverer {
                outcome,
                calls: std::sync::atomic::AtomicUsize::new(0),
                reset: None,
            }
        }
        fn with_reset(mut self, reset: DateTime<chrono::Utc>) -> Self {
            self.reset = Some(reset);
            self
        }
        fn confirmed() -> Self {
            StubDeliverer::new(RunOutcome::Delivered {
                submission: "confirmed".into(),
                detail: "sent".into(),
            })
        }
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Deliverer for StubDeliverer {
        async fn deliver(&self, _sched: &DurableSchedule, _source: &str) -> RunOutcome {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.outcome.clone()
        }
        fn window_reset(&self) -> Option<DateTime<chrono::Utc>> {
            self.reset
        }
    }

    #[test]
    fn refusal_reason_is_none_for_landed_or_pending_outcomes_only() {
        assert_eq!(
            RunOutcome::Refused {
                reason: "target archived".into()
            }
            .refusal_reason(),
            Some("target archived".to_string())
        );
        assert_eq!(
            RunOutcome::Failed {
                reason: "tmux send failed".into()
            }
            .refusal_reason(),
            Some("tmux send failed".to_string())
        );
        assert_eq!(
            RunOutcome::ShellError {
                note: "exit 1".into(),
                output: None,
            }
            .refusal_reason(),
            Some("exit 1".to_string())
        );
        assert_eq!(
            RunOutcome::Delivered {
                submission: "confirmed".into(),
                detail: "sent".into()
            }
            .refusal_reason(),
            None
        );
        assert_eq!(
            RunOutcome::Queued {
                queue_id: "q1".into(),
                detail: "queued".into()
            }
            .refusal_reason(),
            None
        );
        assert_eq!(RunOutcome::ShellOk { note: None, output: None }.refusal_reason(), None);
    }

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        resolve_local(
            NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, mi, 0)
                .unwrap(),
        )
        .unwrap()
    }

    // ---- RR-0059: parser table over every grammar form -------------------

    #[test]
    fn parses_every_documented_grammar_form() {
        // (expr, matcher) — one row per form the docs promise, plus the
        // Python-compat extras existing live rows use.
        type Check = Box<dyn Fn(&ScheduleExpr) -> bool>;
        let ok: Vec<(&str, Check)> = vec![
            (
                "every 15m",
                Box::new(
                    |e| matches!(e, ScheduleExpr::Interval { every } if *every == ChronoDuration::minutes(15)),
                ),
            ),
            (
                "every 2h",
                Box::new(
                    |e| matches!(e, ScheduleExpr::Interval { every } if *every == ChronoDuration::hours(2)),
                ),
            ),
            (
                "every 3d",
                Box::new(
                    |e| matches!(e, ScheduleExpr::Interval { every } if *every == ChronoDuration::days(3)),
                ),
            ),
            (
                "in 30m",
                Box::new(
                    |e| matches!(e, ScheduleExpr::Interval { every } if *every == ChronoDuration::minutes(30)),
                ),
            ),
            (
                "daily at 09:00",
                Box::new(|e| matches!(e, ScheduleExpr::Daily { hour: 9, minute: 0 })),
            ),
            (
                "daily at 6pm",
                Box::new(|e| {
                    matches!(
                        e,
                        ScheduleExpr::Daily {
                            hour: 18,
                            minute: 0
                        }
                    )
                }),
            ),
            (
                "daily at 6:30pm",
                Box::new(|e| {
                    matches!(
                        e,
                        ScheduleExpr::Daily {
                            hour: 18,
                            minute: 30
                        }
                    )
                }),
            ),
            (
                "daily at 12am",
                Box::new(|e| matches!(e, ScheduleExpr::Daily { hour: 0, minute: 0 })),
            ),
            (
                "every morning",
                Box::new(|e| matches!(e, ScheduleExpr::Daily { hour: 9, minute: 0 })),
            ),
            (
                "every evening",
                Box::new(|e| {
                    matches!(
                        e,
                        ScheduleExpr::Daily {
                            hour: 18,
                            minute: 0
                        }
                    )
                }),
            ),
            (
                "every weekday at 09:30",
                Box::new(|e| {
                    matches!(
                        e,
                        ScheduleExpr::Weekday {
                            hour: 9,
                            minute: 30
                        }
                    )
                }),
            ),
            (
                "weekly on Monday at 10:00",
                Box::new(|e| {
                    matches!(
                        e,
                        ScheduleExpr::Weekly {
                            weekday: Weekday::Mon,
                            hour: 10,
                            minute: 0
                        }
                    )
                }),
            ),
            (
                "weekly on fri at 5pm",
                Box::new(|e| {
                    matches!(
                        e,
                        ScheduleExpr::Weekly {
                            weekday: Weekday::Fri,
                            hour: 17,
                            minute: 0
                        }
                    )
                }),
            ),
            (
                "every sunday at 8am",
                Box::new(|e| {
                    matches!(
                        e,
                        ScheduleExpr::Weekly {
                            weekday: Weekday::Sun,
                            hour: 8,
                            minute: 0
                        }
                    )
                }),
            ),
            (
                "monthly on 1 at 9am",
                Box::new(|e| {
                    matches!(
                        e,
                        ScheduleExpr::Monthly {
                            day: 1,
                            hour: 9,
                            minute: 0
                        }
                    )
                }),
            ),
            (
                "monthly on 15 at 18:45",
                Box::new(|e| {
                    matches!(
                        e,
                        ScheduleExpr::Monthly {
                            day: 15,
                            hour: 18,
                            minute: 45
                        }
                    )
                }),
            ),
            (
                "*/5 * * * *",
                Box::new(|e| matches!(e, ScheduleExpr::Cron(_))),
            ),
            (
                "30 9 * * 1-5",
                Box::new(|e| matches!(e, ScheduleExpr::Cron(_))),
            ),
            (
                "0 0 1 1 *",
                Box::new(|e| matches!(e, ScheduleExpr::Cron(_))),
            ),
            (
                "0 12 * * 0,6",
                Box::new(|e| matches!(e, ScheduleExpr::Cron(_))),
            ),
        ];
        for (expr, check) in ok {
            let parsed =
                ScheduleExpr::parse(expr).unwrap_or_else(|e| panic!("'{expr}' should parse: {e}"));
            assert!(
                check(&parsed),
                "'{expr}' parsed to the wrong variant: {parsed:?}"
            );
        }

        // Rejections — including the incident shapes: 5-word garbage that
        // Python's word-count guard once fed to int('at'), and garbage that
        // the +1-day fallback once silently re-armed daily.
        for bad in [
            "",
            "whenever i feel like it",
            "every 3 potatoes",
            "sometime after lunch maybe ok",
            "monthly on 31 at 9am", // short-month drift — rejected like Python
            "daily at 99:99",
            "daily at 13pm",
            "every 0m",
            "weekly on funday at 9am",
        ] {
            assert!(
                ScheduleExpr::parse(bad).is_err(),
                "'{bad}' should be rejected"
            );
        }
    }

    #[test]
    fn cron_dow_is_standard_not_crate_ordinals() {
        // Standard cron: 1 = Monday. The `cron` crate: 1 = Sunday. The
        // translator must make "0 9 * * 1" fire on a MONDAY — if this test
        // fails, every documented weekday cron fires a day off.
        let e = ScheduleExpr::parse("0 9 * * 1").unwrap();
        let next = e.next_run_after(local(2026, 8, 12, 12, 0)).unwrap(); // a Wednesday
        assert_eq!(next.weekday(), Weekday::Mon);

        // 1-5 = Mon-Fri: from Friday 10:00, next 09:30 fire is MONDAY.
        let e = ScheduleExpr::parse("30 9 * * 1-5").unwrap();
        let next = e.next_run_after(local(2026, 8, 14, 10, 0)).unwrap(); // Friday
        assert_eq!(next.weekday(), Weekday::Mon);
        assert_eq!(fmt_minute(next), "2026-08-17T09:30");

        // 0,6 = weekend; 7 also = Sunday; a range ending at 7 wraps.
        let e = ScheduleExpr::parse("0 12 * * 0,6").unwrap();
        let next = e.next_run_after(local(2026, 8, 12, 12, 0)).unwrap();
        assert!(matches!(next.weekday(), Weekday::Sat | Weekday::Sun));
        let e = ScheduleExpr::parse("0 12 * * 7").unwrap();
        assert_eq!(
            e.next_run_after(local(2026, 8, 12, 12, 0))
                .unwrap()
                .weekday(),
            Weekday::Sun
        );
        let e = ScheduleExpr::parse("0 12 * * 5-7").unwrap(); // Fri..Sun
        let next = e.next_run_after(local(2026, 8, 12, 12, 0)).unwrap(); // Wed
        assert_eq!(next.weekday(), Weekday::Fri);
    }

    // ---- next-run correctness around boundaries --------------------------

    #[test]
    fn a_fired_daily_is_not_handed_the_repeated_hour_again() {
        // Runs where the zone has a fall-back (this Mac, and any TZ=America/*
        // run); `measured` says so, since a UTC host has no repeated hour.
        let n = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap().and_hms_opt(1, 0, 0).unwrap();
        let LocalResult::Ambiguous(a, b) = Local.from_local_datetime(&n) else {
            eprintln!("measured=false: no repeated hour in this zone");
            return;
        };
        let (first, second) = (a.min(b), a.max(b));
        assert_eq!(resolve_local(n), Some(first));
        let expr = ScheduleExpr::parse("daily at 1am").unwrap();
        let next = expr.next_run_after(first + ChronoDuration::seconds(6)).unwrap();
        assert_eq!(next.date_naive(), NaiveDate::from_ymd_opt(2026, 11, 2).unwrap());
        assert!(fall_back_held("2026-11-01T01:00", first.timestamp(), first + ChronoDuration::minutes(30)));
        assert!(!fall_back_held("2026-11-01T01:00", first.timestamp(), second));
    }

    #[test]
    fn an_interval_across_the_repeated_hour_waits_for_the_second_occurrence() {
        let (first, second) = (1_000, 4_600);
        assert!(held_for_second_occurrence(first, second, 1_300, 1_330), "ran after the first: wait");
        assert!(!held_for_second_occurrence(first, second, 1_300, second), "the second has come");
        assert!(!held_for_second_occurrence(first, second, 900, 1_000), "not run yet: the first is due");
    }

    #[test]
    fn next_run_month_and_week_boundaries() {
        // Monthly across a month boundary: Jan 31 -> Feb 1.
        let e = ScheduleExpr::parse("monthly on 1 at 9am").unwrap();
        assert_eq!(
            fmt_minute(e.next_run_after(local(2026, 1, 31, 12, 0)).unwrap()),
            "2026-02-01T09:00"
        );
        // Same day before the time: today.
        assert_eq!(
            fmt_minute(e.next_run_after(local(2026, 2, 1, 8, 0)).unwrap()),
            "2026-02-01T09:00"
        );
        // STRICTLY after: at the exact minute, next month.
        assert_eq!(
            fmt_minute(e.next_run_after(local(2026, 2, 1, 9, 0)).unwrap()),
            "2026-03-01T09:00"
        );
        // December -> January (year boundary).
        assert_eq!(
            fmt_minute(e.next_run_after(local(2026, 12, 15, 0, 0)).unwrap()),
            "2027-01-01T09:00"
        );

        // Daily across a month boundary.
        let e = ScheduleExpr::parse("daily at 09:00").unwrap();
        assert_eq!(
            fmt_minute(e.next_run_after(local(2026, 1, 31, 10, 0)).unwrap()),
            "2026-02-01T09:00"
        );

        // Weekly wrap: 2026-08-10 is a Monday; after Monday 11:00, the next
        // Monday-10:00 is seven days out.
        let e = ScheduleExpr::parse("weekly on monday at 10:00").unwrap();
        assert_eq!(
            fmt_minute(e.next_run_after(local(2026, 8, 10, 11, 0)).unwrap()),
            "2026-08-17T10:00"
        );
        assert_eq!(
            fmt_minute(e.next_run_after(local(2026, 8, 10, 9, 0)).unwrap()),
            "2026-08-10T10:00"
        );

        // Weekday skips the weekend: Friday 18:00 -> Monday.
        let e = ScheduleExpr::parse("every weekday at 09:30").unwrap();
        let next = e.next_run_after(local(2026, 8, 14, 18, 0)).unwrap(); // Friday evening
        assert_eq!(fmt_minute(next), "2026-08-17T09:30");
        assert_eq!(next.weekday(), Weekday::Mon);

        // Interval: anchored on `after`, not wall-aligned.
        let e = ScheduleExpr::parse("every 90m").unwrap();
        assert_eq!(
            fmt_minute(e.next_run_after(local(2026, 8, 10, 23, 0)).unwrap()),
            "2026-08-11T00:30"
        );
    }

    // ---- RR-0060: missed runs, skip vs catch-up, cap ---------------------

    #[test]
    fn missed_runs_skip_vs_catchup_and_cap() {
        let e = ScheduleExpr::parse("every 10m").unwrap();
        let t0 = local(2026, 8, 10, 10, 0);
        let now = t0 + ChronoDuration::hours(2); // 12 occurrences due

        let skip = runs_due(&e, t0, now, MissedRunPolicy::Skip);
        assert_eq!(skip.runs.len(), 1);
        assert_eq!(fmt_minute(skip.runs[0]), "2026-08-10T12:00"); // the LATEST
        assert_eq!(skip.overflow, 11); // the skipped ones are REPORTED
        assert!(!skip.truncated_scan);

        let catch = runs_due(&e, t0, now, MissedRunPolicy::CatchUp);
        assert_eq!(catch.runs.len(), CATCH_UP_CAP); // capped at 10
        assert_eq!(fmt_minute(catch.runs[0]), "2026-08-10T10:10"); // oldest first
        assert_eq!(catch.overflow, 2); // 12 due - 10 kept, reported

        // Nothing due -> empty either way.
        let none = runs_due(
            &e,
            t0,
            t0 + ChronoDuration::minutes(5),
            MissedRunPolicy::CatchUp,
        );
        assert!(none.runs.is_empty());
        assert_eq!(none.overflow, 0);

        // A year of every-1m: the scan bound announces itself.
        let e1 = ScheduleExpr::parse("every 1m").unwrap();
        let huge = runs_due(
            &e1,
            t0,
            t0 + ChronoDuration::days(365),
            MissedRunPolicy::Skip,
        );
        assert!(huge.truncated_scan);
        assert_eq!(huge.runs.len(), 1);
        assert!(huge.overflow >= SCAN_LIMIT - 1);
    }

    #[test]
    fn retry_policy_backoff_doubles_and_caps() {
        let r = RetryPolicy {
            max_attempts: 5,
            base_delay_ms: 100,
            max_delay_ms: 500,
        };
        assert_eq!(r.delay(1).as_millis(), 100);
        assert_eq!(r.delay(2).as_millis(), 200);
        assert_eq!(r.delay(3).as_millis(), 400);
        assert_eq!(r.delay(4).as_millis(), 500); // capped
        assert_eq!(r.delay(40).as_millis(), 500); // no overflow panic
    }

    // ---- RR-0058: CRUD + audit against the live schema -------------------

    fn make_row(id: &str, session: &str, expr: Option<&str>, next_run: &str) -> DurableSchedule {
        let now_ts = chrono::Utc::now().timestamp();
        let mut m = Map::new();
        m.insert("id".into(), Value::from(id));
        m.insert("title".into(), Value::from(format!("t-{id}")));
        m.insert("session".into(), Value::from(session));
        m.insert("command".into(), Value::from("do the thing"));
        m.insert("kind".into(), Value::from("tmux"));
        m.insert(
            "sched_type".into(),
            Value::from(if expr.is_some() { "recurring" } else { "once" }),
        );
        m.insert("recurrence".into(), Value::Null);
        m.insert("run_at".into(), Value::from(next_run));
        m.insert("next_run".into(), Value::from(next_run));
        m.insert("last_run".into(), Value::Null);
        m.insert("enabled".into(), Value::from(1));
        m.insert("run_count".into(), Value::from(0));
        m.insert(
            "schedule_expr".into(),
            expr.map(Value::from).unwrap_or(Value::Null),
        );
        m.insert("watch".into(), Value::from(0));
        m.insert("watch_timeout".into(), Value::from(120));
        m.insert("done_pattern".into(), Value::Null);
        m.insert("done_action".into(), Value::from("disable"));
        m.insert("trigger_on".into(), Value::Null);
        m.insert("trigger_cooldown".into(), Value::from(120));
        m.insert("trigger_sessions".into(), Value::Null);
        m.insert("exit_actions".into(), Value::Null);
        m.insert("created".into(), Value::from(now_ts));
        m.insert("updated".into(), Value::from(now_ts));
        m.insert("deleted".into(), Value::Null);
        DurableSchedule::from_map(m)
    }

    /// AMUX-4769. A column the caller did not set gets its DB DEFAULT; a column
    /// the caller DID set is stored as given.
    ///
    /// Both directions, because they fail in opposite ways and only one of them
    /// is loud. Omitting a `NOT NULL DEFAULT` column used to abort the insert —
    /// that is the 17 red tests this card was filed for, and any fixture here
    /// would catch it. Dropping a column the caller SET would be silent: a
    /// schedule created with `worktree: 1` would quietly store 0 and simply
    /// never run in a worktree, with nothing to notice. Nothing tested that
    /// direction before, and the fix moved exactly the code that decides it.
    #[tokio::test]
    async fn an_unset_column_takes_its_default_and_a_set_one_is_stored_as_given() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                // Built WITHOUT worktree/fan_out, like every fixture here and
                // like any caller written before migration 0079.
                let unset = make_row("SCHED-4769A", "amux", None, "2026-09-18T04:00");
                assert!(
                    unset.raw.get("worktree").is_none(),
                    "fixture must not set it"
                );
                insert_schedule(conn, &unset)?;

                // Set explicitly, like the HTTP create path.
                let mut set = make_row("SCHED-4769B", "amux", None, "2026-09-18T04:00");
                set.raw.insert("worktree".into(), Value::from(1));
                set.raw.insert("fan_out".into(), Value::from(1));
                insert_schedule(conn, &set)?;

                // And explicitly null, which means "no value" and so the default.
                let mut nulled = make_row("SCHED-4769C", "amux", None, "2026-09-18T04:00");
                nulled.raw.insert("worktree".into(), Value::Null);
                insert_schedule(conn, &nulled)?;

                let read = |id: &str, col: &str| -> rusqlite::Result<i64> {
                    conn.query_row(
                        &format!("SELECT {col} FROM schedules WHERE id=?1"),
                        [id],
                        |r| r.get(0),
                    )
                };
                assert_eq!(
                    read("SCHED-4769A", "worktree")?,
                    0,
                    "unset must take the default"
                );
                assert_eq!(read("SCHED-4769A", "fan_out")?, 0);
                // THE SILENT DIRECTION: a value the caller set must survive.
                assert_eq!(
                    read("SCHED-4769B", "worktree")?,
                    1,
                    "a set value was dropped"
                );
                assert_eq!(
                    read("SCHED-4769B", "fan_out")?,
                    1,
                    "a set value was dropped"
                );
                assert_eq!(
                    read("SCHED-4769C", "worktree")?,
                    0,
                    "explicit null means the default"
                );

                // The same rule covers every other NOT NULL DEFAULT column on
                // this table, which is why the fix is at the seam: these were
                // one `ALTER TABLE` away from the identical failure.
                assert_eq!(read("SCHED-4769A", "watch_timeout")?, 120);
                assert_eq!(read("SCHED-4769A", "trigger_cooldown")?, 120);
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
    }

    /// gtm-engine, 2026-10-07 (SCHED-173): a rule-10 lane's shell schedule
    /// runs with its own worker token, whose hash exists only while it runs.
    #[tokio::test]
    async fn a_shell_run_speaks_as_its_lane_with_its_own_worker_token() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/w.env"), "AMUX_CONTRACT_DONE=1\n").unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let runs = home.path().join("worker-tokens/w.runs");
        let (store, _dir) = store();
        let state = crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let mut sched = make_row("SCHED-T", "w", None, "");
        sched.raw.insert("kind".into(), Value::from("shell"));
        sched.raw.insert("command".into(), Value::from(format!(
            "test -n \"$AMUX_WORKER_TOKEN\" && echo runs=$(ls '{}' | wc -l | tr -d ' ')", runs.display())));
        let out = LiveDeliverer::new(state).deliver(&sched, "test").await;
        let o = out.shell_output().expect("the shell run happened");
        assert_eq!(o.exit_code, 0, "the run had a token: {}", o.tail);
        assert!(o.tail.contains("runs=1"), "one run hash while it ran: {}", o.tail);
        assert_eq!(std::fs::read_dir(&runs).map(|d| d.count()).unwrap_or(0), 0, "and none after");
    }

    // ---- cicd-two-minutes item 1: a shell run survives a server restart ----

    fn shell_test_state(store: &SharedStore) -> crate::api::AppState {
        crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    /// A shell schedule whose command waits for `gate` to exist, so the test
    /// decides when the run ends relative to the "restart".
    fn gated_shell_row(id: &str, gate: &std::path::Path, tail: &str) -> DurableSchedule {
        let mut row = make_row(id, "", None, "2020-01-01T00:00");
        row.raw.insert("kind".into(), Value::from("shell"));
        row.raw.insert("command".into(), Value::from(format!(
            "echo before-restart; while [ ! -f '{}' ]; do sleep 0.05; done; {tail}", gate.display())));
        row
    }

    async fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
        for _ in 0..200 {
            if f() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// Start the run as the server would, wait until its process is up and has
    /// printed, then drop the watcher the way a dying server drops it.
    async fn start_then_kill_the_server(store: &SharedStore, row: &DurableSchedule, run_id: i64) -> super::super::shell_detached::RunFiles {
        let live = LiveDeliverer::new(shell_test_state(store));
        let row_bg = row.clone();
        let task = tokio::spawn(async move {
            super::super::shell_detached::SHELL_RUN_ID.scope(run_id, async move { live.deliver(&row_bg, "cron-rs").await }).await
        });
        let dir = shell_runs_dir(row.id());
        let mut found = None;
        wait_for("the run's pid and first output", || {
            found = super::super::shell_detached::find_run(&dir, run_id).map(|(f, _)| f);
            found.as_ref().is_some_and(|f| f.read_pid().is_some()
                && std::fs::read_to_string(f.stdout()).unwrap_or_default().contains("before-restart"))
        })
        .await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled(), "the old server's watcher is gone");
        found.unwrap()
    }

    fn reconcile(store: &SharedStore) -> ShellReconcile {
        let slot = Arc::new(std::sync::Mutex::new(None));
        let w = slot.clone();
        store.write(move |conn| {
            *w.lock().unwrap() = Some(reconcile_shell_runs_at_startup(conn)?);
            // The cron reconciler runs after it at startup and must not take an adopted row.
            assert_eq!(fail_orphaned_cron_runs(conn)?, 0, "an adopted cron shell row is not an orphaned delivery");
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let r = slot.lock().unwrap().take().unwrap();
        sweep_after_reconcile(&r.adopted.iter().map(|a| a.run_id).collect::<Vec<_>>());
        r
    }

    fn run_row(store: &SharedStore, sid: &str) -> (i64, String, Option<i64>, String, String) {
        let conn = store.read().unwrap();
        conn.query_row(
            "SELECT (SELECT COUNT(*) FROM schedule_runs WHERE schedule_id=?1), status, exit_code,
                    COALESCE(output_tail,''), COALESCE(note,'') FROM schedule_runs WHERE schedule_id=?1 ORDER BY id DESC LIMIT 1",
            [sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap()
    }

    /// The server dies mid-run; the child keeps going; the next server adopts
    /// it, and the run's REAL exit code and output land on its one row.
    #[tokio::test]
    async fn a_shell_run_still_running_at_a_restart_is_adopted_and_recorded_once() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::api::settings::test_env::set_home(home.path());
        let gate = home.path().join("go");
        let (store, _dir) = store();
        let row = gated_shell_row("SCHED-ADOPT", &gate, "echo after-restart; echo why >&2; exit 7");
        let row_w = row.clone();
        let slot = Arc::new(std::sync::Mutex::new(None));
        let w = slot.clone();
        store.write(move |conn| {
            insert_schedule(conn, &row_w)?;
            conn.execute("UPDATE schedules SET kind='shell' WHERE id='SCHED-ADOPT'", [])?;
            *w.lock().unwrap() = Some(claim_manual_shell_run(conn, "SCHED-ADOPT", "manual:test")?);
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let run_id = slot.lock().unwrap().unwrap().run_id();

        let files = start_then_kill_the_server(&store, &row, run_id).await;
        let pid = files.read_pid().unwrap();
        assert!(super::super::shell_detached::pid_alive(pid), "the child outlives the server that started it");
        assert!(files.read_rc().is_none());

        let r = reconcile(&store);
        assert_eq!((r.adopted.len(), r.lost.len()), (1, 0), "{r:?}");
        assert!(!r.adopted[0].finished_while_down);
        assert_eq!(run_row(&store, "SCHED-ADOPT").1, "running", "an adopted run is not interrupted");

        std::fs::write(&gate, b"").unwrap();
        let a = r.adopted.into_iter().next().unwrap();
        complete_adopted_shell_run(store.clone(), Arc::new(LiveDeliverer::new(shell_test_state(&store))), a).await;

        let (count, status, code, tail, note) = run_row(&store, "SCHED-ADOPT");
        assert_eq!(count, 1, "no duplicate row");
        assert_eq!((status.as_str(), code), ("error", Some(7)), "the real exit code, not interrupted: {note}");
        assert!(tail.contains("before-restart") && tail.contains("after-restart") && tail.contains("why"), "{tail}");
        assert!(!note.contains("interrupted"), "{note}");
        let log = std::fs::read_to_string(files.log()).unwrap();
        assert!(log.contains("after-restart") && log.contains("[exit 7]"), "{log}");
        assert!(!files.stdout().exists() && !files.meta().exists(), "run files are cleaned once recorded");

        // A second startup finds nothing to adopt or lose: recorded once.
        let again = reconcile(&store);
        assert_eq!((again.adopted.len(), again.lost.len()), (0, 0));
        assert_eq!(run_row(&store, "SCHED-ADOPT").0, 1);
    }

    /// The run ended while no server was up: its exit code is on disk and is
    /// what gets recorded. A cron fire's row (delivery NULL) this time.
    #[tokio::test]
    async fn a_shell_run_that_finished_while_the_server_was_down_records_its_exit_code() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::api::settings::test_env::set_home(home.path());
        let gate = home.path().join("go");
        let (store, _dir) = store();
        let row = gated_shell_row("SCHED-DOWN", &gate, "echo finished-while-down; exit 3");
        let row_w = row.clone();
        let slot = Arc::new(std::sync::Mutex::new(0i64));
        let w = slot.clone();
        store.write(move |conn| {
            insert_schedule(conn, &row_w)?;
            conn.execute("UPDATE schedules SET kind='shell' WHERE id='SCHED-DOWN'", [])?;
            conn.execute("INSERT INTO schedule_runs (schedule_id, ran_at, status, note, source, delivery)
                          VALUES ('SCHED-DOWN', 1, 'running', 'fired; delivery pending', 'cron-rs', NULL)", [])?;
            *w.lock().unwrap() = conn.last_insert_rowid();
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let run_id = *slot.lock().unwrap();

        let files = start_then_kill_the_server(&store, &row, run_id).await;
        std::fs::write(&gate, b"").unwrap();
        wait_for("the exit code on disk", || files.read_rc().is_some()).await;

        let r = reconcile(&store);
        assert_eq!((r.adopted.len(), r.lost.len()), (1, 0), "{r:?}");
        assert!(r.adopted[0].finished_while_down && r.adopted[0].cron);
        let a = r.adopted.into_iter().next().unwrap();
        complete_adopted_shell_run(store.clone(), Arc::new(LiveDeliverer::new(shell_test_state(&store))), a).await;

        let (count, status, code, tail, note) = run_row(&store, "SCHED-DOWN");
        assert_eq!(count, 1);
        assert_eq!((status.as_str(), code), ("error", Some(3)), "{note}");
        assert!(tail.contains("finished-while-down"), "{tail}");
        let last: String = store.read().unwrap()
            .query_row("SELECT last_delivery FROM schedules WHERE id='SCHED-DOWN'", [], |r| r.get(0)).unwrap();
        assert_eq!(last, "error", "the schedule row carries the adopted run's outcome");
    }

    /// Only a run whose process is gone with no exit code (or that left no
    /// files) is lost, and it is recorded interrupted, not left running.
    #[tokio::test]
    async fn a_shell_run_whose_process_died_without_an_exit_code_is_lost() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::api::settings::test_env::set_home(home.path());
        let (store, _dir) = store();
        let ids = Arc::new(std::sync::Mutex::new(Vec::new()));
        let w = ids.clone();
        store.write(move |conn| {
            for sid in ["SCHED-DEAD", "SCHED-NOFILES"] {
                conn.execute("INSERT INTO schedule_runs (schedule_id, ran_at, status, note, source, delivery)
                              VALUES (?1, 1, 'running', 'started on host; result pending', 'manual:t', 'shell')", [sid])?;
                w.lock().unwrap().push(conn.last_insert_rowid());
            }
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let dead_id = ids.lock().unwrap()[0];
        // A process that has exited, as the dead run's pid.
        let mut gone = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let gone_pid = gone.id() as i32;
        gone.wait().unwrap();
        let files = super::super::shell_detached::new_run_files(&shell_runs_dir("SCHED-DEAD"), 30).unwrap();
        files.write_meta(&super::super::shell_detached::RunMeta {
            run_id: Some(dead_id), schedule_id: "SCHED-DEAD".into(), started_ms: 1, attempt: 1, token_path: None,
        }).unwrap();
        std::fs::write(files.pid(), gone_pid.to_string()).unwrap();

        let r = reconcile(&store);
        assert_eq!((r.adopted.len(), r.lost.len()), (0, 2), "{r:?}");
        for sid in ["SCHED-DEAD", "SCHED-NOFILES"] {
            let (_, status, _, _, note) = run_row(&store, sid);
            assert_eq!(status, "interrupted", "{sid}: {note}");
        }
        assert!(!files.meta().exists(), "a lost run's leftovers are swept");
    }

    /// mixpeek-meta-worker, 12-12: SCHED-4241 run by hand stayed due and
    /// fired again three minutes later, posting the owner's report twice.
    #[tokio::test]
    async fn a_one_off_run_by_hand_is_done_and_a_recurring_one_is_not() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                let mut once = make_row("SCHED-ONCE", "lane", None, "2026-12-12T08:30");
                once.raw.insert("kind".into(), Value::from("shell"));
                once.raw.insert("sched_type".into(), Value::from("once"));
                insert_schedule(conn, &once)?;
                let mut every = make_row("SCHED-EVERY", "lane", Some("*/5 * * * *"), "2026-12-12T08:30");
                every.raw.insert("kind".into(), Value::from("shell"));
                insert_schedule(conn, &every)?;
                claim_manual_shell_run(conn, "SCHED-ONCE", "manual")?;
                claim_manual_shell_run(conn, "SCHED-EVERY", "manual")?;
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await
            .unwrap();
        let read = |id: &'static str| {
            let conn = store.read().unwrap();
            conn.query_row("SELECT COALESCE(enabled,1), COALESCE(disabled_reason,'') FROM schedules WHERE id=?1", [id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).unwrap()
        };
        let (on, why) = read("SCHED-ONCE");
        assert_eq!(on, 0, "a one-off run by hand does not fire again at its time");
        assert!(why.starts_with("one-shot: run by hand"), "{why}");
        assert_eq!(read("SCHED-EVERY").0, 1, "a recurring schedule run by hand keeps its schedule");
    }

    #[tokio::test]
    async fn an_event_run_gets_its_own_row_while_a_tap_attaches() {
        let (store, _dir) = store();
        let claims = store
            .write_async(|conn| {
                let mut row = make_row("SCHED-HOOK", "hook", None, "2026-12-15T00:00");
                row.raw.insert("kind".into(), Value::from("shell"));
                insert_schedule(conn, &row)?;
                let first = claim_shell_run(conn, "SCHED-HOOK", "event:worker.deleted", true)?;
                let second = claim_shell_run(conn, "SCHED-HOOK", "event:worker.deleted", true)?;
                let tap = claim_shell_run(conn, "SCHED-HOOK", "manual:browser", false)?;
                assert!(first.started() && second.started(), "a second event while the first runs is its own run");
                assert_ne!(first.run_id(), second.run_id());
                assert!(!tap.started(), "a Run now tap still attaches to the run in flight");
                let running: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM schedule_runs WHERE schedule_id='SCHED-HOOK' AND status='running'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(running, 2);
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await;
        claims.unwrap();
    }

    #[tokio::test]
    async fn manual_shell_claim_is_visible_immediately_and_dedupes_overlap() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                let mut row = make_row(
                    "SCHED-173",
                    "gtm-ticker",
                    Some("7 */4 * * *"),
                    "2026-09-03T20:07",
                );
                row.raw.insert("kind".into(), Value::from("shell"));
                insert_schedule(conn, &row)?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();

        async fn claim(store: &SharedStore, source: &'static str) -> ShellRunClaim {
            let slot = Arc::new(std::sync::Mutex::new(None));
            let slot_w = slot.clone();
            store
                .write_async(move |conn| {
                    let got = claim_manual_shell_run(conn, "SCHED-173", source)?;
                    *slot_w.lock().unwrap() = Some(got);
                    Ok(WriteOutcome {
                        applied: got.started(),
                        events: vec![],
                    })
                })
                .await
                .unwrap();
            let got = slot.lock().unwrap().take().unwrap();
            got
        }
        let first = claim(&store, "manual:browser-a").await;
        let second = claim(&store, "manual:browser-b").await;
        assert!(first.started());
        assert_eq!(
            second,
            ShellRunClaim::AlreadyRunning {
                run_id: first.run_id(),
                ran_at: first.ran_at(),
            },
            "a second tab must attach to the running row, not launch another side effect"
        );
        let conn = store.read().unwrap();
        let (status, note, runs): (String, String, i64) = conn
            .query_row(
                "SELECT sr.status, sr.note, s.run_count FROM schedule_runs sr
                 JOIN schedules s ON s.id=sr.schedule_id WHERE sr.id=?1",
                [first.run_id()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert!(note.contains("result pending"));
        assert_eq!(runs, 1, "a deduped tap is not another run");

        drop(conn);
        let run_id = first.run_id();
        store
            .write_async(move |conn| {
                conn.execute(
                    "UPDATE schedules SET last_delivery='error', last_refusal_reason='an older failure' WHERE id='SCHED-173'",
                    [],
                )?;
                finish_manual_shell_run(
                    conn,
                    run_id,
                    &RunOutcome::ShellOk {
                        note: Some("exit 0; anomaly relayed".into()),
                        output: None,
                    },
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        {
            let conn = store.read().unwrap();
            let (d, r): (Option<String>, Option<String>) = conn
                .query_row("SELECT last_delivery, last_refusal_reason FROM schedules WHERE id='SCHED-173'", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(
                (d.as_deref(), r.as_deref()),
                (Some(RunOutcome::ShellOk { note: None, output: None }.status()), None),
                "a manual run's outcome replaces the schedule's stale failure"
            );
        }
        let third = claim(&store, "manual:browser-c").await;
        assert!(
            third.started(),
            "a terminal prior run must not block a new run"
        );
        assert_ne!(third.run_id(), first.run_id());

        store
            .write_async(|conn| {
                let n = fail_orphaned_manual_shell_runs(conn)?;
                assert_eq!(n, 1, "only the still-running third attempt is orphaned");
                Ok(WriteOutcome {
                    applied: n > 0,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let conn = store.read().unwrap();
        let orphan_status: String = conn
            .query_row(
                "SELECT status FROM schedule_runs WHERE id=?1",
                [third.run_id()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_status, "interrupted", "a restart mid-run is not a failure of the command");
    }

    #[tokio::test]
    async fn crud_and_audit_rows_with_attribution() {
        let (store, _dir) = store();
        // Create (minted id + audit row, like the API will do).
        let created_id = store
            .write_async(|conn| {
                let id = mint_schedule_id(conn)?;
                let row = make_row(&id, "alpha", Some("daily at 09:00"), "2026-08-10T09:00");
                insert_schedule(conn, &row)?;
                insert_audit(
                    conn,
                    &id,
                    "created",
                    "",
                    "{\"title\":\"t\"}",
                    "api-create",
                    "tester",
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        assert!(created_id.applied);

        let conn = store.read().unwrap();
        let all = list_schedules(&conn, None).unwrap();
        assert_eq!(all.len(), 1);
        let id = all[0].id().to_string();
        assert_eq!(id, "SCHED-1"); // Python's counter format, shared table
                                   // Scope: bound to alpha, invisible to beta.
        assert_eq!(list_schedules(&conn, Some("alpha")).unwrap().len(), 1);
        assert_eq!(list_schedules(&conn, Some("beta")).unwrap().len(), 0);
        let (by, src): (String, String) = conn
            .query_row(
                "SELECT by_who, source FROM schedule_audit WHERE schedule_id=?1 AND field='created'",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(by, "tester");
        assert_eq!(src, "api-create");
        drop(conn);

        // Update: disable, audited.
        let uid = id.clone();
        store
            .write_async(move |conn| {
                let mut s = get_schedule(conn, &uid)?.unwrap();
                s.set("enabled", Value::from(0));
                s.set("updated", Value::from(chrono::Utc::now().timestamp()));
                update_schedule(conn, &s)?;
                insert_audit(conn, &uid, "enabled", "1", "0", "api-patch", "tester")?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();

        // Delete: soft, idempotent, audited.
        let did = id.clone();
        store
            .write_async(move |conn| {
                let n = soft_delete_schedule(conn, &did, chrono::Utc::now().timestamp())?;
                assert_eq!(n, 1);
                let again = soft_delete_schedule(conn, &did, chrono::Utc::now().timestamp())?;
                assert_eq!(again, 0); // idempotent — no second audit row
                insert_audit(conn, &did, "deleted", "{}", "now", "api-delete", "tester")?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();

        let conn = store.read().unwrap();
        assert_eq!(list_schedules(&conn, None).unwrap().len(), 0); // gone from list
        assert!(get_schedule(&conn, &id).unwrap().unwrap().is_deleted()); // row survives
        let audit_n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schedule_audit WHERE schedule_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(audit_n, 3); // created + enabled + deleted
    }

    /// A deliverer that looks at `schedule_runs` FROM INSIDE `deliver()` — the
    /// window between CLAIM and RECORD, which is the only place the claim-time
    /// insert is observable and the exact window a lost delivery falls into.
    struct ObservingDeliverer {
        store: SharedStore,
        seen: std::sync::Mutex<Vec<(i64, String)>>,
    }

    #[async_trait::async_trait]
    impl Deliverer for ObservingDeliverer {
        async fn deliver(&self, _sched: &DurableSchedule, _source: &str) -> RunOutcome {
            let conn = self.store.read().unwrap();
            let rows: Vec<(i64, String)> = conn
                .prepare("SELECT id, status FROM schedule_runs WHERE schedule_id='SCHED-2'")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .flatten()
                .collect();
            *self.seen.lock().unwrap() = rows;
            RunOutcome::Delivered {
                submission: "confirmed".into(),
                detail: "sent".into(),
            }
        }
    }

    /// THE WIRING, not the wording. Every other cell here passes with the
    /// claim-time insert DELETED, because RECORD falls back to an insert and the
    /// end state is identical — measured: removing the provisional insert left
    /// 29/29 green. The whole change is about WHEN the row appears, so the only
    /// cell that can prove it looks during delivery.
    #[tokio::test]
    async fn the_fire_is_on_record_before_delivery_is_attempted() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                let row = make_row("SCHED-2", "alpha", Some("every 10m"), "2020-01-01T00:00");
                insert_schedule(conn, &row)?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let obs = ObservingDeliverer {
            store: store.clone(),
            seen: std::sync::Mutex::new(vec![]),
        };
        let mut seen = HashMap::new();
        scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &obs)
            .await
            .unwrap();

        let during = obs.seen.lock().unwrap().clone();
        assert_eq!(
            during.len(),
            1,
            "at delivery time the fire had {} row(s); a delivery lost here would leave \
             last_run advanced and the ledger silent, which is AF-515 exactly",
            during.len()
        );
        assert_eq!(
            during[0].1, "running",
            "the row must be provisional during delivery"
        );

        // And afterwards it is the SAME row, updated — not a second one.
        let conn = store.read().unwrap();
        let after: Vec<(i64, String)> = conn
            .prepare("SELECT id, status FROM schedule_runs WHERE schedule_id='SCHED-2'")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(
            after.len(),
            1,
            "record inserted a second row instead of updating"
        );
        assert_eq!(
            after[0].0, during[0].0,
            "record wrote a DIFFERENT row than the claim"
        );
        assert_eq!(after[0].1, "delivered");
    }

    /// AF-515 — THE REGRESSION THIS CHANGE RISKS. The fire now writes a
    /// provisional row at CLAIM and updates it at RECORD. If RECORD inserted
    /// instead of updating, every fire would leave TWO rows and every count
    /// built on this table would double. One fire, one row.
    #[tokio::test]
    async fn a_delivered_fire_leaves_exactly_one_row_not_two() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                let row = make_row("SCHED-1", "alpha", Some("every 10m"), "2020-01-01T00:00");
                insert_schedule(conn, &row)?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let mut seen = HashMap::new();
        scheduler_tick(
            &store,
            true,
            MissedRunPolicy::Skip,
            &mut seen,
            &StubDeliverer::confirmed(),
        )
        .await
        .unwrap();

        let conn = store.read().unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schedule_runs WHERE schedule_id='SCHED-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            n, 1,
            "the fire left {n} rows; claim-insert + record-insert double-writes"
        );
        let (status, delivery): (String, Option<String>) = conn
            .query_row(
                "SELECT status, delivery FROM schedule_runs WHERE schedule_id='SCHED-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "delivered", "the provisional row was never updated");
        assert_eq!(delivery.as_deref(), Some("direct"));
    }

    /// THE CELL THIS CARD EXISTS FOR. A fire whose delivery outcome is never
    /// recorded — the process dies between DELIVER and RECORD — must leave a row
    /// saying so. Before this change `last_run` advanced and the ledger stayed
    /// silent, so the schedule read as having run: measured on SCHED-321,
    /// 2026-09-05, last_run at 10:26:23Z with zero rows for that schedule and
    /// 192 rows for others the same day.
    ///
    /// The crash is simulated the only honest way available in-process: the
    /// provisional row is what the claim leaves behind, and the startup
    /// reconciler is what a restart runs.
    #[tokio::test]
    async fn a_fire_whose_delivery_is_never_recorded_is_visible_afterwards() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                let row = make_row("SCHED-9", "alpha", Some("every 10m"), "2020-01-01T00:00");
                insert_schedule(conn, &row)?;
                // Exactly what the claim transaction writes, with RECORD never
                // reached.
                conn.execute(
                    "INSERT INTO schedule_runs \
                        (schedule_id, ran_at, status, note, source, delivery, submission) \
                     VALUES ('SCHED-9', 1000, 'running', 'fired; delivery pending', \
                             'cron-rs', NULL, NULL)",
                    [],
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();

        // BEFORE the reconciler: the fire is already on record, which is the
        // whole point — it is no longer indistinguishable from "never fired".
        {
            let conn = store.read().unwrap();
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schedule_runs WHERE schedule_id='SCHED-9'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "the fire left no trace at all — this is the bug");
        }

        let fixed = store
            .write_async(|conn| {
                let n = fail_orphaned_cron_runs(conn)?;
                Ok(WriteOutcome {
                    applied: n > 0,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        assert!(
            fixed.applied,
            "the reconciler did not claim the orphaned cron row"
        );

        let conn = store.read().unwrap();
        let (status, note, delivery): (String, String, Option<String>) = conn
            .query_row(
                "SELECT status, note, delivery FROM schedule_runs WHERE schedule_id='SCHED-9'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            status, "interrupted",
            "an unrecorded fire must not read as delivered"
        );
        assert_ne!(status, "running", "it must not sit provisional forever");
        assert!(
            note.contains("restarted"),
            "the row does not say what happened: {note}"
        );
        assert_eq!(
            delivery.as_deref(),
            Some("unknown"),
            "delivery must not read as achieved"
        );
    }

    /// The two reconcilers must not claim each other's rows. A shell run is
    /// stamped `delivery='shell'` at insert and a provisional cron row has NULL,
    /// which is the only thing separating them; without that predicate the cron
    /// reconciler would rewrite live shell runs on every startup.
    #[tokio::test]
    async fn the_cron_reconciler_leaves_running_shell_rows_alone() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                let row = make_row("SCHED-5", "alpha", Some("every 10m"), "2020-01-01T00:00");
                insert_schedule(conn, &row)?;
                conn.execute(
                    "INSERT INTO schedule_runs \
                        (schedule_id, ran_at, status, note, source, delivery, submission) \
                     VALUES ('SCHED-5', 1000, 'running', 'started on host', 'manual:x', \
                             'shell', NULL)",
                    [],
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let n = store
            .write_async(|conn| {
                let n = fail_orphaned_cron_runs(conn)?;
                Ok(WriteOutcome {
                    applied: n > 0,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        assert!(!n.applied, "the cron reconciler claimed a shell row");
        let conn = store.read().unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM schedule_runs WHERE schedule_id='SCHED-5'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            status, "running",
            "a live shell run was failed by the wrong reconciler"
        );
    }

    #[tokio::test]
    async fn run_now_records_manual_source() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                let row = make_row("SCHED-77", "alpha", Some("every 1h"), "2026-08-10T09:00");
                insert_schedule(conn, &row)?;
                record_run(
                    conn,
                    "SCHED-77",
                    &RunOutcome::Delivered {
                        submission: "confirmed".into(),
                        detail: "sent".into(),
                    },
                    "manual:tester",
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let conn = store.read().unwrap();
        let src: String = conn
            .query_row(
                "SELECT source FROM schedule_runs WHERE schedule_id='SCHED-77'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(src, "manual:tester"); // discriminable from 'cron'/'cron-rs'
        let rc: i64 = conn
            .query_row(
                "SELECT run_count FROM schedules WHERE id='SCHED-77'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rc, 1);
    }

    #[tokio::test]
    async fn run_now_stamps_last_delivery_and_reason_the_same_way_the_cron_path_does() {
        // AF-648's second RECORD site: manual run-now goes through
        // `record_run`, not `fire_one`. Both must agree on what the schedule
        // object reports afterward.
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                let row = make_row("SCHED-78", "alpha", Some("every 1h"), "2026-08-10T09:00");
                insert_schedule(conn, &row)?;
                record_run(
                    conn,
                    "SCHED-78",
                    &RunOutcome::Refused {
                        reason: "target 'alpha' is archived".into(),
                    },
                    "manual:tester",
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let conn = store.read().unwrap();
        let (last_delivery, last_refusal_reason): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT last_delivery, last_refusal_reason FROM schedules WHERE id='SCHED-78'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_delivery.as_deref(), Some("refused"));
        assert_eq!(
            last_refusal_reason.as_deref(),
            Some("target 'alpha' is archived")
        );
    }

    // ---- dual-scheduler: shadow mode fires NOTHING -----------------------

    #[tokio::test]
    async fn shadow_mode_journals_and_fires_nothing() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                let row = make_row("SCHED-1", "alpha", Some("every 10m"), "2020-01-01T00:00");
                insert_schedule(conn, &row)?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();

        let mut seen = HashMap::new();
        let r1 = scheduler_tick(
            &store,
            false,
            MissedRunPolicy::Skip,
            &mut seen,
            &StubDeliverer::confirmed(),
        )
        .await
        .unwrap();
        assert_eq!(
            r1,
            TickReport {
                due: 1,
                shadowed: 1,
                ..Default::default()
            }
        );

        // Second tick: same occurrence, deduped — one shadow event total.
        let r2 = scheduler_tick(
            &store,
            false,
            MissedRunPolicy::Skip,
            &mut seen,
            &StubDeliverer::confirmed(),
        )
        .await
        .unwrap();
        assert_eq!(r2.deduped, 1);
        assert_eq!(r2.shadowed, 0);

        let conn = store.read().unwrap();
        let shadow_n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _amux_state_events
                 WHERE entity_type LIKE '%schedule_shadow%' AND entity_id='SCHED-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(shadow_n, 1);
        // The occurrence it would have fired is IN the journaled mutation.
        let mutation: String = conn
            .query_row(
                "SELECT mutation FROM _amux_state_events WHERE entity_type LIKE '%schedule_shadow%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(mutation.contains("2020-01-01T00:00"), "{mutation}");
        // NOTHING fired: no runs, next_run untouched (Python's to advance).
        let runs: i64 = conn
            .query_row("SELECT COUNT(*) FROM schedule_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(runs, 0);
        let next: String = conn
            .query_row(
                "SELECT next_run FROM schedules WHERE id='SCHED-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(next, "2020-01-01T00:00");
    }

    #[tokio::test]
    async fn a_critical_host_defers_a_fire_without_recording_or_advancing_it() {
        let (store, _dir) = store();
        // Just due: under the starvation floor, so it is held.
        let due = fmt_minute(Local::now() - chrono::Duration::minutes(1));
        let due_w = due.clone();
        store
            .write_async(move |conn| {
                insert_schedule(conn, &make_row("SCHED-1", "alpha", Some("every 10m"), &due_w))?;
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await
            .unwrap();
        let mut seen = HashMap::new();
        crate::runtime_jobs::host_guard::set_level_for_test(Some(crate::runtime_jobs::host_guard::Level::Critical));
        let r = scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &StubDeliverer::confirmed()).await.unwrap();
        assert_eq!((r.due, r.fired, r.deferred, r.errors), (1, 0, 1, 0));
        {
            let conn = store.read().unwrap();
            let runs: i64 = conn.query_row("SELECT COUNT(*) FROM schedule_runs", [], |r| r.get(0)).unwrap();
            let next: String = conn.query_row("SELECT next_run FROM schedules WHERE id='SCHED-1'", [], |r| r.get(0)).unwrap();
            assert_eq!(runs, 0, "a deferral must not be recorded as a run");
            assert_eq!(next, due, "a deferral must leave the schedule due");
            // AF-1660: the row says why it waits and how to get out.
            let (ld, why): (Option<String>, Option<String>) = conn
                .query_row("SELECT last_delivery, last_refusal_reason FROM schedules WHERE id='SCHED-1'", [], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(ld.as_deref(), Some("deferred"));
            let why = why.unwrap_or_default();
            assert!(why.starts_with("deferred: the host is critical") && why.contains("critical=1"), "{why}");
        }
        // Strained is not critical: it fires.
        crate::runtime_jobs::host_guard::set_level_for_test(Some(crate::runtime_jobs::host_guard::Level::Strained));
        let r = scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &StubDeliverer::confirmed()).await.unwrap();
        assert_eq!((r.fired, r.deferred), (1, 0));
        let ld: Option<String> = store.read().unwrap()
            .query_row("SELECT last_delivery FROM schedules WHERE id='SCHED-1'", [], |r| r.get(0)).unwrap();
        assert_ne!(ld.as_deref(), Some("deferred"), "the fire replaces the deferral stamp");
        crate::runtime_jobs::host_guard::set_level_for_test(None);
    }

    /// mixpeek-dev, 2026-11-25: finish-path watchers held 25+ minutes behind
    /// a critical host. A shell schedule marked critical fires on time; an
    /// unmarked shell schedule, and a prompt schedule carrying the flag (the
    /// API refuses it, a hand-edited row can still hold it), stay held.
    #[tokio::test]
    async fn a_critical_shell_schedule_fires_through_a_critical_host() {
        let (store, _dir) = store();
        let due = fmt_minute(Local::now() - chrono::Duration::minutes(1));
        let due_w = due.clone();
        store
            .write_async(move |conn| {
                for (id, kind, critical) in [("SCHED-1", "shell", 1), ("SCHED-2", "shell", 0), ("SCHED-3", "tmux", 1)] {
                    let mut row = make_row(id, "alpha", Some("every 10m"), &due_w);
                    row.set("kind", Value::from(kind));
                    row.set("command", Value::from("true"));
                    row.set("critical", Value::from(critical));
                    insert_schedule(conn, &row)?;
                }
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await
            .unwrap();
        let mut seen = HashMap::new();
        crate::runtime_jobs::host_guard::set_level_for_test(Some(crate::runtime_jobs::host_guard::Level::Critical));
        let r = scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &StubDeliverer::confirmed()).await.unwrap();
        crate::runtime_jobs::host_guard::set_level_for_test(None);
        assert_eq!((r.due, r.fired, r.deferred), (3, 1, 2), "{r:?}");
        let conn = store.read().unwrap();
        let ran: Vec<String> = conn.prepare("SELECT schedule_id FROM schedule_runs").unwrap()
            .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(ran, vec!["SCHED-1".to_string()], "only the critical shell schedule fires");
        let held: String = conn.query_row("SELECT next_run FROM schedules WHERE id='SCHED-3'", [], |r| r.get(0)).unwrap();
        assert_eq!(held, due, "a prompt schedule with the flag stays due");
    }

    /// mixpeek-meta-worker, 2026-11-25: rare-event triggers are prompt
    /// schedules with a cheap `when` check, and on a box critical most of the
    /// day they never looked (SCHED-2887 ran 0 times in 18 minutes). Marked
    /// critical, the check runs on time: a passing one delivers, a failing one
    /// is a skip that wakes nobody, and an unmarked twin stays held.
    #[tokio::test]
    async fn a_critical_prompt_schedule_with_a_when_check_looks_through_a_critical_host() {
        let (store, _dir) = store();
        let due = fmt_minute(Local::now() - chrono::Duration::minutes(1));
        let due_w = due.clone();
        store
            .write_async(move |conn| {
                for (id, check, critical) in [("SCHED-1", "true", 1), ("SCHED-2", "exit 3", 1), ("SCHED-3", "true", 0)] {
                    let mut row = make_row(id, "alpha", Some("every 10m"), &due_w);
                    row.set("when_check", Value::from(check));
                    row.set("critical", Value::from(critical));
                    insert_schedule(conn, &row)?;
                }
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await
            .unwrap();
        let mut seen = HashMap::new();
        let ok = StubDeliverer::confirmed();
        crate::runtime_jobs::host_guard::set_level_for_test(Some(crate::runtime_jobs::host_guard::Level::Critical));
        let r = scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &ok).await.unwrap();
        crate::runtime_jobs::host_guard::set_level_for_test(None);
        assert_eq!((r.due, r.deferred), (3, 1), "{r:?}");
        assert_eq!(ok.calls(), 1, "only the passing check delivers its prompt");
        assert_eq!(run_statuses(&store, "SCHED-1"), vec!["delivered"]);
        assert_eq!(run_statuses(&store, "SCHED-2"), vec!["skipped"], "the failing check looked on time and woke nobody");
        assert!(run_statuses(&store, "SCHED-3").is_empty(), "an unmarked prompt schedule stays held");
        let held: String = store.read().unwrap().query_row("SELECT next_run FROM schedules WHERE id='SCHED-3'", [], |r| r.get(0)).unwrap();
        assert_eq!(held, due);
    }

    /// mixpeek-dev, 2026-11-23: a host critical for hours starved every
    /// schedule. Past the floor, ONE fires per tick, oldest first; the rest wait.
    #[tokio::test]
    async fn a_host_critical_for_long_still_fires_one_starved_schedule_per_tick() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                insert_schedule(conn, &make_row("SCHED-1", "alpha", Some("every 10m"), "2020-01-01T00:00"))?;
                insert_schedule(conn, &make_row("SCHED-2", "beta", Some("every 10m"), "2020-01-01T00:05"))?;
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .await
            .unwrap();
        let mut seen = HashMap::new();
        crate::runtime_jobs::host_guard::set_level_for_test(Some(crate::runtime_jobs::host_guard::Level::Critical));
        let r = scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &StubDeliverer::confirmed()).await.unwrap();
        assert_eq!((r.due, r.fired, r.deferred), (2, 1, 1), "one starved schedule fires, the other waits");
        let ran: String = store.read().unwrap()
            .query_row("SELECT schedule_id FROM schedule_runs", [], |r| r.get(0)).unwrap();
        assert_eq!(ran, "SCHED-1", "the oldest due fires first");
        let r = scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &StubDeliverer::confirmed()).await.unwrap();
        assert_eq!((r.fired, r.deferred), (1, 0), "the next tick gives the other its turn");
        crate::runtime_jobs::host_guard::set_level_for_test(None);
    }

    #[tokio::test]
    async fn firing_mode_records_run_with_source_and_advances() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                insert_schedule(
                    conn,
                    &make_row("SCHED-1", "alpha", Some("every 10m"), "2020-01-01T00:00"),
                )?;
                // A once-type row, also due.
                let mut once = make_row("SCHED-2", "beta", None, "2020-01-01T00:00");
                once.set("sched_type", Value::from("once"));
                insert_schedule(conn, &once)?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();

        let mut seen = HashMap::new();
        let r = scheduler_tick(
            &store,
            true,
            MissedRunPolicy::Skip,
            &mut seen,
            &StubDeliverer::confirmed(),
        )
        .await
        .unwrap();
        assert_eq!(r.due, 2);
        assert_eq!(r.fired, 2);
        assert_eq!(r.errors, 0);

        let conn = store.read().unwrap();
        // Recurring: run recorded with the rust-cron source, next_run in the
        // future, run_count bumped, skip-overflow reported in the note.
        let (src, note): (String, Option<String>) = conn
            .query_row(
                "SELECT source, note FROM schedule_runs WHERE schedule_id='SCHED-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(src, "cron-rs");
        assert!(
            note.unwrap().contains("missed occurrence"),
            "skip overflow must be reported"
        );
        let next: String = conn
            .query_row(
                "SELECT next_run FROM schedules WHERE id='SCHED-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            next.as_str() > "2026-01",
            "next_run should advance to the future: {next}"
        );
        let rc: i64 = conn
            .query_row(
                "SELECT run_count FROM schedules WHERE id='SCHED-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rc, 1);

        // Once: fired then disabled, with the audited run-once flip.
        let enabled: i64 = conn
            .query_row(
                "SELECT enabled FROM schedules WHERE id='SCHED-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(enabled, 0);
        let audit_src: String = conn
            .query_row(
                "SELECT source FROM schedule_audit WHERE schedule_id='SCHED-2' AND field='enabled'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(audit_src, "run-once-rs");
        // A fire event was journaled for each.
        let fire_n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _amux_state_events WHERE entity_type LIKE '%schedule_fire%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fire_n, 2);
    }

    #[tokio::test]
    async fn catch_up_replays_missed_occurrences_capped() {
        let (store, _dir) = store();
        let prev = fmt_minute(Local::now() - ChronoDuration::minutes(45));
        store
            .write_async(move |conn| {
                insert_schedule(
                    conn,
                    &{ let mut row = make_row("SCHED-9", "alpha", Some("every 10m"), &prev); row.raw.insert("kind".into(), Value::from("shell")); row },
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let mut seen = HashMap::new();
        let r = scheduler_tick(
            &store,
            true,
            MissedRunPolicy::CatchUp,
            &mut seen,
            &StubDeliverer::confirmed(),
        )
        .await
        .unwrap();
        assert_eq!(r.fired, 1);
        let conn = store.read().unwrap();
        let runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schedule_runs WHERE schedule_id='SCHED-9'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // 45 minutes of every-10m backlog: occurrences at +0,+10,+20,+30,+40.
        assert_eq!(runs, 5, "catch-up should replay each missed occurrence");
        let catch_notes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schedule_runs WHERE schedule_id='SCHED-9' AND note LIKE 'catch-up%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(catch_notes, 4); // all but the final occurrence are marked
    }

    // ---- AMUX-2647: a non-delivery can never be recorded as `ok` ----------

    /// THE GATE. Rebuilt from the incident's own artifact: SCHED-331 fired
    /// twice on 2026-08-09 (22:56:38 and 22:57:11), both rows read
    /// `status='ok'`, `note='manual run recorded by rust scheduler'`, and
    /// nothing was delivered to any session.
    ///
    /// Asserted at the TYPE and at the ROW, because either alone is theatre:
    /// checking only the row would pass again the moment someone adds a
    /// seventh variant that returns `"ok"`, and checking only the type would
    /// miss a fire path that bypasses `insert_run`.
    #[test]
    fn no_undelivered_outcome_can_report_ok() {
        let undelivered = [
            RunOutcome::Refused {
                reason: "target 'x' is archived".into(),
            },
            RunOutcome::Failed {
                reason: "not submitted — text is sitting in the input box".into(),
            },
            RunOutcome::Queued {
                queue_id: "steer-1".into(),
                detail: "queued (steering)".into(),
            },
            RunOutcome::ShellError {
                note: "exit 1".into(),
                output: None,
            },
        ];
        for o in &undelivered {
            assert_ne!(o.status(), "ok", "{o:?} must not be recordable as ok");
            assert!(!o.landed(), "{o:?} did not land anywhere");
            assert!(
                o.note().is_some(),
                "{o:?} must carry a reason — silence is what sent the owner pressing again"
            );
        }
        // Queued is PENDING, and the trap is that it feels like success.
        assert_eq!(
            RunOutcome::Queued {
                queue_id: "q".into(),
                detail: String::new()
            }
            .status(),
            "queued"
        );
        // The only two that may claim to have landed.
        assert!(RunOutcome::Delivered {
            submission: "confirmed".into(),
            detail: String::new()
        }
        .landed());
        assert!(RunOutcome::ShellOk { note: None, output: None }.landed());
        // ...and only ShellOk yields the word `ok`, from a finished subprocess.
        assert_eq!(RunOutcome::ShellOk { note: None, output: None }.status(), "ok");
        assert_eq!(
            RunOutcome::Delivered {
                submission: "confirmed".into(),
                detail: String::new()
            }
            .status(),
            "delivered"
        );
    }

    /// Rebuilt from the 2026-08-17 specimen, not from a convenient one. SCHED-1
    /// (13:00:25Z) and SCHED-2 (13:30:25Z) each fired, each returned exactly one
    /// `Queued`, each drained from `steering_queue`, and each ran — the daily log
    /// review that found this was itself the message the log said had not been
    /// delivered. The convenient specimen (a Refused) passes either way, which is
    /// why it has to be the Queued one.
    ///
    /// The Refused/Failed/ShellError cases are the load-bearing control: a
    /// predicate that simply returned `false` would satisfy "Queued does not
    /// warn" and silently delete the AMUX-2647 detector this warning exists to
    /// be. Both directions or neither.
    #[test]
    fn a_queued_steer_is_pending_not_undelivered() {
        let queued = || RunOutcome::Queued {
            queue_id: "steer-1786973425".into(),
            detail: "queued (steering)".into(),
        };

        // The specimen: one Queued outcome, which is what both fires produced.
        assert!(
            !should_warn_undelivered(&[queued()]),
            "a queued steer lands at the next turn boundary — not an outage"
        );
        // Still not `landed`: pending is not done, and the run row must keep
        // saying `queued`. Fixing the warning must not widen this.
        assert!(
            !queued().landed(),
            "queued must stay pending at the type level"
        );
        assert!(!queued().lost(), "queued is pending, not lost");
        assert_eq!(queued().status(), "queued");

        // CONTROL — the detector must still fire, or the fix deleted it.
        for o in [
            RunOutcome::Refused {
                reason: "target 'x' is archived".into(),
            },
            RunOutcome::Failed {
                reason: "not submitted".into(),
            },
            RunOutcome::ShellError {
                note: "exit 1".into(),
                output: None,
            },
        ] {
            assert!(o.lost(), "{o:?} reached nobody and is not pending");
            assert!(
                should_warn_undelivered(std::slice::from_ref(&o)),
                "{o:?} must still warn"
            );
        }
        // Nothing attempted still reads as silence — unchanged behaviour.
        assert!(should_warn_undelivered(&[]));
        // A mixed fire is not a fleet going quiet: one steer is still pending.
        assert!(!should_warn_undelivered(&[
            RunOutcome::Refused {
                reason: "archived".into()
            },
            queued(),
        ]));
        // And a real delivery obviously does not warn.
        assert!(!should_warn_undelivered(&[RunOutcome::Delivered {
            submission: "confirmed".into(),
            detail: String::new()
        }]));
    }

    #[tokio::test]
    async fn a_refused_delivery_is_recorded_as_refused_not_ok() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                insert_schedule(
                    conn,
                    &make_row(
                        "SCHED-5",
                        "archived-lane",
                        Some("every 10m"),
                        "2020-01-01T00:00",
                    ),
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let stub = StubDeliverer::new(RunOutcome::Refused {
            reason: "target 'archived-lane' is archived — not delivered, not woken".into(),
        });
        let mut seen = HashMap::new();
        let r = scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &stub)
            .await
            .unwrap();
        assert_eq!(r.fired, 1, "the occurrence was consumed");
        assert_eq!(
            stub.calls(),
            1,
            "delivery must actually be ATTEMPTED, not assumed"
        );

        let conn = store.read().unwrap();
        let (status, note, delivery, submission): (String, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT status, note, delivery, submission FROM schedule_runs WHERE schedule_id='SCHED-5'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            status, "refused",
            "a refused delivery must never read as ok"
        );
        assert_ne!(status, "ok");
        assert!(note.unwrap().contains("archived"), "the row must carry WHY");
        assert_eq!(delivery.as_deref(), Some("refused"));
        assert_eq!(submission.as_deref(), Some("not_submitted"));
        // The schedule still advanced — a refusal is not a wedge.
        let next: String = conn
            .query_row(
                "SELECT next_run FROM schedules WHERE id='SCHED-5'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            next.as_str() > "2026-01",
            "a refused fire must still advance: {next}"
        );
    }

    #[tokio::test]
    async fn a_refused_delivery_stamps_last_delivery_and_reason_on_the_schedule() {
        // AF-648 / ts-gke's SCHED-419 report: `last_run`/`run_count` advancing
        // on a refusal is deliberate (AF-515, asserted above) and untouched
        // here. What was missing is a way to read the refusal off the
        // SCHEDULE object itself, without opening the run history.
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                insert_schedule(
                    conn,
                    &make_row(
                        "SCHED-419",
                        "tailspin",
                        Some("0 * * * *"),
                        "2020-01-01T00:00",
                    ),
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let stub = StubDeliverer::new(RunOutcome::Refused {
            reason: "schedule PAUSED: the plan window is 99% used and 30% is reserved for the human (AMUX_BACKGROUND_RESERVE_PCT)".into(),
        });
        let mut seen = HashMap::new();
        let before_count: i64 = store
            .read()
            .unwrap()
            .query_row(
                "SELECT run_count FROM schedules WHERE id='SCHED-419'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &stub)
            .await
            .unwrap();

        let conn = store.read().unwrap();
        let (last_run, run_count, last_delivery, last_refusal_reason): (
            Option<String>,
            i64,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT last_run, run_count, last_delivery, last_refusal_reason \
                 FROM schedules WHERE id='SCHED-419'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        // The CLAIM-phase clock still advances exactly as before (AF-515) —
        // this fix is additive, not a change to when last_run/run_count bump.
        assert!(
            last_run.is_some(),
            "last_run must still advance on a refusal"
        );
        assert_eq!(
            run_count,
            before_count + 1,
            "run_count must still advance on a refusal"
        );
        // The new fields are what makes the refusal visible on the object.
        assert_eq!(last_delivery.as_deref(), Some("refused"));
        assert!(
            last_refusal_reason
                .unwrap()
                .contains("plan window is 99% used"),
            "the schedule object must carry WHY, not just THAT"
        );
    }

    #[tokio::test]
    async fn a_queued_delivery_records_the_queue_id_not_success() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                insert_schedule(
                    conn,
                    &make_row(
                        "SCHED-6",
                        "busy-lane",
                        Some("every 10m"),
                        "2020-01-01T00:00",
                    ),
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let stub = StubDeliverer::new(RunOutcome::Queued {
            queue_id: "steer-1786000000000".into(),
            detail: "queued (steering) — delivers to 'busy-lane' at its next turn boundary".into(),
        });
        let mut seen = HashMap::new();
        scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &stub)
            .await
            .unwrap();

        let conn = store.read().unwrap();
        let (status, note, delivery): (String, String, String) = conn
            .query_row(
                "SELECT status, note, delivery FROM schedule_runs WHERE schedule_id='SCHED-6'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "queued");
        assert_eq!(delivery, "queued");
        assert!(note.contains("turn boundary"), "{note}");
    }

    #[tokio::test]
    async fn shadow_mode_never_calls_the_deliverer() {
        // The dual-scheduler guarantee, asserted at the thing that would
        // actually double-deliver: not "no rows were written" but "nobody was
        // sent anything".
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                insert_schedule(
                    conn,
                    &make_row("SCHED-7", "alpha", Some("every 10m"), "2020-01-01T00:00"),
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let stub = StubDeliverer::confirmed();
        let mut seen = HashMap::new();
        scheduler_tick(&store, false, MissedRunPolicy::Skip, &mut seen, &stub)
            .await
            .unwrap();
        assert_eq!(stub.calls(), 0, "shadow mode must deliver NOTHING");
    }

    #[tokio::test]
    async fn a_delivered_fire_records_the_submission_verdict() {
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                insert_schedule(
                    conn,
                    &make_row("SCHED-8", "alpha", Some("every 10m"), "2020-01-01T00:00"),
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        // The AMUX-2629 third state: keys landed, submission unverifiable. It
        // is NOT `confirmed`, and the row has to say so.
        let stub = StubDeliverer::new(RunOutcome::Delivered {
            submission: "unverified".into(),
            detail: "sent (keys delivered; submission could not be verified)".into(),
        });
        let mut seen = HashMap::new();
        scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &stub)
            .await
            .unwrap();
        let conn = store.read().unwrap();
        let (status, submission): (String, String) = conn
            .query_row(
                "SELECT status, submission FROM schedule_runs WHERE schedule_id='SCHED-8'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "delivered");
        assert_eq!(
            submission, "unverified",
            "a verdict of 'unverified' must survive to the row"
        );
    }

    #[tokio::test]
    async fn a_successful_fire_stamps_last_delivery_with_no_refusal_reason() {
        // Control for a_refused_delivery_stamps_last_delivery_and_reason_on_the_schedule:
        // a healthy fire must not leave a stale reason behind, and must read
        // as delivered on the schedule object, not just in the run row.
        let (store, _dir) = store();
        store
            .write_async(|conn| {
                insert_schedule(
                    conn,
                    &make_row("SCHED-9", "alpha", Some("every 10m"), "2020-01-01T00:00"),
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let stub = StubDeliverer::confirmed();
        let mut seen = HashMap::new();
        scheduler_tick(&store, true, MissedRunPolicy::Skip, &mut seen, &stub)
            .await
            .unwrap();
        let conn = store.read().unwrap();
        let (last_delivery, last_refusal_reason): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT last_delivery, last_refusal_reason FROM schedules WHERE id='SCHED-9'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_delivery.as_deref(), Some("delivered"));
        assert_eq!(
            last_refusal_reason, None,
            "a landed delivery has nothing to explain"
        );
    }

    #[test]
    fn off_cadence_fires_say_why_in_the_delivered_text() {
        // AMUX-1998: in the session's own terminal a run-now must not be
        // byte-identical to the 9am cron fire.
        assert_eq!(delivered_text("do the thing", "cron-rs"), "do the thing");
        assert_eq!(delivered_text("do the thing", "cron"), "do the thing");

        let manual = delivered_text("do the thing", "manual:owner");
        assert!(manual.contains("Run-now, triggered by owner"), "{manual}");
        assert!(manual.ends_with("do the thing"), "{manual}");
        let trig = delivered_text("do the thing", "trigger:board");
        assert!(trig.contains("Off-cadence fire (trigger:board)"), "{trig}");
    }

    #[test]
    fn schedule_message_origin_always_names_the_exact_schedule() {
        assert_eq!(
            schedule_message_origin("Nightly sync", "SCHED-9", "cron-rs"),
            "[SCHED-9] Nightly sync"
        );
        assert_eq!(
            schedule_message_origin("Nightly sync", "SCHED-9", "manual:owner"),
            "[SCHED-9] [manual:owner] Nightly sync"
        );
        assert_eq!(
            schedule_message_origin("", "SCHED-9", "cron-rs"),
            "[SCHED-9] SCHED-9"
        );
    }

    // ---- AMUX-2679: skip one occurrence ----------------------------------

    fn skip_of(expr: Option<&str>, next_run: &str) -> Option<String> {
        skip_next_run(&make_row("SCHED-1", "alpha", expr, next_run))
    }

    /// THE semantic, and the one a name-based reading gets wrong: the base is
    /// the row's ARMED `next_run`, never `now`. Pressed at any hour of any
    /// day, `daily at 09:00` armed for the 10th must land on the 11th at
    /// 09:00 — not on "now + 24h", which would silently rewrite the cadence
    /// to whatever o'clock the button was pressed.
    #[test]
    fn skip_advances_from_the_armed_occurrence_not_from_now() {
        assert_eq!(
            skip_of(Some("daily at 09:00"), "2026-08-10T09:00").as_deref(),
            Some("2026-08-11T09:00")
        );
        // Same row, an armed time far from `now`: still exactly one step.
        assert_eq!(
            skip_of(Some("daily at 09:00"), "2026-12-24T09:00").as_deref(),
            Some("2026-12-25T09:00")
        );
    }

    #[test]
    fn skip_moves_exactly_one_occurrence_for_every_cadence() {
        // interval
        assert_eq!(
            skip_of(Some("every 15m"), "2026-08-10T09:00").as_deref(),
            Some("2026-08-10T09:15")
        );
        assert_eq!(
            skip_of(Some("every 2h"), "2026-08-10T09:00").as_deref(),
            Some("2026-08-10T11:00")
        );
        // weekday: Friday -> Monday, never Saturday
        assert_eq!(
            skip_of(Some("every weekday at 09:00"), "2026-08-14T09:00").as_deref(),
            Some("2026-08-17T09:00"),
            "Friday's skip lands on Monday"
        );
        // weekly
        assert_eq!(
            skip_of(Some("weekly on monday at 09:00"), "2026-08-10T09:00").as_deref(),
            Some("2026-08-17T09:00")
        );
        // monthly
        assert_eq!(
            skip_of(Some("monthly on 15 at 09:00"), "2026-08-15T09:00").as_deref(),
            Some("2026-09-15T09:00")
        );
        // cron, including the DOW translation the fire loop uses
        assert_eq!(
            skip_of(Some("30 9 * * 1-5"), "2026-08-14T09:30").as_deref(),
            Some("2026-08-17T09:30")
        );
    }

    /// Python re-implemented the grammar inside `_skip_next_run` as a second,
    /// shorter parser, so a row that FIRES fine could still be unskippable:
    /// `every morning` parses for the fire loop and hit python's `return None`
    /// tail, answering 400 on a healthy schedule. Reusing `ScheduleExpr`
    /// deletes the second grammar, and this is the specimen that proves it.
    #[test]
    fn expressions_the_fire_loop_accepts_are_all_skippable() {
        for expr in [
            "every morning",
            "every evening",
            "every night",
            "in 30m",
            "every 1d",
        ] {
            let armed = ScheduleExpr::parse(expr)
                .unwrap_or_else(|e| panic!("{expr} must parse for firing: {e}"))
                .next_run_after(Local::now())
                .map(fmt_minute)
                .unwrap();
            assert!(
                skip_of(Some(expr), &armed).is_some(),
                "'{expr}' fires but cannot be skipped — the second-parser gap is back"
            );
        }
    }

    /// The legacy tail: rows predating `schedule_expr` carry the cadence in
    /// `recurrence`. Also pins the clamp — Jan 31 + 1 month is Feb 28, not a
    /// failure and not March 3.
    #[test]
    fn legacy_recurrence_rows_still_skip_and_month_ends_clamp() {
        let mut s = make_row("SCHED-2", "alpha", None, "2026-01-31T09:00");
        s.set("sched_type", Value::from("recurring"));
        s.set("recurrence", Value::from("monthly"));
        assert_eq!(skip_next_run(&s).as_deref(), Some("2026-02-28T09:00"));
        s.set("recurrence", Value::from("hourly"));
        assert_eq!(skip_next_run(&s).as_deref(), Some("2026-01-31T10:00"));
        s.set("recurrence", Value::from("weekly"));
        assert_eq!(skip_next_run(&s).as_deref(), Some("2026-02-07T09:00"));
    }

    /// Refusing is the honest answer, and it has to stay refusing. The `+1
    /// day` catch-all python once had here is the filter-that-matches-
    /// everything shape: it would re-arm a row whose cadence nobody can name,
    /// at a cadence nobody chose, and report success doing it.
    #[test]
    fn unskippable_rows_return_none_rather_than_guessing_a_cadence() {
        // No armed next_run at all.
        assert_eq!(skip_of(Some("daily at 09:00"), ""), None);
        // Garbage expr, no recurrence to fall back on.
        assert_eq!(
            skip_of(Some("whenever i feel like it"), "2026-08-10T09:00"),
            None
        );
        // Legacy row with an unrecognised recurrence.
        let mut s = make_row("SCHED-3", "alpha", None, "2026-08-10T09:00");
        s.set("recurrence", Value::from("fortnightly"));
        assert_eq!(skip_next_run(&s), None);
    }
}

/// Shell schedule runs executing in THIS process, so self-adoption can wait for
/// them: an exec closes a run's output pipes and the run is recorded as "server
/// restarted before this fire recorded a delivery outcome". The builder's own
/// hold (rust-auto-build.sh SHELL-RUN DEFER) looks only before it builds, and
/// SCHED-465 fired during the build at 17:18 and 18:18 on 2026-10-17, so both
/// runs died at the adoption that followed.
///
/// Since shell runs are detached and adopted across a restart
/// (shell_detached.rs), that hold defaults to 0; the registry stays for the
/// `AMUX_ADOPT_SHELL_DEFER_MAX_S` override.
static SHELL_RUNS_IN_FLIGHT: std::sync::Mutex<Vec<(u64, String, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());
static SHELL_RUN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) struct ShellRunInFlight(u64);

impl ShellRunInFlight {
    pub(crate) fn enter(schedule: &str) -> Self {
        let id = SHELL_RUN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut v) = SHELL_RUNS_IN_FLIGHT.lock() {
            v.push((id, schedule.to_string(), std::time::Instant::now()));
        }
        Self(id)
    }
}

impl Drop for ShellRunInFlight {
    fn drop(&mut self) {
        if let Ok(mut v) = SHELL_RUNS_IN_FLIGHT.lock() {
            v.retain(|(id, _, _)| *id != self.0);
        }
    }
}

/// Schedule ids of shell runs in flight that started less than `max_age` ago.
pub(crate) fn shell_runs_in_flight(max_age: std::time::Duration) -> Vec<String> {
    let mut ids: Vec<String> = SHELL_RUNS_IN_FLIGHT.lock().map(|v| {
        v.iter().filter(|(_, _, t)| t.elapsed() < max_age).map(|(_, s, _)| s.clone()).collect()
    }).unwrap_or_default();
    ids.sort();
    ids.dedup();
    ids
}

#[cfg(test)]
mod shell_in_flight_tests {
    use super::*;

    #[test]
    fn a_shell_run_is_in_flight_until_its_guard_drops() {
        let hour = std::time::Duration::from_secs(3600);
        let g = ShellRunInFlight::enter("SCHED-test-inflight");
        assert!(shell_runs_in_flight(hour).contains(&"SCHED-test-inflight".to_string()));
        assert!(!shell_runs_in_flight(std::time::Duration::ZERO).contains(&"SCHED-test-inflight".to_string()),
            "a run older than the cap no longer holds adoption");
        drop(g);
        assert!(!shell_runs_in_flight(hour).contains(&"SCHED-test-inflight".to_string()));
    }
}

#[cfg(test)]
mod sun_schedule_tests {
    use super::*;

    fn near(t: DateTime<chrono::Utc>, want: &str, tol_min: i64) -> bool {
        let w = DateTime::parse_from_rfc3339(want).unwrap().with_timezone(&chrono::Utc);
        (t - w).num_minutes().abs() <= tol_min
    }

    /// New York's published sunsets: 20:31 EDT on the June solstice, 16:32
    /// EST on the December one; sunrise 05:25 EDT in June.
    #[test]
    fn sunset_and_sunrise_match_published_times() {
        let (lat, lon) = (40.7128, -74.0060);
        let jun = NaiveDate::from_ymd_opt(2026, 6, 21).unwrap();
        let dec = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        assert!(near(sun_event_utc(jun, lat, lon, true).unwrap(), "2026-06-22T00:31:00Z", 3));
        assert!(near(sun_event_utc(dec, lat, lon, true).unwrap(), "2026-12-21T21:32:00Z", 3));
        assert!(near(sun_event_utc(jun, lat, lon, false).unwrap(), "2026-06-21T09:25:00Z", 3));
        // No sunset at the pole in June.
        assert!(sun_event_utc(jun, 89.0, 0.0, true).is_none());
    }

    #[test]
    fn after_shabbos_is_saturday_night_and_the_forms_parse() {
        // SAFETY: only this test reads these variables.
        unsafe {
            std::env::set_var("AMUX_LATITUDE", "40.7128");
            std::env::set_var("AMUX_LONGITUDE", "-74.0060");
        }
        let e = ScheduleExpr::parse("after Shabbos").unwrap();
        let ScheduleExpr::Sun { weekday, sunset, offset_min, .. } = e.clone() else { panic!("{e:?}") };
        assert_eq!((weekday, sunset, offset_min), (Some(Weekday::Sat), true, shabbat_end_offset_min()));
        let from = Local.from_local_datetime(&NaiveDate::from_ymd_opt(2026, 10, 26).unwrap().and_hms_opt(9, 0, 0).unwrap()).unwrap();
        let next = e.next_run_after(from).unwrap();
        assert_eq!(next.weekday(), Weekday::Sat);
        assert!(next.with_timezone(&chrono_tz_ny()).hour() >= 18, "Saturday night: {next}");
        for ok in ["daily at sunset", "every saturday at sunset+50m", "weekly on friday at sunset-18m", "every day at sunrise", "every sunday at sundown + 1h"] {
            assert!(matches!(ScheduleExpr::parse(ok), Ok(ScheduleExpr::Sun { .. })), "{ok}");
        }
        let ScheduleExpr::Sun { offset_min, .. } = ScheduleExpr::parse("weekly on friday at sunset-18m").unwrap() else { unreachable!() };
        assert_eq!(offset_min, -18);
        assert!(ScheduleExpr::parse("daily at sunset+13h").is_err());
        assert_eq!(fires_per_day(&ScheduleExpr::parse("after shabbat").unwrap()), Some(1.0 / 7.0));
        unsafe {
            std::env::remove_var("AMUX_LATITUDE");
            std::env::remove_var("AMUX_LONGITUDE");
        }
        let e = ScheduleExpr::parse("after shabbos").unwrap_err();
        assert!(e.0.contains("AMUX_LATITUDE"), "the refusal says what to set: {e}");
    }

    fn chrono_tz_ny() -> chrono::FixedOffset {
        chrono::FixedOffset::west_opt(4 * 3600).unwrap()
    }
}

#[cfg(test)]
mod goal_check_run_scope_tests {
    use super::{goal_check_lane_env_in, shell_timeout_in, GOAL_CHECK_TIMEOUT_MAX_S, SHELL_TIMEOUT_S};

    fn home_with(worker_env: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("sessions")).unwrap();
        std::fs::write(d.path().join("amux.env"), "GS12_ROWS=1-51\nSHARED=global\n").unwrap();
        std::fs::write(d.path().join("sessions").join("gs-lane.env"), worker_env).unwrap();
        d
    }

    /// A goal check honours its lane's AMUX_GOAL_CHECK_TIMEOUT_S, clamped to
    /// four hours; every other shell schedule keeps the 600s default.
    #[test]
    fn a_goal_check_runs_under_its_lanes_timeout_and_others_keep_the_default() {
        let d = home_with("AMUX_GOAL_CHECK_TIMEOUT_S=2400\n");
        assert_eq!(shell_timeout_in(d.path(), "goal-check", "gs-lane", None), 2400);
        assert_eq!(shell_timeout_in(d.path(), "", "gs-lane", None), SHELL_TIMEOUT_S, "an ordinary schedule");
        assert_eq!(shell_timeout_in(d.path(), "goal-check", "other-lane", None), SHELL_TIMEOUT_S, "no key set");
        let big = home_with("AMUX_GOAL_CHECK_TIMEOUT_S=999999\n");
        assert_eq!(shell_timeout_in(big.path(), "goal-check", "gs-lane", None), GOAL_CHECK_TIMEOUT_MAX_S);
        let junk = home_with("AMUX_GOAL_CHECK_TIMEOUT_S=soon\n");
        assert_eq!(shell_timeout_in(junk.path(), "goal-check", "gs-lane", None), SHELL_TIMEOUT_S);
    }

    /// The run gets the lane's scope env with the worker file winning, and an
    /// ordinary schedule gets none of it.
    #[test]
    fn a_goal_check_gets_its_lanes_env_with_the_worker_layer_winning() {
        let d = home_with("GS12_ROWS=59\nCC_DIR=/tmp\n");
        let env = goal_check_lane_env_in(d.path(), "goal-check", "gs-lane");
        let get = |k: &str| env.iter().find(|(have, _)| have == k).map(|(_, v)| v.as_str());
        assert_eq!(get("GS12_ROWS"), Some("59"), "the worker's own value wins over the global one");
        assert_eq!(get("SHARED"), Some("global"));
        assert_eq!(env.iter().filter(|(k, _)| k == "GS12_ROWS").count(), 1, "one value per key");
        assert!(goal_check_lane_env_in(d.path(), "", "gs-lane").is_empty(), "an ordinary schedule gets none");
    }
}
