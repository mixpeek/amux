//! Storage retention — the sweep that keeps append-only tables and cache
//! directories from being creep by construction.
//!
//! Filed after the 2026-08-10 disk-full incident: the machine reached 741MB
//! free on a 1.8TB volume with a 50-session fleet running, and transcript
//! writes started failing with ENOSPC. Most of that was build trees outside
//! amux, but the audit that followed found that **amux's own durable state has
//! almost no retention anywhere**: seven append-only tables with no pruning at
//! all, and the server's own tracing log growing for the lifetime of the
//! process. None of it was a leak. All of it was working exactly as written,
//! forever.
//!
//! # Why one job instead of pruning at each write site
//!
//! `_amux_request_log` already prunes itself, and it does it well — but it
//! does it by counting rows inside its own writer task (`SWEEP_EVERY = 1000`).
//! That works because the request log is written constantly. Applied to the
//! other tables it fails in the direction nobody notices: `media-cache` and
//! `uploads` both have correct prune logic that only runs when a NEW job
//! starts, so a fleet that stops transcoding never prunes its transcodes. A
//! cache that only evicts while it is growing is a cache that only evicts when
//! you do not need it to.
//!
//! So retention here is driven by a `PeriodicTask` — time, not traffic. The
//! tick is slow (an hour by default) because nothing here is urgent and a
//! sweeper that runs hot competes with the traffic it is measuring.
//!
//! # The timestamp units are NOT uniform, and that is the dangerous part
//!
//! This is the reason this file is a table of specs rather than a loop over
//! table names. The seven tables carry four different time representations:
//!
//! | table                  | column       | unit                        |
//! |------------------------|--------------|-----------------------------|
//! | `cmd_history`          | `ts`         | **milliseconds** (INTEGER)  |
//! | `session_events`       | `ts`         | seconds (REAL)              |
//! | `token_ledger`         | `ts`         | seconds (INTEGER)           |
//! | `schedule_runs`        | `ran_at`     | seconds (INTEGER)           |
//! | `schedule_audit`       | `ts`         | seconds (INTEGER)           |
//! | `_amux_state_events`   | `at`         | **ISO-8601 TEXT**           |
//!
//! `ethos.md` records that two sessions in one evening wrote
//! `datetime(ts,'unixepoch')` against `interaction_log` (a millisecond table,
//! since dropped) and got a cutoff ~1000x
//! too small, so the filter matched the entire table — and one of them nearly
//! reported the whole historical backlog as post-fix regressions. That was a
//! READ. This file does DELETEs.
//!
//! # Both directions are wrong, and they fail in OPPOSITE ways
//!
//! Writing the guard is what surfaced this; the first version of it defended
//! the wrong direction, and the test caught that rather than the code. For
//! `DELETE WHERE ts < cutoff`:
//!
//! - **A seconds table declared `Millis`** builds a cutoff ~1000x too LARGE, so
//!   every row is "older" than it: it **deletes the entire table**. Loud,
//!   catastrophic, unrecoverable.
//! - **A millisecond table declared `Secs`** builds a cutoff ~1000x too SMALL,
//!   so no row is ever older than it: it **deletes nothing, forever**. Silent,
//!   harmless to the data, and it means the bound you think you have does not
//!   exist — which is exactly how this incident happened in the first place.
//!
//! So there are two guards, and they are not symmetric because the failures are
//! not symmetric.
//!
//! # Guard 1 (refusal): a sweep must prove it EXCLUDED something
//!
//! [`sweep_one`] never issues a `DELETE` it has not first bounded. It counts
//! the rows that would REMAIN, and if a non-empty table would be left with zero
//! rows it refuses and logs an error. A sweep that removes 100% of a table is
//! not retention, it is a unit bug — and ethos rule 7's point is that an
//! unbounded match and a correct match look identical from the rows alone.
//!
//! # Guard 2 (warning): a sweep that never fires is not a bound
//!
//! If a sweep deletes nothing from a table it should have reached, the cutoff
//! is not landing where it should. That is not dangerous, so it warns rather
//! than refuses — but it is the failure mode that leaves a table growing behind
//! a knob everyone believes is bounding it.
//!
//! # What guard 1 costs, stated plainly
//!
//! A table whose rows are ALL older than its retention — a subsystem that
//! stopped being written months ago — is indistinguishable from a unit bug from
//! the rows alone, so guard 1 refuses it too and that table does not shrink.
//! That is the deliberate side to be wrong on: a dormant table is by definition
//! not growing, the refusal is logged with the table name and the cutoff, and a
//! human can lower the knob on purpose. The inverse default (delete when
//! unsure) buys nothing and can empty a live table.
//!
//! # Every eviction is logged, or it did not happen
//!
//! A silent eviction destroys the evidence somebody needed. Every delete and
//! every file removal here emits a `tracing::info!` with the count and the
//! knob that authorised it, and the last sweep is held for
//! `GET /api/debug/storage`.

use crate::api::AppState;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::RwLock;

/// Shared snapshot context for disk-pressure findings and the reclaim view.
pub(crate) fn apfs_snapshot_note(n: usize) -> String {
    if n == 0 {
        return "No local Time Machine snapshots were observed. This probe does not \
                establish snapshot retention as the cause of unrecovered space. \
                Remeasure free space before deciding on further deletion."
            .into();
    }
    format!(
        "{n} local Time Machine snapshots may retain blocks shared with deleted files. \
         Their count does not measure retained bytes, prove that every deletion is \
         blocked, or establish how long a backup disk has been absent. macOS can \
         remove snapshots automatically as they age or storage is needed. Check \
         backup status and remeasure free space before deciding on further deletion."
    )
}

/// Bound both child lifetime and stdout consumption. A child can exit while a
/// descendant still holds its stdout open, so wait_with_output after try_wait
/// is not a deadline. Nonblocking reads also prevent a full pipe deadlock.
pub(crate) fn bounded_output(
    program: &str,
    args: &[&str],
    budget: std::time::Duration,
) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::process::{Command, Stdio};
    let deadline = std::time::Instant::now() + budget;
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let result = (|| {
        let mut stdout = child.stdout.take()?;
        let fd = stdout.as_raw_fd();
        // The owned pipe remains alive throughout these calls.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return None;
        }
        let mut output = Vec::new();
        let mut eof = false;
        let mut status = None;
        loop {
            if std::time::Instant::now() >= deadline {
                tracing::warn!(program, budget_s = budget.as_secs_f64(),
                    "storage_probe_timeout: subprocess or stdout exceeded its budget; measurement unknown");
                return None;
            }
            let mut progressed = false;
            if !eof {
                let mut buf = [0; 8192];
                match stdout.read(&mut buf) {
                    Ok(0) => eof = true,
                    Ok(n) => {
                        progressed = true;
                        output.extend_from_slice(&buf[..n]);
                        if output.len() > 1024 * 1024 {
                            tracing::warn!(
                                program,
                                "storage_probe_output_limit: measurement unknown"
                            );
                            return None;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return None,
                }
            }
            if status.is_none() {
                status = child.try_wait().ok()?;
            }
            if let Some(status) = status {
                if !status.success() {
                    return None;
                }
                if eof {
                    return Some(output);
                }
            }
            if !progressed {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    })();
    // Reap on every exit, including I/O errors and deadline/size failures.
    let _ = child.kill();
    let _ = child.wait();
    result
}

pub(crate) fn parse_local_snapshots(stdout: &[u8]) -> Option<Vec<String>> {
    let mut lines = std::str::from_utf8(stdout)
        .ok()?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty());
    let header = lines.next()?;
    if !header.starts_with("Snapshots for ") || !header.ends_with(':') {
        return None;
    }
    // A recognized empty listing is zero. Empty stdout, localized/changed
    // formats and unexpected diagnostics are unmeasured, even after exit 0.
    let mut snapshots = Vec::new();
    for line in lines {
        if line
            .strip_prefix("com.apple.TimeMachine.")
            .is_none_or(str::is_empty)
        {
            return None;
        }
        snapshots.push(line.to_owned());
    }
    Some(snapshots)
}

pub(crate) const SNAPSHOT_UNMEASURED: &str = "Local snapshot retention is unmeasured: the probe did not return a successful recognized listing (unsupported platform/output, command failure, or timeout). Do not infer that snapshots are absent or that deleting them is necessary.";

pub(crate) fn local_snapshots() -> Option<Vec<String>> {
    probe_local_snapshots(
        "/usr/bin/tmutil",
        &["listlocalsnapshots", "/"],
        std::time::Duration::from_secs(5),
    )
}

fn probe_local_snapshots(
    program: &str,
    args: &[&str],
    budget: std::time::Duration,
) -> Option<Vec<String>> {
    let snapshots =
        bounded_output(program, args, budget).and_then(|stdout| parse_local_snapshots(&stdout));
    let measured = snapshots.is_some();
    let n_considered = snapshots.as_ref().map_or(0, Vec::len);
    if measured {
        tracing::info!(measured, n_considered, "storage_snapshot_probe");
    } else {
        tracing::warn!(
            measured,
            n_considered,
            why_unmeasured = SNAPSHOT_UNMEASURED,
            "storage_snapshot_probe"
        );
    }
    snapshots
}

/// Default tick: hourly. Retention is not time-critical; the only thing that
/// matters is that it happens without traffic.
pub const STORAGE_TICK_SECS: u64 = 3600;

/// How `ts` is stored. Getting this wrong is the failure this whole module is
/// shaped around, so it is explicit per table and never inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsUnit {
    Secs,
    Millis,
    /// ISO-8601 text, compared lexicographically (which is chronological for
    /// this format, and is how the column is already queried elsewhere).
    IsoText,
}

/// One append-only table and the knob that bounds it.
#[derive(Debug, Clone, Copy)]
pub struct SweepSpec {
    pub table: &'static str,
    pub ts_col: &'static str,
    pub unit: TsUnit,
    /// Env knob. Set to 0 to disable this table's sweep entirely.
    pub env: &'static str,
    pub default_days: f64,
}

/// The tables amux appends to and never trimmed.
///
/// # The defaults are computed, not chosen
///
/// Each one is `rows/day x bytes/row x retain_days`, measured on the live DB on
/// 2026-08-10 (416MB, 24-51 days of accumulated history depending on the
/// table). The first draft of this table used round numbers picked by feel and
/// they were wrong by an order of magnitude in both directions: 365 days on
/// `token_ledger` allows 4.7M rows, and 90 days on `interaction_log` — which
/// costs 1,893 bytes/row, ~19x what `session_events` costs — allows 524MB from
/// that one table. Bytes/row varies 50x across these tables, so a single
/// uniform retention is guaranteed to be both too tight and too loose.
///
/// Steady state with the values below is ~415MB total, i.e. the DB stops
/// growing at roughly the size it is today instead of growing without limit.
/// Re-derive rather than adjust by feel:
///
/// ```sql
/// SELECT ROUND(SUM(pgsize)/1048576.0,1) FROM dbstat WHERE name='<table>';
/// SELECT COUNT(*) FROM <table> WHERE <ts_col> >= <now - 7 days>;  -- /7 = rows/day
/// ```
///
/// The first tick after this ships is a MIGRATION EVENT, not a day's work
/// (ethos rule 1's corollary — the owner digest dropped a filter and its next
/// run emitted 92 cards). Measured against the live DB, only `schedule_runs`
/// has anything to delete on tick one (1,845 of 20,626 rows); every other table
/// holds less history than its cap, so tick one is a no-op for them.
pub const SPECS: &[SweepSpec] = &[
    // Decisions with their text (api/decision_record.rs), about 4 KB a row and
    // tens a day: ten years is well under 1 GB. Kept long because what a person
    // decided cannot be collected again.
    SweepSpec {
        table: "decision_records",
        ts_col: "decided_at",
        unit: TsUnit::Secs,
        env: "AMUX_DECISION_RECORDS_RETAIN_DAYS",
        default_days: 3650.0,
    },
    // One row per worker turn (api/turn_capture.rs), about 1 KB and 2,400 a day:
    // under 1 GB a year. A starting state cannot be collected again. The files a
    // row names live in ~/.amux/replay under their own cap.
    SweepSpec {
        table: "turn_captures",
        ts_col: "started_at",
        unit: TsUnit::Secs,
        env: "AMUX_REPLAY_RETAIN_DAYS",
        default_days: 3650.0,
    },
    // 180k rows, 101 B/row, ~4,742 rows/day, 7 insert sites in board_drive driven
    // by a periodic loop — i.e. it grows whether or not anyone is using amux.
    // 90d x 4,742 x 101B = ~43MB steady state.
    SweepSpec {
        table: "session_events",
        ts_col: "ts",
        unit: TsUnit::Secs,
        env: "AMUX_SESSION_EVENTS_RETAIN_DAYS",
        default_days: 90.0,
    },
    // The session.* status rows of the same table, kept 30 days (The owner's yes on
    // AMUX-6067/AMUX-6016, 2026-10-16). session.native_status alone was 354K rows
    // and 2.7GB, ~7.7KB/row; message.* and task.* rows keep the 90 days above.
    // Listed AFTER the 90-day spec: the chat.message test finds the first one.
    SweepSpec {
        table: "session_events",
        ts_col: "ts",
        unit: TsUnit::Secs,
        env: "AMUX_SESSION_STATUS_EVENTS_RETAIN_DAYS",
        default_days: 30.0,
    },
    // ~1.8 KB per sample at a 300 s default interval: ~520 KB/day, ~15 MB at
    // 30 days. Kept longer than the interaction log because a row is small and
    // the question it answers ("when did the disk fill?") is asked weeks late.
    SweepSpec {
        table: "host_metrics",
        ts_col: "ts",
        unit: TsUnit::Secs,
        env: "AMUX_HOST_METRICS_RETAIN_DAYS",
        default_days: 30.0,
    },
    // `interaction_log` was listed here (14d, AMUX_INTERACTION_LOG_RETAIN_DAYS)
    // until 2026-11-26, when its writers moved to the ledger and a migration
    // dropped it (primitive integrity audit, P2).
    // The highest row count in the DB (387k) but cheap at 104 B/row, 7,995 rows/day.
    // Cost accounting, so keep it long: it is the only record of what the fleet
    // spent. 365d would be 4.7M rows / ~300MB; 180d x 7,995 x 104B = ~150MB.
    SweepSpec {
        table: "token_ledger",
        ts_col: "ts",
        unit: TsUnit::Secs,
        env: "AMUX_TOKEN_LEDGER_RETAIN_DAYS",
        default_days: 180.0,
    },
    // 36 B/row and only 169 rows/day, but 159 DAYS of history accumulated because
    // nothing ever deleted one. The only table with anything to delete on tick one
    // (1,845 of 20,626 rows). 90d x 169 x 36B = well under 1MB.
    SweepSpec {
        table: "schedule_runs",
        ts_col: "ran_at",
        unit: TsUnit::Secs,
        env: "AMUX_SCHEDULE_RUNS_RETAIN_DAYS",
        default_days: 90.0,
    },
    // 1,735 B/row but only ~3 rows/day — attribution for schedule mutations, and
    // the thing you want when 8 schedules vanish (AMUX-1812). Keep it long; it is
    // ~1MB at 180d.
    SweepSpec {
        table: "schedule_audit",
        ts_col: "ts",
        unit: TsUnit::Secs,
        env: "AMUX_SCHEDULE_AUDIT_RETAIN_DAYS",
        default_days: 180.0,
    },
    // MILLISECONDS, and 1,629 B/row at 619 rows/day. Trimmed on exactly ONE of its
    // five insert paths today (session_verbs keeps newest 200 per session;
    // history.rs x3 and board_drive insert with no trim at all), so the per-session
    // cap is not a bound. 90d x 619 x 1,629B = ~91MB.
    SweepSpec {
        table: "cmd_history",
        ts_col: "ts",
        unit: TsUnit::Millis,
        env: "AMUX_CMD_HISTORY_RETAIN_DAYS",
        default_days: 90.0,
    },
    // ISO-8601 TEXT. The delta-sync journal: `MIN(rev)` over it answers "how far
    // back does history go", and a client asking for an older rev is told to
    // full-sync. Pruning is therefore SAFE but shortens the window in which a stale
    // client can delta-sync instead of full-syncing — and no client is 14 days
    // stale. It is also the fastest-growing table here (~3,900 rows/day at 835
    // B/row, because every fleet mutation writes a JSON payload snapshot): 365d
    // would be ~1.2GB. 14d x 3,900 x 835B = ~46MB.
    SweepSpec {
        table: "_amux_state_events",
        ts_col: "at",
        unit: TsUnit::IsoText,
        env: "AMUX_STATE_EVENTS_RETAIN_DAYS",
        default_days: 14.0,
    },
    // 19k rows, ~1,930 B/row, ~325 rows/day. Delivery receipts for messages sent
    // to lanes. 30d x 325 x 1,930B = ~18MB. Discovered at 37MB / 59 days with no
    // retention at all (2026-09-09 disk audit).
    SweepSpec {
        table: "steering_history",
        ts_col: "queued_at",
        unit: TsUnit::Secs,
        env: "AMUX_STEERING_HISTORY_RETAIN_DAYS",
        default_days: 30.0,
    },
    // Who changed what in a document (api/doc_edits.rs), kept a year because it
    // is read to learn from: at most 64 KB a row, a few hundred bytes for a
    // line. Pruned by age alone; nothing else deletes a row.
    SweepSpec {
        table: "doc_edits",
        ts_col: "ts",
        unit: TsUnit::Secs,
        env: crate::api::doc_edits::RETAIN_ENV,
        default_days: crate::api::doc_edits::RETAIN_DAYS,
    },
    // Who wrote a file's text, one row per file not edited in that long.
    SweepSpec {
        table: "doc_authorship",
        ts_col: "ts",
        unit: TsUnit::Secs,
        env: crate::api::doc_edits::RETAIN_ENV,
        default_days: crate::api::doc_edits::RETAIN_DAYS,
    },
    // _amux_invariant_result is not listed: invariants/store.rs already trims
    // it to 7 days (1 hour for passing rows) on every monitor pass.
    // ~1.2M rows, 187MB. Policy receipt records. 30d is enough for audit.
    // `created_at` is ISO-8601 TEXT like `_amux_state_events.at`.
    SweepSpec {
        table: "_amux_policy_receipts",
        ts_col: "created_at",
        unit: TsUnit::IsoText,
        env: "AMUX_POLICY_RECEIPTS_RETAIN_DAYS",
        default_days: 30.0,
    },
];

/// `<ENV>`: process env wins, then `server.env`, then the spec default — the
/// same precedence `AMUX_REQLOG_RETAIN_DAYS` and every other knob uses.
pub fn retain_days(spec: &SweepSpec) -> f64 {
    if let Some(d) = std::env::var(spec.env)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
    {
        return d;
    }
    crate::config::parse_env_file(&amux_home().join("server.env"))
        .get(spec.env)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(spec.default_days)
}

pub use crate::config::amux_home;

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// What one table's sweep did. `Refused` is a first-class outcome, not an
/// error path: it is the guard doing its job and it must be visible.
#[derive(Debug, Clone, PartialEq)]
pub enum SweepResult {
    Disabled,
    Deleted {
        rows: usize,
        kept: i64,
    },
    /// The cutoff would have emptied a non-empty table — almost certainly a
    /// unit mismatch. Nothing was deleted.
    Refused {
        total: i64,
        cutoff: String,
    },
    Error(String),
}

/// The cutoff literal for a table, expressed in that table's OWN unit.
pub fn cutoff_for(unit: TsUnit, now_secs: f64, days: f64) -> String {
    let cut = now_secs - days * 86_400.0;
    match unit {
        TsUnit::Secs => format!("{cut}"),
        TsUnit::Millis => format!("{}", (cut * 1000.0).round() as i64),
        TsUnit::IsoText => {
            // Same shape the writer emits: 2026-08-09T18:22:43.092695+00:00.
            // Lexicographic comparison is chronological for this format.
            let secs = cut.max(0.0) as i64;
            iso_utc(secs)
        }
    }
}

/// Minimal civil-time formatter (days-from-epoch, Howard Hinnant's algorithm)
/// so this file needs no new dependency for one timestamp per sweep.
fn iso_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.000000+00:00")
}

/// The oldest row's timestamp, normalised to SECONDS, for guard 2. `IsoText`
/// returns None: the ISO column is compared lexicographically and cannot land
/// 1000x off, so the mismatch this guard exists to catch cannot occur there.
fn retention_eligible(spec: &SweepSpec) -> &'static str {
    if spec.env == "AMUX_SESSION_STATUS_EVENTS_RETAIN_DAYS" {
        "COALESCE(type,'') LIKE 'session.%'"
    } else if spec.table == "cmd_history" {
        "capture_pending=0"
    } else if spec.table == "session_events" {
        // Chat history is the conversation itself, kept like a coding
        // transcript, not telemetry (AMUX-5350: "it maintains chat history
        // which should have the full logs/backups/restore/saving to db").
        "COALESCE(type,'') <> 'chat.message'"
    } else {
        "1=1"
    }
}

fn oldest_secs(conn: &Connection, spec: &SweepSpec) -> Option<f64> {
    match spec.unit {
        TsUnit::IsoText => None,
        TsUnit::Secs | TsUnit::Millis => {
            let raw: f64 = conn
                .query_row(
                    &format!(
                        "SELECT MIN({}) FROM {} WHERE {}",
                        spec.ts_col,
                        spec.table,
                        retention_eligible(spec)
                    ),
                    [],
                    |r| r.get(0),
                )
                .ok()?;
            Some(if spec.unit == TsUnit::Millis {
                raw / 1000.0
            } else {
                raw
            })
        }
    }
}

/// Sweep one table: [`sweep_guarded_delete`] then [`sweep_report`] on the same
/// connection. Asks what would remain BEFORE deleting anything, and refuses
/// rather than empty a table — see the module docs. [`storage_tick`] runs the
/// two halves on the writer and on a read connection respectively.
pub fn sweep_one(conn: &Connection, spec: &SweepSpec, now_secs: f64) -> SweepResult {
    let result = sweep_guarded_delete(conn, spec, now_secs);
    sweep_report(conn, spec, now_secs, result)
}

/// The half of [`sweep_one`] that runs on the single writer: the guard and one
/// bounded DELETE, and nothing that grows with the table (AF-1075).
///
/// It used to open with SELECT COUNT(*) FROM <table> and also count every row
/// at or after the cutoff. On _amux_policy_receipts (1.8M rows, in a 15.8 GB
/// database) each count is 0.1 s with a warm cache and 5 s with a cold one,
/// and inside the writer on a busy Mac it held every other write for up to
/// 43 s, every tick, mostly to delete nothing. The guard needs only whether
/// ANY row survives, which is one index seek; the whole-table count runs only
/// on the rare refuse path. A `Deleted` from here carries `kept: -1`;
/// [`sweep_report`] fills it in.
pub fn sweep_guarded_delete(conn: &Connection, spec: &SweepSpec, now_secs: f64) -> SweepResult {
    let days = retain_days(spec);
    if days <= 0.0 {
        return SweepResult::Disabled;
    }
    let cutoff = cutoff_for(spec.unit, now_secs, days);

    // THE GUARD. Ask what survives, not what dies: an unbounded match and a
    // correct match are indistinguishable from the deleted rows alone.
    let survives: bool = match conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {} WHERE {} >= ?1)", spec.table, spec.ts_col),
        rusqlite::params![&cutoff],
        |r| r.get(0),
    ) {
        Ok(v) => v,
        Err(e) => return SweepResult::Error(format!("guard {}: {e}", spec.table)),
    };
    if !survives {
        let total: i64 =
            match conn.query_row(&format!("SELECT COUNT(*) FROM {}", spec.table), [], |r| r.get(0)) {
                Ok(v) => v,
                Err(e) => return SweepResult::Error(format!("count {}: {e}", spec.table)),
            };
        if total == 0 {
            return SweepResult::Deleted { rows: 0, kept: 0 };
        }
        tracing::warn!(
            verdict = "storage_retention_empty_hold",
            table = spec.table,
            column = spec.ts_col,
            unit = ?spec.unit,
            cutoff = %cutoff,
            total,
            knob = spec.env,
            "storage retention REFUSED: cutoff would delete every row — this is a \
             possible timestamp-unit mismatch or entirely aged table. Nothing deleted."
        );
        return SweepResult::Refused { total, cutoff };
    }

    match conn.execute(
        &format!(
            "DELETE FROM {} WHERE rowid IN (SELECT rowid FROM {} WHERE {} < ?1 AND {} LIMIT {})",
            spec.table,
            spec.table,
            spec.ts_col,
            retention_eligible(spec),
            SWEEP_BATCH
        ),
        rusqlite::params![&cutoff],
    ) {
        Ok(rows) => SweepResult::Deleted { rows, kept: -1 },
        Err(e) => SweepResult::Error(format!("delete {}: {e}", spec.table)),
    }
}

/// The read-only half of [`sweep_one`]: counts what survived (protected rows
/// included), logs the sweep, and runs the deleted-nothing diagnostic. Both
/// counts can walk many rows (session_events' oldest chat messages are kept
/// forever), so [`storage_tick`] runs this on a read connection.
pub fn sweep_report(conn: &Connection, spec: &SweepSpec, now_secs: f64, result: SweepResult) -> SweepResult {
    let SweepResult::Deleted { rows, kept } = result else { return result };
    if kept >= 0 {
        return result;
    }
    let days = retain_days(spec);
    let kept: i64 =
        match conn.query_row(&format!("SELECT COUNT(*) FROM {}", spec.table), [], |r| r.get(0)) {
            Ok(v) => v,
            Err(e) => return SweepResult::Error(format!("count {}: {e}", spec.table)),
        };
        if rows > 0 {
            tracing::info!(
                table = spec.table,
                deleted = rows,
                batch_limit = SWEEP_BATCH,
                batch_saturated = rows == SWEEP_BATCH,
                kept,
                retain_days = days,
                knob = spec.env,
                "storage retention sweep"
            );
        } else if let Some(oldest_secs) = oldest_secs(conn, spec) {
            // GUARD 2. Deleting nothing is safe, so this warns instead of
            // refusing — but a table holding rows the sweep should have
            // reached is a table whose bound is not working.
            //
            // TWO tells, and the first one is not the obvious one. A
            // MILLISECOND column read as seconds does not look OLD, it
            // looks like it is dated ~55,000 years in the FUTURE, so an
            // "older than retention" test alone never fires on the exact
            // mismatch this guard exists to catch. That is not a
            // hypothetical: the first version of this check tested only
            // `age > retention` and the unit test walked straight through
            // it.
            let age_days = (now_secs - oldest_secs) / 86_400.0;
            let reason = if age_days < 0.0 {
                "the oldest row is dated in the FUTURE, which a real timestamp cannot be — \
                 this column is almost certainly milliseconds being read as seconds"
            } else if age_days > days * 1.5 {
                "the table holds rows older than its own retention window, so the cutoff is \
                 not landing where it should"
            } else {
                ""
            };
            if !reason.is_empty() {
                tracing::warn!(
                    table = spec.table,
                    column = spec.ts_col,
                    unit = ?spec.unit,
                    oldest_row_age_days = age_days,
                    retain_days = days,
                    knob = spec.env,
                    reason,
                    "storage retention deleted NOTHING and should have — this knob is not \
                     bounding this table"
                );
            }
        }
    SweepResult::Deleted { rows, kept }
}

/// One more batch for a table whose `sweep_one` already passed the guard this
/// tick and came back saturated. Same cutoff and predicate; the guard's two
/// full-table COUNTs are not repeated, because deleting rows older than the
/// cutoff cannot change how many rows are at or after it. Those counts were
/// most of each batch's 150-480ms (2026-10-16 log), and repeating them per
/// batch would spend the catch-up budget counting.
pub fn sweep_batch(conn: &Connection, spec: &SweepSpec, now_secs: f64) -> rusqlite::Result<usize> {
    let cutoff = cutoff_for(spec.unit, now_secs, retain_days(spec));
    conn.execute(
        &format!(
            "DELETE FROM {} WHERE rowid IN (SELECT rowid FROM {} WHERE {} < ?1 AND {} LIMIT {})",
            spec.table,
            spec.table,
            spec.ts_col,
            retention_eligible(spec),
            SWEEP_BATCH
        ),
        rusqlite::params![&cutoff],
    )
}

/// Rows per DELETE. Each batch is one write on the shared writer.
pub const SWEEP_BATCH: usize = 256;

/// `AMUX_STORAGE_CATCHUP_MS` (default 20000, 0 = one batch per tick as before):
/// how long one tick may keep deleting a table whose batch came back full.
///
/// One 256-row batch an hour removed ~6K rows a day while `_amux_state_events`
/// added ~30K, so its 14-day bound never held: 137K rows past it on 2026-10-16,
/// logged as `batch_saturated=true` every hour with nothing acting on it.
/// Batches stay 256 rows and each is its own write, so worker commands still
/// interleave between them.
fn catchup_budget_ms() -> u64 {
    env_u64("AMUX_STORAGE_CATCHUP_MS", 20_000)
}

// ---------------------------------------------------------------------------
// Filesystem sinks
// ---------------------------------------------------------------------------

/// `AMUX_SERVER_LOG_MAX_MB` (default 64, 0 disables). Separate knob from
/// `AMUX_LOG_MAX_MB` on purpose: that one bounds each SESSION's pane log, and
/// somebody tuning per-session capture should not silently resize the server's
/// own tracing log with it.
fn server_log_max_bytes() -> u64 {
    env_u64("AMUX_SERVER_LOG_MAX_MB", 64) * 1024 * 1024
}

/// Rotate `logs/server-rs.log` by **copy-truncate**, and the choice matters.
///
/// The fd is owned by the `tracing_subscriber` appender installed at boot
/// (`lib.rs`), which offers no rotation hook and never reopens. Renaming the
/// file out from under it would leave the writer appending to the RENAMED
/// inode forever — the new `server-rs.log` would stay empty and the bound
/// would silently not exist. That is not hypothetical: `session_verbs.rs`
/// documents five live session logs pinned at exactly 10,485,760 bytes from
/// exactly this race, and the rule it draws is that rotation has ONE owner,
/// the process holding the fd.
///
/// Copy-truncate keeps that rule: we never touch the fd or the path, we copy
/// the bytes aside and truncate in place, and an `O_APPEND` writer simply
/// continues at the new end. The honest cost is a small race — lines written
/// between the copy and the truncate are lost — which is the standard
/// `logrotate copytruncate` trade and is why the marker below records the
/// rotation in the log itself rather than only in the sweep's return value.
pub fn rotate_server_log(logs_dir: &Path) -> Option<u64> {
    let max = server_log_max_bytes();
    if max == 0 {
        return None;
    }
    let log = logs_dir.join("server-rs.log");
    let size = std::fs::metadata(&log).ok()?.len();
    if size < max {
        return None;
    }
    let prev = logs_dir.join("server-rs.log.1");
    if std::fs::copy(&log, &prev).is_err() {
        return None;
    }
    // Truncate in place — do NOT rename; the tracing appender holds this fd.
    if std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&log)
        .is_err()
    {
        return None;
    }
    tracing::info!(
        rolled_bytes = size,
        max_bytes = max,
        knob = "AMUX_SERVER_LOG_MAX_MB",
        previous = %prev.display(),
        "=== amux server log rotated (copy-truncate; previous generation kept as .1) ==="
    );
    Some(size)
}

/// Delete files in `dir` whose mtime is older than `max_age_secs`. Returns
/// (files removed, bytes freed). Non-recursive and never removes directories:
/// a holding area's SHAPE is somebody's, only its age is ours.
/// Upload filenames a LIVE board card points at.
///
/// A card is durable and `uploads` is reaped by age, so the reference in a card
/// outlives the thing it references. That is not hypothetical: of 113 board
/// references into `~/.amux/uploads`, 109 pointed at a deleted file, and 20 of
/// those sat on cards still OPEN across 7 lanes (AMUX-3937). "Make it so this is
/// all automatic @<screenshot>" with the screenshot gone cannot be worked by
/// anyone, and nothing in the card says the path is dead.
///
/// `settings::is_ephemeral_path` already refuses durable CONFIG pointed into
/// `AGE_PRUNED_DIRS`. Nothing refused a durable CARD, which is the same mistake
/// one layer up. This is the missing half: the reaper asks the board first.
///
/// `discarded` and archived cards are deliberately NOT protected -- `discarded`
/// is the honest "this was never a unit of work", so holding its attachment
/// forever would make the protection a leak that never frees anything. That
/// asymmetry is what the control cell pins.
pub fn card_referenced_uploads(
    conn: &Connection,
    uploads: &Path,
) -> anyhow::Result<std::collections::HashSet<String>> {
    let texts = super::log_retention::reference_texts(conn, "/uploads/")?;
    let mut out = std::collections::HashSet::new();
    let md = match std::fs::symlink_metadata(uploads) {
        Ok(md) => md,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        md.is_dir() && !md.file_type().is_symlink(),
        "upload retention root must be a real directory"
    );
    // Match actual names rather than parsing prose: upload names may contain
    // spaces and Unicode, and a URL may percent-escape them. A prefix match is
    // deliberately conservative (extra retention is safer than lost evidence).
    for entry in std::fs::read_dir(uploads)? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("upload filename is not UTF-8"))?;
        let needle = format!("/uploads/{name}");
        if texts.iter().any(|text| text.contains(&needle)) {
            out.insert(name);
        }
    }
    Ok(out)
}

/// Reap files in `dir` older than `max_age_secs`, EXCEPT any whose filename is
/// in `keep`. Returns (removed, bytes_freed, skipped_as_referenced).
pub fn prune_dir_by_age_keeping(
    dir: &Path,
    max_age_secs: u64,
    label: &str,
    keep: &std::collections::HashSet<String>,
) -> (usize, u64, usize) {
    if max_age_secs == 0 {
        return (0, 0, 0);
    }
    let now = std::time::SystemTime::now();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0, 0);
    };
    let (mut n, mut bytes, mut kept) = (0usize, 0u64, 0usize);
    for e in rd.flatten() {
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let age = md
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if age <= max_age_secs {
            continue;
        }
        // Aged out, but a live card is about it. Count the save separately from
        // the eviction: a protection that only ever shows up as a MISSING
        // deletion is one nobody can tell has stopped firing (two-fix rule).
        if keep.contains(&e.file_name().to_string_lossy().to_string()) {
            kept += 1;
            continue;
        }
        if std::fs::remove_file(e.path()).is_ok() {
            n += 1;
            bytes += md.len();
        }
    }
    // `kept > 0` is on the same line as the eviction, not a separate quiet path,
    // so a sweep that deleted nothing BECAUSE everything was referenced is
    // distinguishable from a sweep that found nothing to do (ethos rule 4).
    if n > 0 || kept > 0 {
        tracing::info!(
            dir = %dir.display(),
            removed = n,
            freed_bytes = bytes,
            kept_card_referenced = kept,
            max_age_secs,
            knob = label,
            "storage sweep evicted files"
        );
    }
    (n, bytes, kept)
}

/// Age-prune with no card protection. Kept for dirs the board never references
/// (`media-cache`, `spin-dumps`); `uploads` must go through the keeping form.
pub fn prune_dir_by_age(dir: &Path, max_age_secs: u64, label: &str) -> (usize, u64) {
    let (n, bytes, _) =
        prune_dir_by_age_keeping(dir, max_age_secs, label, &std::collections::HashSet::new());
    (n, bytes)
}

// ---------------------------------------------------------------------------
// Directory-level pruning (evidence, stale build targets, temp browser dirs)
// ---------------------------------------------------------------------------

/// Subdirectories under `~/.amux/` whose CONTENTS are pruned by age. Unlike
/// `AGE_PRUNED_DIRS` (which reaps files), these contain sub-DIRECTORIES that
/// each represent one task/run. The whole subtree is removed when the
/// directory's mtime ages past the retention.
///
/// (dir name under home, retain-days env var, default days)
pub const AGE_PRUNED_SUBDIRS: &[(&str, &str, u64)] = &[
    // 29 GB on 2026-09-09, all from one day of customer evidence captures.
    // Age is only eligibility. Linked evidence and actively used captures are
    // protected by the reference/activity/descendant checks before deletion.
    ("evidence", "AMUX_EVIDENCE_RETAIN_DAYS", 7),
    // 233 MB on 2026-09-09 across 5 audit workspaces. Each is a self-contained
    // acceptance test workspace (handoff proofs, scroll accuracy, etc.). 30 days
    // keeps them around for review but prevents indefinite accumulation.
    ("audits", "AMUX_AUDITS_RETAIN_DAYS", 30),
];

/// Quick recursive size estimate. Best-effort: unreadable entries are skipped.
fn dir_size_fast(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else {
                total += md.len();
            }
        }
    }
    total
}

/// Delete rotated session logs (`*.log.1`) older than the retention and any
/// stale diagnostic files that accumulate in the logs directory. Returns
/// (files removed, bytes freed).
///
/// `AMUX_ROTATED_LOG_RETAIN_DAYS` (default 3). The .log.1 is the previous
/// generation; anything in it that mattered has been acted on. 35 of them
/// accumulated to 1.2 GB with zero retention (2026-09-09 disk audit).
///
/// `server-rs.log.1` is excluded: rotate_server_log owns that file. A merge on
/// 2026-09-09 collided two implementations of this function, and only the one
/// deleted there carried the exclusion.
pub fn prune_rotated_logs(logs_dir: &Path) -> (usize, u64) {
    let days = env_u64("AMUX_ROTATED_LOG_RETAIN_DAYS", 3);
    if days == 0 {
        return (0, 0);
    }
    let max_age = days * 86_400;
    let now = std::time::SystemTime::now();
    let Ok(rd) = std::fs::read_dir(logs_dir) else {
        return (0, 0);
    };
    let (mut n, mut bytes) = (0usize, 0u64);
    for e in rd.flatten() {
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let name = e.file_name();
        let name = name.to_string_lossy();
        // server-rs.log.1 is rotate_server_log's to manage. The narrower
        // duplicate of this function carried that exclusion and this one did
        // not; the merge that collided them would have silently handed the
        // broader sweep the server's own rotation (E0428, 2026-09-09).
        if name == "server-rs.log.1" {
            continue;
        }
        let dominated = name.ends_with(".log.1")
            || name.ends_with(".log.2")
            || name.ends_with(".sample.txt")
            || (name.starts_with("tmux-stall-") && name.ends_with(".json"))
            || (name.starts_with("watchdog-diag-") && name.ends_with(".md"));
        if !dominated {
            continue;
        }
        let age = md
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if age <= max_age {
            continue;
        }
        if std::fs::remove_file(e.path()).is_ok() {
            n += 1;
            bytes += md.len();
        }
    }
    if n > 0 {
        tracing::info!(
            dir = %logs_dir.display(), removed = n, freed_bytes = bytes,
            retain_days = days,
            knob = "AMUX_ROTATED_LOG_RETAIN_DAYS",
            "storage sweep pruned rotated/stale logs"
        );
    }
    (n, bytes)
}

/// Delete stale build-target directories that are not the canonical shared one.
/// `rust-build-target-pr199` (615 MB on 2026-09-09) is the kind of sediment
/// this removes: one-off PR worktree build dirs that outlive their PR.
///
/// Retention: `AMUX_STALE_BUILD_TARGET_RETAIN_DAYS` (default 3).
pub fn prune_stale_build_targets(home: &Path) -> (usize, u64) {
    let days = env_u64("AMUX_STALE_BUILD_TARGET_RETAIN_DAYS", 3);
    if days == 0 {
        return (0, 0);
    }
    let max_age = days * 86_400;
    let canonical = home.join("rust-build-target");
    let now = std::time::SystemTime::now();
    let Ok(rd) = std::fs::read_dir(home) else {
        return (0, 0);
    };
    let (mut n, mut bytes) = (0usize, 0u64);
    for e in rd.flatten() {
        let Ok(md) = e.metadata() else { continue };
        if !md.is_dir() {
            continue;
        }
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("rust-build-target-") {
            continue;
        }
        if e.path() == canonical {
            continue;
        }
        let age = md
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if age <= max_age {
            continue;
        }
        let size = dir_size_fast(&e.path());
        if crate::cargo_target_guard::purge_build_target(&e.path()).is_ok() {
            // Cargo lock ancestors may remain; report actual bytes reclaimed,
            // not the pre-clear size of a directory that still owns lock files.
            let freed = size.saturating_sub(dir_size_fast(&e.path()));
            n += usize::from(!e.path().exists());
            bytes += freed;
            tracing::info!(
                path = %e.path().display(), freed_bytes = freed,
                knob = "AMUX_STALE_BUILD_TARGET_RETAIN_DAYS",
                "storage sweep reclaimed stale build target artifacts"
            );
        }
    }
    (n, bytes)
}

/// Delete temporary browser session directories in `playwright-auth/`.
/// These are the numbered dirs like `bb-1784387451210` created by one-off
/// browser runs. They are distinct from PROFILES (which live in `profiles/`)
/// and the browser_reaper already manages those.
///
/// Retention: `AMUX_BROWSER_TEMP_RETAIN_DAYS` (default 7).
pub fn prune_temp_browser_dirs(home: &Path) -> (usize, u64) {
    let days = env_u64("AMUX_BROWSER_TEMP_RETAIN_DAYS", 7);
    if days == 0 {
        return (0, 0);
    }
    let max_age = days * 86_400;
    let pw_dir = home.join("playwright-auth");
    let now = std::time::SystemTime::now();
    let Ok(rd) = std::fs::read_dir(&pw_dir) else {
        return (0, 0);
    };
    let (mut n, mut bytes) = (0usize, 0u64);
    for e in rd.flatten() {
        let Ok(md) = e.metadata() else { continue };
        if !md.is_dir() {
            continue;
        }
        let name = e.file_name();
        let name = name.to_string_lossy();
        // Skip the persistent directories: `profiles/`, `profile/`, `peek-measure/`
        if name == "profiles" || name == "profile" || name == "peek-measure" {
            continue;
        }
        // Temp dirs contain a timestamp suffix like `bb-1784387451210`
        let has_timestamp = name.contains('-')
            && name
                .rsplit('-')
                .next()
                .is_some_and(|s| s.len() >= 10 && s.chars().all(|c| c.is_ascii_digit()));
        if !has_timestamp {
            continue;
        }
        let age = md
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if age <= max_age {
            continue;
        }
        let size = dir_size_fast(&e.path());
        if std::fs::remove_dir_all(e.path()).is_ok() {
            n += 1;
            bytes += size;
        }
    }
    if n > 0 {
        tracing::info!(
            dir = %pw_dir.display(), removed = n, freed_bytes = bytes,
            retain_days = days,
            knob = "AMUX_BROWSER_TEMP_RETAIN_DAYS",
            "storage sweep pruned temp browser dirs"
        );
    }
    (n, bytes)
}

/// Cap individual session logs by copy-truncate.
///
/// Each of the ~50 sessions writes a `<name>.log` in `logs/`. These grow
/// without bound: 4.5 GB measured on 2026-09-09, with the largest at 56 MB.
/// The server-rs.log has its own rotation (above), so this skips it.
///
/// Copy-truncate is safe here for the same reason it works on server-rs.log:
/// tmux's pipe-pane opens the file O_APPEND, and truncating in place just
/// moves the write offset to 0. The race window (bytes between copy and
/// truncate) is the standard logrotate copytruncate cost.
///
/// `AMUX_SESSION_LOG_MAX_MB` (default 20, 0 disables). Returns (files
/// rotated, total bytes rolled).
pub fn rotate_session_logs(logs_dir: &Path) -> (usize, u64) {
    let max_mb = env_u64("AMUX_SESSION_LOG_MAX_MB", 20);
    if max_mb == 0 {
        return (0, 0);
    }
    let max_bytes = max_mb * 1024 * 1024;
    let Ok(rd) = std::fs::read_dir(logs_dir) else {
        return (0, 0);
    };
    let (mut n, mut bytes) = (0usize, 0u64);
    for e in rd.flatten() {
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".log") || name == "server-rs.log" {
            continue;
        }
        if md.len() < max_bytes {
            continue;
        }
        let path = e.path();
        let prev = path.with_extension("log.1");
        if std::fs::copy(&path, &prev).is_err() {
            continue;
        }
        if std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .is_err()
        {
            continue;
        }
        n += 1;
        bytes += md.len();
    }
    if n > 0 {
        tracing::info!(
            dir = %logs_dir.display(), rotated = n, rolled_bytes = bytes,
            max_mb = max_mb,
            knob = "AMUX_SESSION_LOG_MAX_MB",
            "storage sweep rotated oversized session logs"
        );
    }
    (n, bytes)
}

// ---------------------------------------------------------------------------
// Periodic VACUUM
// ---------------------------------------------------------------------------

// Full VACUUM rewrites every live page and monopolizes the writer. Retention
// already leaves freed pages reusable by ordinary SQLite writes; large live
// databases must not be rewritten merely because an age threshold elapsed.
const AUTO_VACUUM_MAX_DB_BYTES: u64 = 64 * 1024 * 1024;

/// A rewrite must have something to give back: at least this share of the file
/// is empty pages. The size limit alone let a raised `AMUX_VACUUM_MAX_DB_BYTES`
/// rewrite a 6.8 GB database that had next to nothing free, and every write
/// waited 102 s for it (2026-12-26). Fewer free pages are reused in place.
const VACUUM_MIN_FREE_PERCENT: i64 = 20;

/// Truncate the WAL on EVERY tick, independent of VACUUM (AMUX-4811).
///
/// The only `wal_checkpoint(TRUNCATE)` used to live inside `maybe_vacuum`,
/// which the caller invokes only when `total_deleted > 0` and which then
/// refuses unless 24h have passed. So on any tick where retention deleted
/// nothing, the WAL was never truncated at all. The comment at that call site
/// already said "the WAL checkpoint is cheap, full VACUUM is not"; this splits
/// them so the cheap half runs on the cheap schedule.
///
/// It matters because the default 1000-page autocheckpoint runs in PASSIVE
/// mode: it gives up immediately when any reader is active and does not shrink
/// the file even when it succeeds. With ~42 lanes polling the API there is
/// nearly always a reader, so passive checkpoints rarely complete. Measured on
/// this box 2026-09-18: a 4.16 GB database carrying a 150,025,712 B WAL, grown
/// in the 16.5 hours since the last VACUUM, about 9 MB/hour that autocheckpoint
/// never reclaimed.
///
/// Returns (before, after) so the caller can publish both. A checkpoint that
/// ran and freed nothing is a different fact from one that never ran, and only
/// reporting both tells them apart (ethos rule 4).
async fn checkpoint_wal(store: &crate::db::SharedStore, home: &Path) -> (Option<u64>, Option<u64>) {
    let wal = home.join("amux.db-wal");
    let size = |p: &Path| std::fs::metadata(p).ok().map(|m| m.len());
    let before = size(&wal);
    let t0 = std::time::Instant::now();
    // Fixed maintenance goes through the sole writer without its usual
    // transaction. Read-pool connections are intentionally query-only.
    let res = store.maintenance_async(crate::db::Maintenance::Checkpoint).await;
    let after = size(&wal);
    match res {
        Ok(_) => {
            // Two-fix rule: when this regresses, the log says so without
            // anyone comparing sizes by hand. A TRUNCATE that leaves the file
            // large means a reader held the checkpoint off, which is the
            // failure mode worth seeing.
            if let (Some(b), Some(a)) = (before, after) {
                if a > 8 * 1024 * 1024 && a > b / 2 {
                    tracing::warn!(
                        before_bytes = b,
                        after_bytes = a,
                        took_ms = t0.elapsed().as_millis() as u64,
                        "storage sweep: wal_checkpoint(TRUNCATE) did not shrink the WAL — a \
                         long-lived reader is holding the checkpoint off (AMUX-4811)"
                    );
                } else {
                    tracing::info!(
                        before_bytes = b,
                        after_bytes = a,
                        took_ms = t0.elapsed().as_millis() as u64,
                        "storage sweep: WAL checkpointed"
                    );
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "storage sweep: wal_checkpoint(TRUNCATE) failed"),
    }
    (before, after)
}

async fn maybe_vacuum(store: &crate::db::SharedStore, home: &Path) -> bool {
    maybe_vacuum_bounded(store, home, env_u64("AMUX_VACUUM_MAX_DB_BYTES", AUTO_VACUUM_MAX_DB_BYTES)).await
}

async fn maybe_vacuum_bounded(store: &crate::db::SharedStore, home: &Path, max_bytes: u64) -> bool {
    let db_bytes = match std::fs::metadata(home.join("amux.db")) {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            tracing::warn!(%error, measured=false, n_considered=1,
                verdict="storage_vacuum_size_unavailable", "automatic vacuum deferred; database size is unknown");
            return false;
        }
    };
    if db_bytes > max_bytes {
        tracing::info!(db_bytes, max_bytes, measured=true, n_considered=1,
            verdict="storage_vacuum_size_deferred",
            "automatic full rewrite deferred to preserve live writes; freed pages remain reusable");
        return false;
    }
    let marker = home.join(".last-vacuum");
    let min_interval = env_u64("AMUX_VACUUM_INTERVAL_SECS", 86_400);
    if min_interval == 0 {
        return false;
    }
    if let Ok(md) = std::fs::metadata(&marker) {
        let age = md
            .modified()
            .ok()
            .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if age < min_interval {
            return false;
        }
    }
    let pages = store
        .read_async(|c| {
            let of = |pragma: &str| c.query_row(pragma, [], |r| r.get::<_, i64>(0));
            Ok((of("PRAGMA main.page_count")?, of("PRAGMA main.freelist_count")?))
        })
        .await;
    match pages {
        Ok((total, free)) if free * 100 >= total * VACUUM_MIN_FREE_PERCENT => {}
        Ok((total, free)) => {
            tracing::info!(db_bytes, free_pages = free, min_free_percent = VACUUM_MIN_FREE_PERCENT, measured = true, n_considered = total,
                verdict = "storage_vacuum_little_to_free", "full rewrite skipped: it would hold every write and give little space back");
            return false;
        }
        Err(error) => {
            tracing::warn!(%error, measured = false, n_considered = 1, verdict = "storage_vacuum_free_unavailable",
                "automatic vacuum deferred; free space in the database is unknown");
            return false;
        }
    }
    let t0 = std::time::Instant::now();
    let res = store.maintenance_async(crate::db::Maintenance::Vacuum).await;
    // ONLY on success. Writing it unconditionally turned a failure into a
    // 24-hour silence, which is how a 4.16 GB database ended up carrying a
    // 143 MB WAL with nothing in the log to explain it.
    if res.is_ok() {
        let _ = std::fs::write(&marker, format!("{}", unix_now() as i64));
    }
    match res {
        Ok(_) => {
            tracing::info!(
                took_ms = t0.elapsed().as_millis() as u64,
                knob = "AMUX_VACUUM_INTERVAL_SECS",
                "storage sweep: VACUUM completed"
            );
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "storage sweep: VACUUM failed");
            false
        }
    }
}

/// Free bytes on the volume holding `path`.
pub fn disk_free_bytes(path: &Path) -> Option<u64> {
    let df = ["/bin/df", "/usr/bin/df"]
        .iter()
        .find(|c| Path::new(c).is_file())?;
    let out = std::process::Command::new(df)
        .arg("-Pk")
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let avail_kb: u64 = text
        .lines()
        .last()?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    Some(avail_kb * 1024)
}

// ---------------------------------------------------------------------------
// The tick
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct StorageReport {
    pub at: f64,
    pub tables: Vec<(String, String)>,
    pub rotated_bytes: u64,
    pub session_logs_rotated: usize,
    pub session_logs_rolled_bytes: u64,
    pub files_removed: usize,
    pub bytes_freed: u64,
    /// Aged-out uploads NOT deleted because a live card points at them. Reported
    /// beside `files_removed` so "deleted nothing" and "deleted nothing because
    /// everything was still referenced" are different readings (ethos rule 4).
    pub kept_card_referenced: usize,
    pub upload_refs_error: Option<String>,
    pub memory_entries_removed: usize,
    /// Expired scratchpad items MOVED to scratchpad-expired/ (still on disk, so
    /// not counted in `files_removed` / `bytes_freed`).
    pub scratchpad_moved: usize,
    pub scratchpad_moved_bytes: u64,
    pub run_logs: super::log_retention::Report,
    pub diagnostic_dirs: Vec<(String, super::log_retention::Report)>,
    pub dirs_removed: usize,
    pub dir_bytes_freed: u64,
    pub vacuumed: bool,
    /// WAL size either side of this tick's checkpoint (AMUX-4811). Both are
    /// reported so "the WAL is small" and "the checkpoint did not run" are
    /// different readings, which is the distinction that hid this for a month.
    pub wal_before_bytes: Option<u64>,
    pub wal_after_bytes: Option<u64>,
    pub rotated_logs_removed: usize,
    pub rotated_logs_freed: u64,
    pub free_bytes: Option<u64>,
    pub took_ms: f64,
}

fn last_report_cell() -> &'static RwLock<Option<StorageReport>> {
    static CELL: std::sync::OnceLock<RwLock<Option<StorageReport>>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| RwLock::new(None))
}

pub fn last_report() -> Option<StorageReport> {
    last_report_cell().read().ok().and_then(|c| c.clone())
}

/// The directories the storage sweep REAPS BY AGE — the single authority on what
/// "ephemeral" means on this box (fourthcoffee, AMUX-3386). Each entry is (dir name
/// under home, retain-days env var, default days). `settings::is_ephemeral_path`
/// reads the NAMES from here so a config value persisted into ANY of them is
/// refused, and the reaper and the guard cannot drift: whatever gets pruned is,
/// by definition, unsafe to point durable config at. Add a scratch dir here and
/// both the reaper and the config-time-bomb guard pick it up at once.
pub const AGE_PRUNED_DIRS: &[(&str, &str, u64)] = &[
    ("media-cache", "AMUX_MEDIA_CACHE_RETAIN_DAYS", 30),
    ("uploads", "AMUX_UPLOADS_RETAIN_DAYS", 7),
    ("spin-dumps", "AMUX_SPIN_DUMPS_RETAIN_DAYS", 14),
    (
        "browser-screenshots",
        "AMUX_BROWSER_SCREENSHOTS_RETAIN_DAYS",
        14,
    ),
    (
        "email-attachments",
        "AMUX_EMAIL_ATTACHMENTS_RETAIN_DAYS",
        30,
    ),
    ("transcripts", "AMUX_TRANSCRIPTS_RETAIN_DAYS", 30),
];

/// Keep deleting a saturated table, one batch per write, until a batch comes
/// back short or the budget is spent. Logs one line either way:
/// `storage_retention_caught_up` or `storage_retention_backlog` (still behind
/// after the budget, so the next tick resumes; the table has no cursor).
async fn catch_up(state: &AppState, spec: &'static SweepSpec, now: f64) {
    let budget = catchup_budget_ms();
    if budget == 0 {
        return;
    }
    let started = std::time::Instant::now();
    let (mut batches, mut rows, mut last) = (0u32, 0usize, SWEEP_BATCH);
    while last == SWEEP_BATCH && (started.elapsed().as_millis() as u64) < budget {
        let sink: std::sync::Arc<std::sync::Mutex<Option<rusqlite::Result<usize>>>> = Default::default();
        let sink2 = sink.clone();
        let r = state.store.write_async(move |conn| {
            if let Ok(mut out) = sink2.lock() { *out = Some(sweep_batch(conn, spec, now)); }
            Ok(crate::db::WriteOutcome { applied: false, events: vec![] })
        }).await;
        let got = sink.lock().ok().and_then(|mut v| v.take());
        match (r, got) {
            (Ok(_), Some(Ok(n))) => { last = n; rows += n; batches += 1; }
            (r, got) => {
                let error = match (r, got) {
                    (Err(e), _) => e.to_string(),
                    (_, Some(Err(e))) => e.to_string(),
                    _ => "no receipt".to_string(),
                };
                tracing::warn!(verdict = "storage_retention_catchup_error", table = spec.table,
                    knob = spec.env, batches, rows, %error, "retention catch-up stopped on an error");
                return;
            }
        }
        tokio::task::yield_now().await;
    }
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let behind = last == SWEEP_BATCH;
    if behind {
        tracing::warn!(verdict = "storage_retention_backlog", table = spec.table, knob = spec.env,
            batches, rows, elapsed_ms, budget_ms = budget, measured = true, n_considered = rows,
            "retention still behind after this tick's catch-up budget; the next tick resumes");
    } else {
        tracing::info!(verdict = "storage_retention_caught_up", table = spec.table, knob = spec.env,
            batches, rows, elapsed_ms, measured = true, n_considered = rows,
            "retention caught up: the last batch came back short");
    }
}

pub async fn storage_tick(state: &AppState, home: &Path) -> StorageReport {
    let t0 = std::time::Instant::now();
    let now = unix_now();
    let mut rep = StorageReport {
        at: now,
        ..Default::default()
    };

    // Yield the sole writer between tables. Each sweep remains atomic and
    // revision-free, but worker commands can interleave with maintenance.
    for spec in SPECS {
        let sink: std::sync::Arc<std::sync::Mutex<Option<SweepResult>>> = Default::default();
        let sink2 = sink.clone();
        let result = state.store.write_async(move |conn| {
            let started = std::time::Instant::now();
            let result = sweep_guarded_delete(conn, spec, now);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            if elapsed_ms >= 100 {
                tracing::warn!(verdict="storage_retention_slow", table=spec.table,
                    elapsed_ms, measured=true, n_considered=1, result=?result,
                    "retention occupied the shared writer");
            }
            if let Ok(mut output) = sink2.lock() { *output = Some(result); }
            Ok(crate::db::WriteOutcome { applied:false, events:vec![] })
        }).await;
        // What survived, the sweep's log line and its diagnostic, on a read
        // connection: they count rows, and the writer must not (AF-1075).
        let written = sink.lock().ok().and_then(|v| v.clone());
        let reported = match written.clone() {
            Some(w) => state.store.read_async(move |conn| Ok(sweep_report(conn, spec, now, w))).await.ok(),
            None => None,
        };
        let outcome = match result {
            Err(error) => format!("Error({error})"),
            Ok(_) => reported.or(written.clone())
                .map(|v| format!("{v:?}"))
                .unwrap_or_else(|| "Error(retention receipt unavailable)".into()),
        };
        let first_rows = written;
        if let Some(SweepResult::Deleted { rows, .. }) = first_rows {
            if rows == SWEEP_BATCH {
                catch_up(state, spec, now).await;
            }
        }
        rep.tables.push((spec.table.to_string(), outcome));
        tokio::task::yield_now().await;
    }

    let logs = home.join("logs");
    rep.rotated_bytes = rotate_server_log(&logs).unwrap_or(0);
    let (rl_n, rl_b) = prune_rotated_logs(&logs);
    rep.rotated_logs_removed = rl_n;
    rep.rotated_logs_freed = rl_b;

    // Session log capping: each of ~50 sessions writes a .log that grows
    // without bound. At 20 MB default cap this keeps the logs/ dir under ~1 GB
    // steady state instead of the 4.5 GB measured on 2026-09-09.
    let (slr, slb) = rotate_session_logs(&logs);
    rep.session_logs_rotated = slr;
    rep.session_logs_rolled_bytes = slb;

    // Age-reaped dirs, driven by the AGE_PRUNED_DIRS authority (above) so the
    // prune and settings::is_ephemeral_path read ONE list. media-cache/uploads
    // prune logic was correct but only fired while GROWING; spin-dumps are
    // incident holding areas nothing had ever removed. Running them on a timer is
    // the whole fix.
    //
    // Upload references must be complete before deletion. Other flat cache
    // directories retain their existing age policy.
    let store = state.store.clone();
    let uploads = home.join("uploads");
    let keep = tokio::task::spawn_blocking(move || {
        store
            .read()
            .and_then(|conn| card_referenced_uploads(&conn, &uploads))
    })
    .await
    .unwrap_or_else(|error| Err(error.into()));
    if let Err(error) = &keep {
        rep.upload_refs_error = Some(error.to_string());
        tracing::warn!(%error, "upload retention deferred: references unavailable");
    }
    let empty: std::collections::HashSet<String> = std::collections::HashSet::new();
    let (mut files, mut bytes, mut kept) = (0usize, 0u64, 0usize);
    for (name, env_key, default_days) in AGE_PRUNED_DIRS {
        let days = env_u64(env_key, *default_days);
        let keeping = if *name == "uploads" {
            let Ok(keep) = &keep else { continue };
            keep
        } else {
            &empty
        };
        let (n, b, k) = prune_dir_by_age_keeping(&home.join(name), days * 86_400, env_key, keeping);
        files += n;
        bytes += b;
        kept += k;
    }
    rep.files_removed = files;
    rep.bytes_freed = bytes;
    rep.kept_card_referenced = kept;

    let log_refs = super::log_retention::references(state, "/logs/").await;
    rep.run_logs = super::log_retention::sweep(
        home,
        "logs",
        env_u64("AMUX_RUN_LOG_RETAIN_DAYS", 30),
        log_refs,
    )
    .await;
    rep.memory_entries_removed = crate::api::session_verbs::sweep_transcript_evidence();
    // Scratchpad expiry (owner, 2026-10-09: "everything should expire after 1
    // week, configurable in the scratchpad tab"). It moves, so it frees nothing.
    (rep.scratchpad_moved, rep.scratchpad_moved_bytes) = crate::api::scratchpad::sweep(home);

    // Directory-level pruning (evidence captures, etc.).
    let (mut dirs, mut dir_bytes) = (0usize, 0u64);
    for (name, env_key, default_days) in AGE_PRUNED_SUBDIRS {
        let days = env_u64(env_key, *default_days);
        let refs = super::log_retention::references(state, &format!("/{name}/")).await;
        let report = super::log_retention::sweep(home, name, days, refs).await;
        dirs += report.removed;
        dir_bytes += report.bytes_freed;
        rep.diagnostic_dirs.push((name.to_string(), report));
    }

    // Stale one-off build target directories.
    let (bn, bb) = prune_stale_build_targets(home);
    dirs += bn;
    dir_bytes += bb;

    // Temp browser session directories in playwright-auth/.
    let (pn, pb) = prune_temp_browser_dirs(home);
    dirs += pn;
    dir_bytes += pb;

    rep.dirs_removed = dirs;
    rep.dir_bytes_freed = dir_bytes;

    // The cheap half, every tick and unconditionally (AMUX-4811). This used to
    // be reachable only through maybe_vacuum below, so a tick that deleted
    // nothing never truncated the WAL and it grew until some later tick both
    // deleted something AND cleared the 24h vacuum interval.
    let (wal_before, wal_after) = checkpoint_wal(&state.store, home).await;
    rep.wal_before_bytes = wal_before;
    rep.wal_after_bytes = wal_after;

    // VACUUM reclaims disk space that DELETE freed inside SQLite but did not
    // return to the OS. Only run when something was actually deleted, and at
    // most once per day. Full VACUUM is expensive and stays gated; the WAL
    // checkpoint it used to carry now runs above on its own schedule.
    let total_deleted: usize = rep
        .tables
        .iter()
        .filter(|(_, v)| v.contains("Deleted { rows:") && !v.contains("rows: 0"))
        .count();
    if total_deleted > 0 {
        rep.vacuumed = maybe_vacuum(&state.store, home).await;
    }

    rep.free_bytes = disk_free_bytes(home);
    rep.took_ms = t0.elapsed().as_secs_f64() * 1000.0;
    *last_report_cell().write().unwrap() = Some(rep.clone());
    rep
}

pub fn spawn(state: AppState) -> Option<super::PeriodicTask> {
    let secs = env_u64("AMUX_STORAGE_SWEEP_SECS", STORAGE_TICK_SECS);
    if secs == 0 {
        tracing::info!("storage sweep: disabled (AMUX_STORAGE_SWEEP_SECS=0)");
        return None;
    }
    let home = amux_home();
    Some(super::spawn_periodic("storage", secs, move || {
        let state = state.clone();
        let home = home.clone();
        async move {
            let r = storage_tick(&state, &home).await;
            // `kept_card_referenced` is in the guard as well as the payload:
            // a tick whose only action was DECLINING to delete a card's
            // attachment is an action, and it was previously silent.
            let any_work = r.rotated_bytes > 0
                || r.session_logs_rotated > 0
                || r.files_removed > 0
                || r.kept_card_referenced > 0
                || r.dirs_removed > 0
                || r.vacuumed
                || r.rotated_logs_removed > 0
                || r.memory_entries_removed > 0
                || r.scratchpad_moved > 0
                || r.run_logs.removed > 0;
            if any_work {
                tracing::info!(
                    rotated_bytes = r.rotated_bytes,
                    session_logs_rotated = r.session_logs_rotated,
                    session_logs_rolled_bytes = r.session_logs_rolled_bytes,
                    files_removed = r.files_removed,
                    bytes_freed = r.bytes_freed,
                    kept_card_referenced = r.kept_card_referenced,
                    dirs_removed = r.dirs_removed,
                    dir_bytes_freed = r.dir_bytes_freed,
                    vacuumed = r.vacuumed,
                    rotated_logs_removed = r.rotated_logs_removed,
                    rotated_logs_freed = r.rotated_logs_freed,
                    memory_entries_removed = r.memory_entries_removed,
                    scratchpad_moved = r.scratchpad_moved,
                    scratchpad_moved_bytes = r.scratchpad_moved_bytes,
                    run_log_dirs_removed = r.run_logs.removed,
                    run_log_bytes_freed = r.run_logs.bytes_freed,
                    "storage sweep tick"
                );
            }
        }
    }))
}

/// `GET /api/debug/storage` — every knob, its current value, and what the last
/// sweep did. "How close are we?" in one request.
pub async fn debug_storage() -> axum::Json<Value> {
    let home = amux_home();
    let free = disk_free_bytes(&home);
    let r = last_report();
    // AF-320: `free_bytes: null` is the interesting case — the disk could not be
    // read, and every consumer of this endpoint is asking about disk pressure.
    // `SPECS.len()` is the retention population the report describes.
    let body = json!({
        "free_bytes": free,
        "free_gb": free.map(|b| (b as f64 / 1e9 * 10.0).round() / 10.0),
        "knobs": SPECS.iter().map(|s| json!({
            "table": s.table, "env": s.env, "retain_days": retain_days(s),
            "ts_col": s.ts_col, "unit": format!("{:?}", s.unit),
        })).collect::<Vec<_>>(),
        "server_log_max_mb": server_log_max_bytes() / 1024 / 1024,
        "session_log_max_mb": env_u64("AMUX_SESSION_LOG_MAX_MB", 20),
        "rotated_log_retain_days": env_u64("AMUX_ROTATED_LOG_RETAIN_DAYS", 3),
        "run_log_retain_days": env_u64("AMUX_RUN_LOG_RETAIN_DAYS", 30),
        "sweep_secs": env_u64("AMUX_STORAGE_SWEEP_SECS", STORAGE_TICK_SECS),
        "vacuum_max_db_bytes": env_u64("AMUX_VACUUM_MAX_DB_BYTES", AUTO_VACUUM_MAX_DB_BYTES),
        "dir_pruning": AGE_PRUNED_SUBDIRS.iter().map(|(name, env, default)| json!({
            "dir": name, "env": env, "retain_days": env_u64(env, *default),
        })).collect::<Vec<_>>(),
        "last": r.map(|r| json!({
            "at": r.at, "tables": r.tables, "rotated_bytes": r.rotated_bytes,
            "session_logs_rotated": r.session_logs_rotated,
            "session_logs_rolled_bytes": r.session_logs_rolled_bytes,
            "files_removed": r.files_removed, "bytes_freed": r.bytes_freed,
            "kept_card_referenced": r.kept_card_referenced,
            "upload_references": {"measured": r.upload_refs_error.is_none(), "why_unmeasured": r.upload_refs_error},
            "memory_entries_removed": r.memory_entries_removed,
            "scratchpad_moved": r.scratchpad_moved, "scratchpad_moved_bytes": r.scratchpad_moved_bytes,
            "run_logs": r.run_logs,
            "diagnostic_dirs": r.diagnostic_dirs,
            "dirs_removed": r.dirs_removed, "dir_bytes_freed": r.dir_bytes_freed,
            "vacuumed": r.vacuumed,
            "rotated_logs_removed": r.rotated_logs_removed,
            "rotated_logs_freed": r.rotated_logs_freed,
            "took_ms": r.took_ms,
        })),
    });
    axum::Json(match free {
        Some(_) => crate::api::measured::measured(body, SPECS.len()),
        None => crate::api::measured::unmeasured(
            body,
            "free space could not be read for the amux home, so no disk verdict here is \
             founded (`df -Pk` failed or returned nothing parseable)",
        ),
    })
}

/// Typed `Router<AppState>` to match the app router it merges into — the
/// handler itself needs no state, but a stateless `Router<()>` will not merge.
pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/api/debug/storage", axum::routing::get(debug_storage))
}

#[cfg(test)]
mod tests {
    #[test]
    fn failed_snapshot_probe_logs_unknown_and_positive_control_logs_measured() {
        // Tracing callsite interest is process-wide. Other tests concurrently
        // installing subscribers must not decide whether this control logs.
        if std::env::var_os("AMUX_TEST_SNAPSHOT_LOG_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "runtime_jobs::storage::tests::failed_snapshot_probe_logs_unknown_and_positive_control_logs_measured", "--nocapture"])
                .env("AMUX_TEST_SNAPSHOT_LOG_CHILD", "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Writer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for (script, measured) in [("exit 0", false), ("echo 'Snapshots for disk /:'", true)] {
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let writer = Writer(bytes.clone());
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_writer(move || writer.clone())
                .finish();
            let result = tracing::subscriber::with_default(subscriber, || {
                super::probe_local_snapshots(
                    "/bin/sh",
                    &["-c", script],
                    std::time::Duration::from_secs(1),
                )
            });
            assert_eq!(result.is_some(), measured);
            let logs = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            assert!(logs.contains("storage_snapshot_probe"), "{logs}");
            assert!(logs.contains(&format!("measured={measured}")), "{logs}");
            assert!(logs.contains("n_considered=0"), "{logs}");
            if !measured {
                assert!(
                    logs.contains("WARN") && logs.contains("why_unmeasured="),
                    "{logs}"
                );
            }
        }
    }

    #[test]
    fn native_snapshot_probe_preserves_zero_unknown_and_positive() {
        let budget = std::time::Duration::from_secs(2);
        assert_eq!(
            super::probe_local_snapshots("/bin/echo", &["Snapshots for disk /:"], budget),
            Some(vec![])
        );
        assert_eq!(
            super::probe_local_snapshots(
                "/bin/echo",
                &["Snapshots for disk /:\ncom.apple.TimeMachine.example.local"],
                budget
            ),
            Some(vec!["com.apple.TimeMachine.example.local".into()])
        );
        for script in [
            "exit 0",
            "echo 'Snapshots for disk /:'; exit 1",
            "echo diagnostic",
        ] {
            assert_eq!(
                super::probe_local_snapshots("/bin/sh", &["-c", script], budget),
                None,
                "{script}"
            );
        }
        assert_eq!(
            super::probe_local_snapshots("/no/such/amux-probe", &[], budget),
            None
        );
    }

    #[test]
    fn snapshot_probe_bounds_running_child_and_inherited_stdout() {
        for script in ["exec /bin/sleep 5", "/bin/sleep 1 & exit 0"] {
            let start = std::time::Instant::now();
            assert_eq!(
                super::probe_local_snapshots(
                    "/bin/sh",
                    &["-c", script],
                    std::time::Duration::from_millis(150)
                ),
                None
            );
            assert!(
                start.elapsed() < std::time::Duration::from_millis(900),
                "probe outlived its own deadline: {script}"
            );
        }
    }

    #[test]
    fn bounded_probe_drains_more_than_a_pipe_buffer_and_limits_output() {
        let budget = std::time::Duration::from_secs(5);
        // Finite deterministic byte streams. Without the ceiling the second
        // command succeeds with 2 MiB, rather than hitting a separate timeout.
        let bytes =
            super::bounded_output("/bin/dd", &["if=/dev/zero", "bs=65536", "count=2"], budget)
                .unwrap();
        assert_eq!(bytes.len(), 131072);
        assert_eq!(
            super::bounded_output("/bin/dd", &["if=/dev/zero", "bs=65536", "count=32"], budget),
            None
        );
    }

    use super::*;

    fn mem() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    /// A board built FROM THE MIGRATION CHAIN, never hand-rolled.
    ///
    /// The first version of this declared its own `issues` table with the seven
    /// columns `card_referenced_uploads` happens to read, and
    /// `tests/schema_fixtures.rs` failed it — correctly. A hand-rolled fixture
    /// that mirrors the real schema silently falls behind the moment a migration
    /// adds a column, and this query reads four text columns that could each be
    /// renamed under it. `test_memdb()` applies the real chain, so a rename
    /// breaks the PREPARE and the cell goes red instead of quietly returning an
    /// empty keep-set — which looks exactly like "no card references anything",
    /// the failure mode this whole change exists to remove.
    fn board(rows: &[(&str, &str, i64)]) -> Connection {
        let c = crate::db::migrate::test_memdb();
        for (id, desc, archived) in rows {
            let status = if id.starts_with("DISC") {
                "discarded"
            } else {
                "todo"
            };
            c.execute(
                // `created` is NOT NULL in the real schema. The hand-rolled
                // fixture this replaced did not have that column at all, which
                // is the drift the guard was pointing at, in miniature.
                "INSERT INTO issues (id,title,desc,status,archived,created,updated)
                 VALUES (?1,'t',?2,?3,?4,0,0)",
                rusqlite::params![id, desc, status, archived],
            )
            .unwrap();
        }
        c
    }

    fn aged_file(dir: &Path, name: &str, secs_old: u64) {
        let p = dir.join(name);
        let f = std::fs::File::create(&p).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs_old))
            .unwrap();
    }

    /// THE CELL THAT WOULD HAVE CAUGHT AMUX-3937. A card is durable and this
    /// directory is reaped by age, so the reaper was deleting the screenshot the
    /// card is about — 109 of 113 board references were already dead.
    ///
    /// The FIRST assertion is the one that makes the second mean anything: an
    /// aged file nobody references must still be reaped. Without it a keep-set
    /// that matched everything would pass, and the protection would be
    /// indistinguishable from having no reaper at all.
    #[test]
    fn an_aged_upload_a_live_card_points_at_is_not_reaped() {
        let dir = tempfile::tempdir().unwrap();
        aged_file(dir.path(), "referenced.png", 10 * 86_400);
        aged_file(dir.path(), "orphan.png", 10 * 86_400);
        let conn = board(&[("AMUX-1", "see /Users/owner/.amux/uploads/referenced.png", 0)]);
        let keep = card_referenced_uploads(&conn, dir.path()).unwrap();
        assert!(
            keep.contains("referenced.png"),
            "keep-set must find the reference: {keep:?}"
        );

        let (removed, _, kept) = prune_dir_by_age_keeping(dir.path(), 7 * 86_400, "TEST", &keep);
        assert!(
            dir.path().join("referenced.png").exists(),
            "a live card's attachment survives"
        );
        assert!(
            !dir.path().join("orphan.png").exists(),
            "an unreferenced aged file is reaped"
        );
        assert_eq!(
            (removed, kept),
            (1, 1),
            "and both outcomes are COUNTED, not just done"
        );
    }

    /// CONTROL, and the one that keeps this from becoming a leak: `discarded`
    /// and archived cards do NOT pin their attachments. Without this arm the
    /// protection would hold every file ever attached to any card forever, which
    /// is a worse bug than the one it fixes and would never show up as a failure.
    #[test]
    fn a_discarded_or_archived_card_does_not_pin_its_upload() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["discarded.png", "archived.png", "live.png"] {
            aged_file(dir.path(), name, 0);
        }
        let conn = board(&[
            ("DISC-1", "/Users/owner/.amux/uploads/discarded.png", 0),
            ("AMUX-2", "/Users/owner/.amux/uploads/archived.png", 1),
            ("AMUX-3", "/Users/owner/.amux/uploads/live.png", 0),
        ]);
        let keep = card_referenced_uploads(&conn, dir.path()).unwrap();
        assert!(
            keep.contains("live.png"),
            "positive control: a live card still pins"
        );
        assert!(
            !keep.contains("discarded.png"),
            "a discarded card must not pin its upload"
        );
        assert!(
            !keep.contains("archived.png"),
            "an archived card must not pin its upload"
        );
    }

    /// The reference is matched by FILENAME, so it has to survive the forms a
    /// card actually carries it in: the `@`-prefixed capture form, a bare URL
    /// path, and markdown. A regex that only matched one of these would leave
    /// most cards unprotected while the cells above still passed.
    #[test]
    fn the_reference_is_found_in_every_form_a_card_carries_it() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["at-form.png", "url-form.png", "md-form.png"] {
            aged_file(dir.path(), name, 0);
        }
        let conn = board(&[
            (
                "A",
                "make it automatic @/Users/owner/.amux/uploads/at-form.png",
                0,
            ),
            ("B", "screenshot: /api/uploads/url-form.png", 0),
            ("C", "![shot](/api/uploads/md-form.png) and text after", 0),
        ]);
        let keep = card_referenced_uploads(&conn, dir.path()).unwrap();
        for want in ["at-form.png", "url-form.png", "md-form.png"] {
            assert!(keep.contains(want), "{want} not found in {keep:?}");
        }
        // Trailing punctuation must not become part of the filename, or the
        // keep-set silently misses and the file is reaped anyway.
        assert!(!keep.iter().any(|k| k.ends_with(')') || k.ends_with(',')));
    }

    #[test]
    fn upload_retention_references_include_artifacts_saved_messages_and_pending_steering() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["artifact.png", "saved.png", "pending.png"] {
            aged_file(dir.path(), name, 0);
        }
        let conn = board(&[]);
        conn.execute_batch("INSERT INTO _amux_task_artifacts(id,task_id,kind,ref_value,created_at,updated_at) VALUES('a','t','file','/uploads/artifact.png',0,0);
            INSERT INTO saved_messages(label,text,created) VALUES('saved','/uploads/saved.png',0);
            INSERT INTO steering_queue(session,text,queued_at) VALUES('worker','/uploads/pending.png',0);").unwrap();
        let keep = card_referenced_uploads(&conn, dir.path()).unwrap();
        for file in ["artifact.png", "saved.png", "pending.png"] {
            assert!(keep.contains(file), "{file}");
        }
        conn.execute_batch("DROP TABLE saved_messages").unwrap();
        assert!(
            card_referenced_uploads(&conn, dir.path()).is_err(),
            "partial reference data is not a safe keep-set"
        );
    }

    #[test]
    fn upload_retention_protects_spaces_unicode_and_percent_encoded_file_urls() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["naïve café.txt", "report final.pdf", "unused final.pdf"] {
            aged_file(dir.path(), name, 40 * 86_400);
        }
        let conn = board(&[
            (
                "A",
                "Review file:///tmp/uploads/na%C3%AFve%20caf%C3%A9.txt and then reply",
                0,
            ),
            ("B", "See /uploads/report final.pdf for evidence", 0),
        ]);
        let keep = card_referenced_uploads(&conn, dir.path()).unwrap();
        let (removed, _, kept) = prune_dir_by_age_keeping(dir.path(), 7 * 86_400, "TEST", &keep);
        assert_eq!((removed, kept), (1, 2));
        assert!(dir.path().join("naïve café.txt").exists());
        assert!(dir.path().join("report final.pdf").exists());
        assert!(!dir.path().join("unused final.pdf").exists());
    }

    #[tokio::test]
    async fn upload_retention_defers_deletion_when_reference_probe_fails() {
        let home = tempfile::tempdir().unwrap();
        let store =
            std::sync::Arc::new(crate::db::Store::open(&home.path().join("test.db")).unwrap());
        store
            .write_async(|conn| {
                conn.execute_batch("DROP TABLE saved_messages")?;
                Ok(crate::db::WriteOutcome {
                    applied: false,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        let state = AppState {
            store,
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let uploads = home.path().join("uploads");
        std::fs::create_dir(&uploads).unwrap();
        aged_file(&uploads, "saved.png", 40 * 86_400);
        let report = storage_tick(&state, home.path()).await;
        assert!(
            uploads.join("saved.png").exists(),
            "probe failure must never mean no references"
        );
        assert!(report
            .upload_refs_error
            .as_deref()
            .unwrap()
            .contains("saved_messages"));
        assert_eq!(report.files_removed, 0);
    }

    #[test]
    fn cutoff_is_expressed_in_each_tables_own_unit() {
        let now = 1_786_381_783.0;
        let secs = cutoff_for(TsUnit::Secs, now, 1.0);
        let ms = cutoff_for(TsUnit::Millis, now, 1.0);
        // The whole module exists because these two differ by 1000x. If a
        // refactor ever makes them equal, every ms table empties on tick one.
        let s: f64 = secs.parse().unwrap();
        let m: f64 = ms.parse().unwrap();
        assert!(
            (m / s - 1000.0).abs() < 1.0,
            "millis cutoff must be 1000x the seconds cutoff"
        );
        assert!(cutoff_for(TsUnit::IsoText, now, 1.0).starts_with("2026-08-"));
    }

    #[test]
    fn iso_formatter_matches_the_writers_shape() {
        // Cross-checked against `date -u -r 1786400563` rather than written
        // from memory — the first version of this assertion was a guess and it
        // was a day and four hours out, which is how a "failing" test gets
        // "fixed" by loosening it.
        assert_eq!(iso_utc(1_786_400_563), "2026-08-10T22:22:43.000000+00:00");
    }

    /// GUARD 1, in the direction that actually destroys data: a SECONDS table
    /// mis-declared as `Millis` builds a cutoff 1000x too large, so every row
    /// looks ancient and the sweep would empty the table.
    #[test]
    fn age_retention_keeps_pending_capture_but_prunes_completed_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("retention.db")).unwrap();
        store.write(|conn| {
            let now=unix_now();
            conn.execute("INSERT INTO cmd_history(id,text,type,session,ts,capture_pending) VALUES (1,'unfinished task','user','fixture',1,1),(2,'old completed','user','fixture',2,0),(3,'recent','user','fixture',?1,0)",[(now*1000.0) as i64])?;
            let spec=SweepSpec {table:"cmd_history",ts_col:"ts",unit:TsUnit::Millis,env:"AMUX_TEST_CAPTURE_RETAIN_DAYS_UNUSED",default_days:90.0};
            assert!(matches!(sweep_one(conn,&spec,now),SweepResult::Deleted {rows:1,kept:2}));
            assert_eq!(conn.query_row("SELECT capture_pending FROM cmd_history WHERE id=1",[],|r| r.get::<_,i64>(0))?,1);
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM cmd_history WHERE id=2",[],|r| r.get::<_,i64>(0))?,0);
            Ok(crate::db::WriteOutcome {applied:true,events:vec![]})
        }).unwrap();
    }

    #[test]
    fn retention_batches_preserve_protected_rows_and_resume_remaining_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("batch.db");
        let now = unix_now();
        let spec = SweepSpec { table:"cmd_history", ts_col:"ts", unit:TsUnit::Millis,
            env:"AMUX_TEST_CAPTURE_RETAIN_DAYS_UNUSED", default_days:90.0 };
        {
            let store = crate::db::Store::open(&path).unwrap();
            store.write(move |c| {
                for id in 1..=600 {
                    c.execute("INSERT INTO cmd_history(id,text,type,session,ts,capture_pending) VALUES(?1,'aged','user','fixture',1,0)",[id])?;
                }
                c.execute("INSERT INTO cmd_history(id,text,type,session,ts,capture_pending) VALUES(601,'pending','user','fixture',1,1),(602,'recent','user','fixture',?1,0)",[(now*1000.0) as i64])?;
                Ok(crate::db::WriteOutcome {applied:true,events:vec![]})
            }).unwrap();
            store.write(move |c| {
                assert_eq!(sweep_one(c, &spec, now), SweepResult::Deleted {rows:256, kept:346});
                Ok(crate::db::WriteOutcome {applied:false,events:vec![]})
            }).unwrap();
        }
        // Reopening the same store is sufficient: unfinished batches have no
        // volatile cursor and protected pending capture remains ineligible.
        let store = crate::db::Store::open(&path).unwrap();
        let rev = store.current_rev().unwrap();
        store.write(move |c| {
            assert_eq!(sweep_one(c,&spec,now), SweepResult::Deleted {rows:256,kept:90});
            assert_eq!(sweep_one(c,&spec,now), SweepResult::Deleted {rows:88,kept:2});
            assert_eq!(sweep_one(c,&spec,now), SweepResult::Deleted {rows:0,kept:2});
            assert_eq!(c.query_row("SELECT capture_pending FROM cmd_history WHERE id=601",[],|r|r.get::<_,i64>(0))?,1);
            Ok(crate::db::WriteOutcome {applied:false,events:vec![]})
        }).unwrap();
        assert_eq!(store.current_rev().unwrap(),rev);
    }

    #[test]
    fn a_cutoff_that_would_empty_the_table_is_refused() {
        let c = mem();
        c.execute_batch("CREATE TABLE session_events (id INTEGER PRIMARY KEY, ts REAL, type TEXT)")
            .unwrap();
        let now = unix_now();
        for i in 0..10 {
            c.execute(
                "INSERT INTO session_events (ts) VALUES (?1)",
                rusqlite::params![now - i as f64 * 60.0],
            )
            .unwrap();
        }
        let wrong = SweepSpec {
            table: "session_events",
            ts_col: "ts",
            unit: TsUnit::Millis, // WRONG: this table is seconds.
            env: "AMUX_TEST_NOPE",
            default_days: 1.0,
        };
        let r = sweep_one(&c, &wrong, now);
        assert!(
            matches!(r, SweepResult::Refused { total: 10, .. }),
            "got {r:?}"
        );
        let left: i64 = c
            .query_row("SELECT COUNT(*) FROM session_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 10, "a refusal must not delete a single row");

        // Correctly declared, the same data keeps everything (rows are minutes
        // old, retention is a day) — which proves the refusal above came from
        // the unit and not from the data.
        let right = SweepSpec {
            unit: TsUnit::Secs,
            ..wrong
        };
        assert!(matches!(
            sweep_one(&c, &right, now),
            SweepResult::Deleted { rows: 0, kept: 10 }
        ));
    }

    /// The OTHER direction, which is silent: a MILLISECOND table mis-declared
    /// as `Secs` builds a cutoff 1000x too small, deletes nothing ever, and
    /// leaves a table growing behind a knob everyone believes bounds it.
    #[test]
    fn a_cutoff_that_can_never_fire_deletes_nothing_and_is_not_refused() {
        let c = mem();
        c.execute_batch("CREATE TABLE ms_log (id INTEGER PRIMARY KEY, ts INTEGER)")
            .unwrap();
        let now = unix_now();
        // A live table's real shape: old rows AND recent ones. (A table where
        // every row is older than retention trips guard 1 instead — see
        // `guard_1_also_refuses_a_legitimately_dormant_table`.)
        for d in [400.0, 300.0, 1.0] {
            c.execute(
                "INSERT INTO ms_log (ts) VALUES (?1)",
                rusqlite::params![((now - d * 86_400.0) * 1000.0) as i64],
            )
            .unwrap();
        }
        let wrong = SweepSpec {
            table: "ms_log",
            ts_col: "ts",
            unit: TsUnit::Secs, // WRONG: this table is milliseconds.
            env: "AMUX_TEST_NOPE2",
            default_days: 90.0,
        };
        // Safe, so not a refusal — but nothing is deleted despite every row
        // being 200-400 days old. Guard 2 logs the warning; the observable
        // contract is that data is untouched.
        assert_eq!(
            sweep_one(&c, &wrong, now),
            SweepResult::Deleted { rows: 0, kept: 3 }
        );
        // The tell guard 2 keys on, and it is NOT "very old": read as seconds,
        // a millisecond timestamp is dated tens of thousands of years in the
        // FUTURE, so the age is negative.
        let age_days = oldest_secs(&c, &wrong)
            .map(|s| (now - s) / 86_400.0)
            .unwrap();
        assert!(
            age_days < 0.0,
            "ms-as-secs must read as a future date, got {age_days} days"
        );

        // Declared correctly, the same rows sweep as intended.
        let right = SweepSpec {
            unit: TsUnit::Millis,
            ..wrong
        };
        assert_eq!(
            sweep_one(&c, &right, now),
            SweepResult::Deleted { rows: 2, kept: 1 }
        );
    }

    /// AF-1075: the writer half counts nothing. It reports kept as -1, and the
    /// read half fills in what survived, protected rows included, so the
    /// whole-table count no longer holds the single writer.
    #[test]
    fn the_writer_half_leaves_counting_to_the_read_half() {
        let c = mem();
        c.execute_batch("CREATE TABLE session_events (id INTEGER PRIMARY KEY, ts REAL, type TEXT)")
            .unwrap();
        let now = unix_now();
        for (d, ty) in [(200.0, "x"), (150.0, "chat.message"), (5.0, "x"), (1.0, "x")] {
            c.execute(
                "INSERT INTO session_events (ts, type) VALUES (?1, ?2)",
                rusqlite::params![now - d * 86_400.0, ty],
            )
            .unwrap();
        }
        let spec = SweepSpec {
            table: "session_events",
            ts_col: "ts",
            unit: TsUnit::Secs,
            env: "AMUX_TEST_UNSET_SESSION_EVENTS_SPLIT",
            default_days: 90.0,
        };
        let written = sweep_guarded_delete(&c, &spec, now);
        assert_eq!(written, SweepResult::Deleted { rows: 1, kept: -1 }, "the writer half does not count");
        assert_eq!(
            sweep_report(&c, &spec, now, written),
            SweepResult::Deleted { rows: 1, kept: 3 },
            "the read half counts the survivors, the protected 150-day chat row included"
        );
    }

    #[test]
    fn old_rows_go_and_new_rows_stay() {
        let c = mem();
        c.execute_batch("CREATE TABLE session_events (id INTEGER PRIMARY KEY, ts REAL, type TEXT)")
            .unwrap();
        let now = unix_now();
        for d in [200.0, 150.0, 100.0, 5.0, 1.0] {
            c.execute(
                "INSERT INTO session_events (ts) VALUES (?1)",
                rusqlite::params![now - d * 86_400.0],
            )
            .unwrap();
        }
        let spec = SweepSpec {
            table: "session_events",
            ts_col: "ts",
            unit: TsUnit::Secs,
            env: "AMUX_TEST_UNSET_SESSION_EVENTS",
            default_days: 90.0,
        };
        let r = sweep_one(&c, &spec, now);
        assert_eq!(
            r,
            SweepResult::Deleted { rows: 3, kept: 2 },
            "at 90d retention the 200/150/100-day rows go and 5d/1d stay"
        );
    }

    /// The known false positive, asserted so it is a documented property
    /// rather than a surprise. A table whose rows are ALL older than its
    /// retention (a subsystem that stopped being written months ago) is
    /// indistinguishable from a unit bug by looking at rows, so guard 1
    /// refuses and logs. That is the safe side of the trade: the cost is that
    /// a dormant table does not shrink, and a dormant table is not growing.
    /// The error names the table, so a human can lower the knob deliberately.
    #[test]
    fn guard_1_also_refuses_a_legitimately_dormant_table() {
        let c = mem();
        c.execute_batch("CREATE TABLE schedule_runs (id INTEGER PRIMARY KEY, ran_at INTEGER)")
            .unwrap();
        let now = unix_now();
        for d in [400.0, 300.0, 200.0] {
            c.execute(
                "INSERT INTO schedule_runs (ran_at) VALUES (?1)",
                rusqlite::params![(now - d * 86_400.0) as i64],
            )
            .unwrap();
        }
        let spec = SweepSpec {
            table: "schedule_runs",
            ts_col: "ran_at",
            unit: TsUnit::Secs, // CORRECT unit; the data really is all old.
            env: "AMUX_TEST_DORMANT",
            default_days: 90.0,
        };
        assert!(matches!(
            sweep_one(&c, &spec, now),
            SweepResult::Refused { total: 3, .. }
        ));
        let left: i64 = c
            .query_row("SELECT COUNT(*) FROM schedule_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 3, "refusing is safe: it never deletes");
    }

    #[test]
    fn disabling_a_table_with_zero_days_sweeps_nothing() {
        let c = mem();
        c.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, ts REAL)")
            .unwrap();
        std::env::set_var("AMUX_TEST_DISABLED_KNOB", "0");
        let spec = SweepSpec {
            table: "t",
            ts_col: "ts",
            unit: TsUnit::Secs,
            env: "AMUX_TEST_DISABLED_KNOB",
            default_days: 30.0,
        };
        assert_eq!(sweep_one(&c, &spec, unix_now()), SweepResult::Disabled);
        std::env::remove_var("AMUX_TEST_DISABLED_KNOB");
    }

    #[test]
    fn rotation_truncates_in_place_and_keeps_the_fd_valid() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path();
        let log = logs.join("server-rs.log");
        std::env::set_var("AMUX_SERVER_LOG_MAX_MB", "1");
        std::fs::write(&log, vec![b'x'; 2 * 1024 * 1024]).unwrap();

        // A writer holding the fd, exactly like the tracing appender.
        use std::io::Write;
        let mut fd = std::fs::OpenOptions::new().append(true).open(&log).unwrap();

        let rolled = rotate_server_log(logs).expect("should rotate");
        assert_eq!(rolled, 2 * 1024 * 1024);
        assert_eq!(
            std::fs::metadata(logs.join("server-rs.log.1"))
                .unwrap()
                .len(),
            2 * 1024 * 1024
        );
        assert_eq!(
            std::fs::metadata(&log).unwrap().len(),
            0,
            "must truncate in place"
        );

        // The held fd must still write to the SAME path — this is what a
        // rename would have broken, silently and permanently.
        fd.write_all(b"after\n").unwrap();
        assert!(std::fs::read_to_string(&log).unwrap().contains("after"));
        std::env::remove_var("AMUX_SERVER_LOG_MAX_MB");
    }

    #[test]
    fn prune_rotated_logs_skips_fresh_and_server_log() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path();
        // Fresh .log.1 should survive
        std::fs::write(logs.join("session-a.log.1"), b"recent").unwrap();
        // server-rs.log.1 should always survive (owned by rotate_server_log)
        std::fs::write(logs.join("server-rs.log.1"), b"server").unwrap();
        // Non-.log.1 files should survive
        std::fs::write(logs.join("session-b.log"), b"active").unwrap();

        std::env::set_var("AMUX_ROTATED_LOG_RETAIN_DAYS", "3");
        let (n, _) = prune_rotated_logs(logs);
        assert_eq!(n, 0, "nothing is old enough to prune");
        assert!(logs.join("session-a.log.1").exists());
        assert!(logs.join("server-rs.log.1").exists());
        assert!(logs.join("session-b.log").exists());

        // AGE EVERYTHING PAST THE CUTOFF. Without this the assertions above
        // pass because nothing was eligible, so they prove the age check and
        // say NOTHING about the server-log exclusion — the one rule this test
        // is named for. Retain 0 disables the sweep entirely, so drive it with
        // a real cutoff and backdated mtimes instead.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
        for f in ["session-a.log.1", "server-rs.log.1", "session-b.log"] {
            let h = std::fs::File::options()
                .write(true)
                .open(logs.join(f))
                .unwrap();
            h.set_modified(old).unwrap();
        }
        let (n, _) = prune_rotated_logs(logs);
        assert_eq!(n, 1, "only the aged session rotation is eligible");
        assert!(
            !logs.join("session-a.log.1").exists(),
            "an aged rotation is pruned"
        );
        assert!(
            logs.join("server-rs.log.1").exists(),
            "server-rs.log.1 belongs to rotate_server_log and must survive at any age"
        );
        assert!(
            logs.join("session-b.log").exists(),
            "a live .log is never a rotation"
        );
        std::env::remove_var("AMUX_ROTATED_LOG_RETAIN_DAYS");
    }

    #[test]
    fn prune_removes_only_files_older_than_the_age() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("fresh.mp4"), b"12345").unwrap();
        let (n, _) = prune_dir_by_age(dir.path(), 86_400, "AMUX_TEST");
        assert_eq!(n, 0, "a file created just now is not stale");
        let (n, _) = prune_dir_by_age(dir.path(), 0, "AMUX_TEST");
        assert_eq!(
            n, 0,
            "0 disables the sweep entirely rather than deleting everything"
        );
        assert!(dir.path().join("fresh.mp4").exists());
    }

    /// The WAL only shrinks when the checkpoint runs OUTSIDE a transaction,
    /// which is why `checkpoint_wal` and `maybe_vacuum` use `read_async` rather
    /// than `write_async` (AMUX-4811).
    ///
    /// This is the shape that shipped broken for as long as the job existed:
    /// `write_async` wraps every closure in an Immediate transaction
    /// (db/mod.rs:612), SQLite refuses to checkpoint inside one, and the only
    /// evidence was a WARN nobody had written yet. A 4.16 GB production
    /// database was carrying a 143 MB WAL when this was found.
    ///
    /// Both arms are asserted on purpose. Without the in-transaction arm this
    /// test would still pass if someone moved the pragma back under
    /// `write_async`, because the out-of-transaction arm alone proves only that
    /// SQLite can truncate, never that the caller lets it.
    #[test]
    fn a_wal_checkpoint_only_truncates_outside_a_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch("CREATE TABLE t(v BLOB);").unwrap();
        let blob = vec![b'x'; 8192];
        for _ in 0..400 {
            conn.execute("INSERT INTO t(v) VALUES (?1)", [&blob])
                .unwrap();
        }
        let wal = dir.path().join("t.db-wal");
        let size = || std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        let grown = size();
        assert!(
            grown > 0,
            "the fixture must actually produce a WAL to truncate"
        );

        // INSIDE a transaction: refused, exactly as the shipped bug was.
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
                .unwrap();
        let refused = tx.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        assert!(
            refused.is_err(),
            "a checkpoint inside a transaction must fail; if SQLite ever allows it, the \
             comments on checkpoint_wal and maybe_vacuum are wrong and should be corrected"
        );
        drop(tx);

        // OUTSIDE one: it truncates.
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        assert!(
            size() < grown,
            "checkpoint outside a transaction must shrink the WAL: {} -> {}",
            grown,
            size()
        );
    }

    /// A backlog larger than one batch clears in ONE tick (2026-10-16: one
    /// 256-row batch an hour left 137K rows past the 14-day bound), and the
    /// session.* 30-day rule trims status rows while message rows of the same
    /// age keep their 90 days.
    #[tokio::test]
    async fn a_saturated_table_catches_up_within_one_tick() {
        let home = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&home.path().join("amux.db")).unwrap());
        let now = unix_now();
        let old = now - 40.0 * 86_400.0;
        store.write_async(move |c| {
            for i in 0..1000 {
                c.execute("INSERT INTO session_events (ts, type, data) VALUES (?1, 'session.native_status', '{}')", rusqlite::params![old - i as f64])?;
            }
            c.execute("INSERT INTO session_events (ts, type, data) VALUES (?1, 'message.sent', '{}')", rusqlite::params![old])?;
            c.execute("INSERT INTO session_events (ts, type, data) VALUES (?1, 'session.native_status', '{}')", rusqlite::params![now])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let state = AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        storage_tick(&state, home.path()).await;
        let left: Vec<String> = store.read().unwrap()
            .prepare("SELECT type FROM session_events ORDER BY ts").unwrap()
            .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(left, vec!["message.sent".to_string(), "session.native_status".to_string()],
            "all 1000 aged status rows go in one tick; the 40-day message row and today's status row stay");
    }

    #[test]
    fn sweep_batch_deletes_only_what_sweep_one_would() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE session_events (id INTEGER PRIMARY KEY, ts REAL, type TEXT, data TEXT)").unwrap();
        let now = unix_now();
        let old = now - 40.0 * 86_400.0;
        for t in ["session.idle", "chat.message", "message.queued"] {
            c.execute("INSERT INTO session_events (ts, type) VALUES (?1, ?2)", rusqlite::params![old, t]).unwrap();
        }
        let spec = SPECS.iter().find(|s| s.env == "AMUX_SESSION_STATUS_EVENTS_RETAIN_DAYS").unwrap();
        assert_eq!(sweep_batch(&c, spec, now).unwrap(), 1, "only the session.* row is past 30 days for this spec");
        let ninety = SPECS.iter().find(|s| s.env == "AMUX_SESSION_EVENTS_RETAIN_DAYS").unwrap();
        assert_eq!(sweep_batch(&c, ninety, now).unwrap(), 0, "40 days is inside the 90-day bound");
    }

    #[tokio::test]
    async fn automatic_vacuum_size_guard_preserves_database_and_success_marker() {
        let home = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&home.path().join("amux.db")).unwrap());
        let rev = store.current_rev().unwrap();
        assert!(!maybe_vacuum_bounded(&store, home.path(), 1).await);
        assert!(!home.path().join(".last-vacuum").exists());
        assert_eq!(store.current_rev().unwrap(), rev);
        assert_eq!(store.read().unwrap().query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0)).unwrap(), "ok");
        assert!(!maybe_vacuum_bounded(&store, &home.path().join("missing"), u64::MAX).await,
            "unknown size must not authorize an unbounded rewrite");
    }

    #[tokio::test]
    async fn a_full_rewrite_runs_only_when_a_fifth_of_the_file_is_empty() {
        let home = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&home.path().join("amux.db")).unwrap());
        let sql = |q: &'static str| {
            let store = store.clone();
            async move {
                store.write_async(move |c| {
                    c.execute_batch(q)?;
                    Ok(crate::db::WriteOutcome { applied: false, events: vec![] })
                }).await.unwrap();
            }
        };
        let free = || store.read().unwrap().query_row("PRAGMA main.freelist_count", [], |r| r.get::<_, i64>(0)).unwrap();
        sql("CREATE TABLE filler (b BLOB); \
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000) \
             INSERT INTO filler SELECT zeroblob(8000) FROM n;").await;
        assert!(!maybe_vacuum_bounded(&store, home.path(), u64::MAX).await, "a full file is left alone");
        assert!(!home.path().join(".last-vacuum").exists(), "a skipped rewrite is not recorded as one");

        sql("DROP TABLE filler;").await;
        assert!(free() > 5000);
        assert!(maybe_vacuum_bounded(&store, home.path(), u64::MAX).await, "a mostly empty file is shrunk");
        assert_eq!(free(), 0);
    }

    /// The test above proves SQLITE's rule. It does NOT prove this module obeys
    /// it: both functions could be moved back under `write_async` and it would
    /// still pass, because it never touches our call sites. That gap is the
    /// whole defect (a checkpoint that silently never ran), so pin the callers
    /// too.
    ///
    /// Comment lines are excluded deliberately: the fix's own comments say the
    /// words "write_async" while explaining why not to use it, and a naive grep
    /// would fail on the corrected code.
    #[test]
    fn maintenance_paths_use_the_serialized_nontransactional_writer() {
        let src = include_str!("storage.rs");
        for func in ["async fn checkpoint_wal", "async fn maybe_vacuum_bounded"] {
            let start = src.find(func).unwrap_or_else(|| panic!("{func} not found"));
            let body = &src[start..];
            let end = body.find("\n}\n").map(|i| i + 2).unwrap_or(body.len());
            let code: String = body[..end]
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !code.contains(".write_async("),
                "{func} must not run its pragma through write_async: that wraps the closure in \
                 an Immediate transaction (db/mod.rs) and SQLite refuses a checkpoint or a \
                 VACUUM inside one. The failure is silent unless someone reads the WARN."
            );
            assert!(
                code.contains(".maintenance_async("),
                "{func} must use fixed maintenance on the sole writer, never a pooled reader"
            );
        }
    }
}

#[cfg(test)]
mod chat_retention_tests {
    use super::*;
    #[test]
    fn chat_history_is_never_swept_with_telemetry() {
        let spec = SPECS.iter().find(|s| s.table == "session_events").unwrap();
        assert_eq!(retention_eligible(spec), "COALESCE(type,'') <> 'chat.message'");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE session_events (ts INTEGER, type TEXT); \
            INSERT INTO session_events VALUES (1,'chat.message'),(1,'status'),(9999999999,'status');").unwrap();
        conn.execute(&format!("DELETE FROM session_events WHERE ts < 100 AND {}", retention_eligible(spec)), []).unwrap();
        let left: Vec<String> = conn.prepare("SELECT type FROM session_events ORDER BY ts").unwrap()
            .query_map([], |r| r.get(0)).unwrap().flatten().collect();
        assert_eq!(left, ["chat.message", "status"]);
    }
}
