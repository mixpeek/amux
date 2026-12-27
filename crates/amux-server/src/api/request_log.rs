//! Structured request log + native `/api/logs` (AMUX-2605).
//!
//! Three pieces, one file:
//!
//! 1. **The substrate**: [`middleware`] wraps the WHOLE router (outside the
//!    alias rewrite, so `path` is the RAW path the client sent) and records
//!    every API request into `_amux_request_log` (migration 0010). Rows ride
//!    a bounded channel to a background task that batch-inserts through the
//!    single-writer store — logging can never block or fail a request; on
//!    any error the row is dropped with a `tracing::warn`.
//! 2. **The Logs tab**: `GET /api/logs` + `GET /api/logs/raw`, ported from
//!    the Python server's LIVE handlers (amux-server.py:67673 — the second
//!    pair at :71933 is dead code: Python's dispatch is first-match and the
//!    :67673 block answers first). Same response shapes; where Python reads
//!    its own server.log, this serves the request log UNIONED with the
//!    tracing tail (`~/.amux/logs/server-rs.log`), each line labelled with
//!    its source.
//! 3. **Worker subset**: the `worker` column is derived from the path
//!    (`/api/sessions/{name}/*` -> name, `/api/workers/{id}/*` -> id), so a
//!    per-worker log is a FILTER over the global log (`?worker=`), never a
//!    second log to keep in step.
//!
//! Size discipline (the 25MB-dictation-upload rule): request bodies are
//! NEVER read by the logger — `req_bytes` comes from Content-Length only.
//! `error_body` (first [`ERROR_BODY_CHARS`] chars) is captured ONLY for
//! status >= 400, where bodies are small JSON by construction (and the
//! python proxy already buffers whole responses, so buffering a 4xx/5xx
//! here adds no new cost). `user_agent`/`req_meta` are char-capped.
//!
//! Retention: rows older than `AMUX_REQLOG_RETAIN_DAYS` (default 14; env >
//! server.env > default) are deleted opportunistically — every
//! [`SWEEP_EVERY`] inserted rows — and the delete COUNT is logged, so a
//! sweep that fires is visible and one that never fires is absent from the
//! log (ethos rule 4). Routine reads (a GET that succeeded in under a second
//! and names no worker) go after `AMUX_REQLOG_ROUTINE_DAYS` (default 8): see
//! [`sweep_routine_reads`].

use super::AppState;
use crate::db::{SharedStore, WriteOutcome};
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::TimeZone;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;

/// Caps, all applied BEFORE a row enters the channel. Everything stored is
/// bounded; nothing about a request can make its row large.
const USER_AGENT_CHARS: usize = 300;
const CLIENT_CHARS: usize = 160;
const QUERY_CHARS: usize = 500;
const CONTENT_TYPE_CHARS: usize = 120;

/// Query parameters whose VALUE is a credential. The dashboard sends the
/// owner bearer as `_token=` on every stream URL (a browser EventSource
/// cannot set a header), and OAuth callbacks carry `code` and `state`. The
/// request log is readable by every worker through `/api/logs`, so a stored
/// value there is the owner's credential handed to any worker. The key and
/// its position stay, so a row still says a token was sent.
const SECRET_QUERY_KEYS: &[&str] = &[
    "_token", "token", "access_token", "refresh_token", "id_token", "auth", "api_key", "apikey",
    "key", "password", "secret", "client_secret", "code", "state", "sig", "signature",
];
const REDACTED: &str = "[redacted]";

static SECRET_QUERY_RE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
    let keys = SECRET_QUERY_KEYS.iter().map(|k| regex::escape(k)).collect::<Vec<_>>().join("|");
    // A key at the start of the text or after ?, & or a JSON quote, then its
    // value up to the next separator.
    regex::Regex::new(&format!(r#"(?i)(^|[?&"])({keys})=([^&"\s\\]*)"#))
        .map_err(|e| {
            tracing::error!(target: "amux::request_log", measured = false, n_considered = 0,
                verdict = "query_redaction_unavailable", "the query redaction pattern did not build ({e}); queries are dropped whole");
        })
        .ok()
});

/// Replace each credential-bearing query value with `[redacted]`. Used on
/// the way in (so new rows never hold one) and on the way out (so rows
/// written before this existed are not served). Without the pattern the
/// whole text is withheld, never passed through.
pub(crate) fn redact_secrets(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('=') {
        return std::borrow::Cow::Borrowed(text);
    }
    let Some(re) = SECRET_QUERY_RE.as_ref() else {
        return std::borrow::Cow::Borrowed(REDACTED);
    };
    re.replace_all(text, |c: &regex::Captures| {
        if c[3].is_empty() || &c[3] == REDACTED {
            c[0].to_string()
        } else {
            format!("{}{}={REDACTED}", &c[1], &c[2])
        }
    })
}
// AMUX-3132: 500 cut the gate-not-acknowledged 409 body mid-object. That body
// carries the DISCRIMINATOR — `gate` (required), `missing` (the unmet subset),
// and `you_sent` (the caller's own gate_checked) — but a full gate refusal with
// its `how_to_ack` block runs ~600-900 chars, so `missing`/`you_sent` were
// truncated away and a log reader saw only the required gate and concluded the
// CLIENT was right and the server refused wrongly (109 such 409s/day, and the
// next reader reaches the same wrong verdict). Widened so the whole refusal —
// including what the caller sent — survives; the response already echoes the
// submission via `you_sent`, so this needs no request-body recording (which
// would carry content and privacy that this cap-bounded log deliberately avoids).
const ERROR_BODY_CHARS: usize = 2000;
/// Bounded channel: if the writer falls behind, rows are DROPPED (with a
/// warn), never queued unboundedly and never back-pressured onto requests.
const QUEUE_CAP: usize = 10_000;
/// Max rows folded into one write transaction.
const BATCH_MAX: usize = 512;
/// Retention sweep cadence: once per this many inserted rows.
const SWEEP_EVERY: u64 = 1000;
const DEFAULT_RETAIN_DAYS: f64 = 14.0;
/// The longest window a rate, percentile or usage count is taken over is the
/// health sweep's 192 h norm; inside it every row is kept, so none of them skews.
const DEFAULT_ROUTINE_DAYS: f64 = 8.0;
const ROUTINE_CURSOR_KEY: &str = "request_log_routine_cursor";
/// Rows one sweep looks at. More than SWEEP_EVERY, so a backlog drains.
const ROUTINE_SCAN_ROWS: i64 = 8_000;

// ---------------------------------------------------------------------------
// Row + logger (the substrate)
// ---------------------------------------------------------------------------

/// One request, fully capped, ready to insert.
#[derive(Debug)]
pub struct LogRow {
    pub ts: f64,
    pub method: String,
    pub path: String,
    pub family: String,
    pub status: u16,
    pub latency_ms: f64,
    pub client_ip: String,
    pub user_agent: String,

    pub amux_session: String,
    pub worker: Option<String>,
    pub req_bytes: Option<i64>,
    pub resp_bytes: Option<i64>,
    pub answered_by: String,
    pub error_body: Option<String>,
    pub req_meta: Option<String>,
    /// The dashboard's `X-Amux-Client` header: stable per-browser id, APP_VER,
    /// engine and PWA-standalone. The UA alone cannot tell two Safari tabs on
    /// one Mac from Safari and the installed PWA, which is the question when
    /// one browser shows "1 pending" and another shows Live. None = not sent.
    pub client: Option<String>,
}

/// Resolve the CALLER of a request, in the same order every handler uses.
///
/// Mirrors `session_verbs::hdr_worker`: `x-amux-worker` first, `x-amux-session`
/// as the fallback. Extracted so the middleware and its test share ONE
/// definition rather than the test restating the order — the two drifting is
/// exactly how the log came to disagree with the handlers in the first place.
pub(crate) fn caller_from_headers(h: &axum::http::HeaderMap) -> String {
    // An invited human is authenticated by the member cookie. Ordinary
    // X-Amux-Worker / X-Amux-Session values remain client-controlled, so the
    // internal member actor must win or multiplayer request history is
    // trivially spoofable.
    if let Some(actor) = super::org::local_member_actor(h) {
        return actor.to_string();
    }
    // A published app proved by its own credential (app_identity.rs), which
    // also dropped any worker header it sent.
    if let Some(app) = super::app_identity::actor(h) {
        return app.to_string();
    }
    for k in ["x-amux-worker", "x-amux-session"] {
        if let Some(v) = h.get(k).and_then(|v| v.to_str().ok()) {
            let v = v.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    String::new()
}

/// The host's 1-minute load average, or `None` if the OS would not say
/// (AMUX-3646).
///
/// `getloadavg(3)` rather than the `sysctl vm.loadavg` subprocess `metrics.rs`
/// shells out for. This runs on every log-batch flush, and forking a process per
/// flush to measure how oversubscribed the machine is would be the detector
/// paying its cost in the same resource as the fault (ethos rule 7's spin-catcher
/// lesson). Present on macOS and glibc alike, so no cfg branch.
///
/// `None`, never 0.0, when the call fails. A consumer reading absence as "idle"
/// would report an oversubscribed host as a quiet one, which inverts the exact
/// signal this exists to carry.
pub(crate) fn host_load1() -> Option<f64> {
    let mut avg = [0f64; 3];
    // SAFETY: getloadavg writes at most `nelem` doubles into the caller's array;
    // 3 is the documented maximum and the array is 3 long.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 3) };
    (n >= 1).then(|| (avg[0] * 100.0).round() / 100.0)
}

/// Cheap-to-clone handle the middleware sends rows through.
#[derive(Clone)]
pub struct RequestLogger {
    tx: tokio::sync::mpsc::Sender<LogRow>,
}

impl RequestLogger {
    pub fn spawn(store: SharedStore) -> Self {
        Self::spawn_with(store, retain_days_config(), SWEEP_EVERY)
    }

    /// Test seam: retention window + sweep cadence injectable so the sweep
    /// can be exercised without inserting 1000 rows.
    pub fn spawn_with(store: SharedStore, retain_days: f64, sweep_every: u64) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<LogRow>(QUEUE_CAP);
        // No runtime (a sync-context caller building a router for
        // inspection): rows will be dropped at send. Every production and
        // test caller runs inside tokio, so this is a guard, not a path.
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!("request log: no tokio runtime at spawn — rows will be dropped");
            return Self { tx };
        }
        tokio::spawn(async move {
            let mut since_sweep: u64 = 0;
            while let Some(first) = rx.recv().await {
                let mut batch = vec![first];
                while batch.len() < BATCH_MAX {
                    match rx.try_recv() {
                        Ok(r) => batch.push(r),
                        Err(_) => break,
                    }
                }
                since_sweep += batch.len() as u64;
                let sweep = since_sweep >= sweep_every;
                if sweep {
                    since_sweep = 0;
                }
                // AF-175: the boot of the process writing this batch. Constant
                // within a process, so read once here.
                let boot = crate::runtime_jobs::heartbeat::boot_at();
                // AMUX-3646: what the HOST was doing. Once per batch, beside
                // `boot` and for the same reason.
                let load1 = host_load1();
                let res = store
                    .write_async(move |conn| {
                        {
                            let mut stmt = conn.prepare_cached(
                                "INSERT INTO _amux_request_log \
                                 (ts, method, path, family, status, latency_ms, client_ip, \
                                  user_agent, amux_session, worker, req_bytes, resp_bytes, \
                                  answered_by, error_body, req_meta, boot_at, load1, client) \
                                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
                            )?;
                            for r in &batch {
                                stmt.execute(rusqlite::params![
                                    r.ts,
                                    r.method,
                                    r.path,
                                    r.family,
                                    r.status,
                                    r.latency_ms,
                                    r.client_ip,
                                    r.user_agent,
                                    r.amux_session,
                                    r.worker,
                                    r.req_bytes,
                                    r.resp_bytes,
                                    r.answered_by,
                                    r.error_body,
                                    r.req_meta,
                                                                    // AF-175: WHICH PROCESS logged this row.
                                    // Read once per batch below rather than
                                    // per row — it cannot change inside a
                                    // process, and re-reading it per row would
                                    // imply it could.
                                    boot,
                                    // AMUX-3646: the host's 1-minute load at
                                    // flush. Same value for every row in the
                                    // batch, and that is not an approximation
                                    // worth apologising for: a batch forms in
                                    // milliseconds and load1 averages a minute.
                                    load1,
                                    r.client,
])?;
                            }
                        }
                        if sweep {
                            if let Err(e) = sweep_routine_reads(conn, unix_now(), routine_days_config(), retain_days, ROUTINE_SCAN_ROWS) {
                                tracing::warn!(verdict = "request_log_routine_retention_failed", error = %e, measured = false, n_considered = 0,
                                    "routine reads could not be swept; rows kept");
                            }
                            let cutoff = unix_now() - retain_days * 86400.0;
                            conn.execute("DELETE FROM _amux_interaction_effects WHERE interaction_id IN
                                (SELECT id FROM _amux_interactions WHERE updated_at < ?1)", [(cutoff * 1000.0) as i64])?;
                            let receipts = conn.execute("DELETE FROM _amux_interactions WHERE updated_at < ?1", [(cutoff * 1000.0) as i64])?;
                            if receipts > 0 { tracing::info!(verdict="interaction_retention", n_considered=receipts, "Expired interaction receipts removed"); }
                            // The ledger keeps its own window (AMUX_LEDGER_RETAIN_DAYS,
                            // default a year): the interaction rows above are working
                            // state, the ledger rows written from them are the record.
                            let ledger_cutoff = ((unix_now() - super::ledger::retain_days() * 86400.0) * 1000.0) as i64;
                            if let Err(e) = super::ledger::prune(conn, ledger_cutoff) {
                                tracing::warn!(verdict="ledger_retention_failed", error=%e, "ledger retention prune failed; rows kept");
                            }
                            // CAPPED (AMUX-4750). This was an unbounded DELETE
                            // over a 3.2M-row table, so the size of one writer
                            // hold was however many rows happened to age out at
                            // once — and every non-GET request in the fleet
                            // waits behind that writer. The cap drains a
                            // backlog across sweeps instead of in one hold, the
                            // same shape the invariant-result trim already uses,
                            // including the rowid-IN form that a plain
                            // DELETE..LIMIT needs a nonstandard SQLite build to
                            // accept.
                            let deleted = conn.execute(
                                "DELETE FROM _amux_request_log WHERE rowid IN (
                                    SELECT rowid FROM _amux_request_log
                                     WHERE ts < ?1 LIMIT ?2)",
                                rusqlite::params![cutoff, RETENTION_BATCH_ROWS],
                            )?;
                            // The COUNT is the point (mandate: "count logged"):
                            // a sweep whose effect is invisible is a sweep
                            // nobody can verify fired.
                            // `batch_full` says a backlog is draining across
                            // sweeps (AMUX-4750's cap), not that retention
                            // stopped at what it found.
                            tracing::info!(
                                verdict = "request_log_retention",
                                deleted,
                                retain_days,
                                batch_cap = RETENTION_BATCH_ROWS,
                                batch_full = deleted as i64 >= RETENTION_BATCH_ROWS,
                                measured = true,
                                n_considered = deleted,
                                "request-log retention sweep"
                            );
                            // Worker tool calls (audit.rs) keep the same window
                            // as the requests they sit beside, capped the same way.
                            let cutoff_rfc = chrono::DateTime::from_timestamp(cutoff as i64, 0)
                                .map(|t| t.to_rfc3339()).unwrap_or_default();
                            let tools = conn.execute(
                                "DELETE FROM _amux_tool_events WHERE id IN (
                                    SELECT id FROM _amux_tool_events WHERE created_at < ?1 LIMIT ?2)",
                                rusqlite::params![cutoff_rfc, RETENTION_BATCH_ROWS],
                            ).unwrap_or(0);
                            if tools > 0 {
                                tracing::info!(deleted = tools, retain_days, verdict = "tool_event_retention", "tool-event retention sweep");
                            }
                        }
                        // applied:false — deliberately NO revision bump. The
                        // request log is observability substrate, not fleet
                        // state: bumping `_amux_rev` here would publish a
                        // phantom state change to every delta-sync client on
                        // EVERY request, and the SPA's own polling would then
                        // generate revisions that trigger more polling. The
                        // transaction still commits (apply_write commits
                        // regardless of `applied`).
                        Ok(WriteOutcome { applied: false, events: vec![] })
                    })
                    .await;
                if let Err(e) = res {
                    // Never propagate: logging must not fail anything.
                    tracing::warn!(error = %e, "request-log insert failed; rows dropped");
                }
            }
        });
        Self { tx }
    }

    fn send(&self, row: LogRow) {
        if let Err(e) = self.tx.try_send(row) {
            // Full or closed: drop the row, say so. A blocked logger must
            // never become back-pressure on the request path.
            tracing::warn!(error = %e, "request-log queue rejected a row (dropped)");
        }
    }
}

/// `AMUX_REQLOG_RETAIN_DAYS`: process env wins, then server.env, then 14 —
/// the same precedence config.rs gives every other knob.
pub(crate) fn retain_days_config() -> f64 {
    days_setting("AMUX_REQLOG_RETAIN_DAYS", DEFAULT_RETAIN_DAYS)
}

/// `AMUX_REQLOG_ROUTINE_DAYS`: days a routine read is kept. At or above
/// `AMUX_REQLOG_RETAIN_DAYS` it changes nothing. A check that needs successful
/// reads must not look back further than this.
pub(crate) fn routine_days_config() -> f64 {
    days_setting("AMUX_REQLOG_ROUTINE_DAYS", DEFAULT_ROUTINE_DAYS)
}

fn days_setting(key: &str, default: f64) -> f64 {
    if let Some(d) = std::env::var(key).ok().and_then(|v| v.parse::<f64>().ok()) {
        return d;
    }
    crate::config::parse_env_file(&super::settings::amux_home().join("server.env"))
        .get(key)
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(default)
}

/// Delete the routine reads in the next `scan` rows, once all of those rows are
/// older than `routine_days`, and remember where it stopped.
///
/// Measured 2026-12-23: 83% of 14.4M rows were a GET that succeeded in under a
/// second and named no worker, mostly the dashboard's own polling. Writes,
/// failures, slow requests and anything a worker asked for keep the full window.
/// It walks ids, so no index is needed and a sweep's cost has a ceiling; the
/// position is saved because a restart would otherwise start over.
fn sweep_routine_reads(conn: &rusqlite::Connection, now: f64, routine_days: f64, retain_days: f64, scan: i64) -> rusqlite::Result<usize> {
    use rusqlite::OptionalExtension;
    if !routine_days.is_finite() || routine_days < 0.0 || routine_days >= retain_days {
        return Ok(0);
    }
    let saved: i64 = conn
        .query_row("SELECT value FROM prefs WHERE key = ?1", [ROUTINE_CURSOR_KEY], |r| r.get::<_, String>(0))
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    // A replaced database starts its ids over.
    let last: i64 = conn.query_row("SELECT COALESCE(MAX(id), 0) FROM _amux_request_log", [], |r| r.get(0))?;
    let from = if saved > last { 0 } else { saved };
    let (end, newest, scanned): (Option<i64>, Option<f64>, i64) = conn.query_row(
        "SELECT MAX(id), MAX(ts), COUNT(*) FROM (SELECT id, ts FROM _amux_request_log WHERE id > ?1 ORDER BY id LIMIT ?2)",
        [from, scan],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let (Some(end), Some(newest)) = (end, newest) else { return Ok(0) };
    if newest >= now - routine_days * 86400.0 {
        return Ok(0);
    }
    let deleted = conn.execute(
        "DELETE FROM _amux_request_log WHERE id > ?1 AND id <= ?2 AND method = 'GET' \
           AND (status BETWEEN 200 AND 299 OR status = 304) AND latency_ms < 1000 \
           AND COALESCE(amux_session, '') = ''",
        [from, end],
    )?;
    conn.execute(
        "INSERT INTO prefs (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![ROUTINE_CURSOR_KEY, end.to_string()],
    )?;
    tracing::info!(verdict = "request_log_routine_retention", deleted, routine_days, through_id = end,
        measured = true, n_considered = scanned, "routine reads past their window removed");
    Ok(deleted)
}

// ---------------------------------------------------------------------------
// Middleware
// ---------------------------------------------------------------------------

/// Wrap the finished app (AFTER `aliases::alias_layer`, so this middleware
/// runs BEFORE the alias rewrite and sees the RAW client path). Same
/// wrapping shape as `alias_layer` — outer router whose fallback is the real
/// app — so it provably applies to every route including fallbacks.
/// Rows the retention sweep may delete in one writer acquisition (AMUX-4750).
///
/// Generous enough that ordinary daily churn clears in a single sweep, small
/// enough that a backlog cannot turn one sweep into a multi-second hold.
const RETENTION_BATCH_ROWS: i64 = 20_000;

pub fn layer(app: Router, store: SharedStore) -> Router {
    layer_with(app, RequestLogger::spawn(store))
}

/// Seam for tests: exact production wiring, injectable logger.
pub fn layer_with(app: Router, logger: RequestLogger) -> Router {
    Router::new()
        .fallback_service(app)
        .layer(axum::middleware::from_fn_with_state(logger, middleware))
}

/// What gets logged: every /api request EXCEPT `/api/events` (a long-lived
/// SSE stream — Python skips it too) and `/api/debug/*` (a debugging session
/// polling the instruments must not flood the instrument). Everything
/// outside /api — the SPA shell, /health, sw.js, icons — is a static-asset
/// or liveness path and is skipped by the prefix rule. Nothing else is
/// excluded.
fn should_log(path: &str) -> bool {
    if path != "/api" && !path.starts_with("/api/") {
        return false;
    }
    if path == "/api/events" || path.starts_with("/api/events/") {
        return false;
    }
    if path == "/api/debug" || path.starts_with("/api/debug/") {
        return false;
    }
    true
}

pub async fn middleware(State(logger): State<RequestLogger>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if !should_log(&path) {
        return next.run(req).await;
    }
    // RC-13: per-route counters count only what the request log records, so
    // non-/api paths (ids in /pub, /pages, /f) cannot become labels.
    super::route_metrics::record(req.method().as_str(), &path);
    let ts = unix_now();
    let started = std::time::Instant::now();
    let method = req.method().as_str().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    // Scoped block: a closure borrowing `req` may not outlive the borrow
    // into `next.run(req)` — and `&Request` is !Send (Body is !Sync), so the
    // closure must also drop before the await or the whole future loses Send.
    let (user_agent, amux_session, content_type, client) = {
        let hdr = |name: &str| {
            req.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        // CALLER IDENTITY: same resolution order the handlers use (AF-217).
        //
        // This read `x-amux-session` alone, while every handler resolves a
        // caller through `session_verbs::hdr_worker`, which tries
        // `x-amux-worker` FIRST and falls back to `x-amux-session`. So a client
        // that sends only `x-amux-worker` — which `amux send` does, because that
        // is the header carrying the server-stamped origin — was fully
        // identified to the handler and ANONYMOUS in the log.
        //
        // Measured by the 2026-08-25 log sweep: of 29 cross-group send refusals
        // in 24h, 27 had an empty `amux_session`, and the sender was recoverable
        // only by regexing it out of `error_body` prose. That is the endpoint
        // whose ENTIRE JOB is deciding based on who is sending, logging the
        // decision without the subject — and it made step 4 of the sweep
        // (401/403 bursts by client) undecidable: every row is 127.0.0.1 with a
        // blank session, so one lane looping and twelve lanes trying once are
        // the same picture. The sweep's first reading of it was in fact wrong.
        //
        // THIS IS NOT THE FALLBACK THE SWEEP CONTRACT FORBIDS, and the next
        // reader will think it is. That rule is about the `worker` COLUMN, which
        // is PATH-derived (`/api/sessions/{name}/*`) and therefore names the
        // TARGET of a request — using it as an author manufactures a mutation by
        // whoever was being written ABOUT. `x-amux-worker` is a caller-supplied
        // header naming the SENDER. Opposite direction, opposite failure.
        let caller = caller_from_headers(req.headers());
        (
            truncate_chars(&hdr("user-agent"), USER_AGENT_CHARS),
            caller,
            truncate_chars(&hdr("content-type"), CONTENT_TYPE_CHARS),
            Some(truncate_chars(&hdr("x-amux-client"), CLIENT_CHARS)).filter(|c| !c.is_empty()),
        )
    };
    // Content-Length ONLY — the logger never reads a request body (a
    // dictation upload is 25MB of audio; the SIZE is the telemetry).
    let req_bytes = req
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok());
    let client_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().to_string())
        .unwrap_or_default();
    let worker = worker_of(&path, &query);
    let family = family_of(&path);
    // AF-1790: started before the handler runs, so the caller's socket is
    // still open when lsof looks for it.
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|ci| ci.0);
    // A command is looked up inside auth, where the answer reaches the ledger
    // (attribution::observe); here only reads need one.
    let infer_eligible = !super::interactions::tracks(&method, &path) && peer
        .is_some_and(|p| should_infer_caller(&amux_session, client.is_some(), p.ip(), &family));
    let inference = peer
        .filter(|_| infer_eligible)
        .and_then(|p| InferSlot::take().map(|slot| (p.port(), slot)))
        .map(|(port, slot)| {
            tokio::task::spawn_blocking(move || {
                let _slot = slot;
                infer_local_caller(port)
            })
        });

    let res = next.run(req).await;
    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;

    let status = res.status().as_u16();
    let answered_by = res
        .headers()
        .get("x-amux-answered-by")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("native")
        .to_string();
    let mut resp_bytes = res
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok());
    // error_body only for failures. Error responses in this server (and the
    // python proxy, which buffers whole bodies anyway) are small JSON, so
    // buffering one is bounded in practice; success responses — including
    // multi-GB /api/file/raw streams — are never touched.
    let (res, error_body) = if status >= 400 {
        let (parts, body) = res.into_parts();
        match axum::body::to_bytes(body, usize::MAX).await {
            Ok(bytes) => {
                resp_bytes = Some(bytes.len() as i64);
                let enc = parts
                    .headers
                    .get(axum::http::header::CONTENT_ENCODING)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let text = decoded_error_body(&bytes, enc);
                (
                    Response::from_parts(parts, axum::body::Body::from(bytes)),
                    if text.is_empty() { None } else { Some(text) },
                )
            }
            Err(e) => {
                // The underlying body stream errored — the response was
                // already undeliverable; hand back what remains.
                tracing::warn!(error = %e, %path, "error-body capture failed");
                (Response::from_parts(parts, axum::body::Body::empty()), None)
            }
        }
    } else {
        (res, None)
    };

    let mut meta = serde_json::Map::new();
    // Who the server resolved for a command, and the process behind one that
    // named nobody.
    if let Some(w) = res.extensions().get::<super::attribution::Who>() {
        meta.insert("actor".into(), json!(w.principal.actor));
        meta.insert("authority".into(), json!(w.principal.authority));
        if w.principal.authority == "inferred:process" {
            meta.insert("caller_inferred".into(), json!(w.principal.claimed));
        }
        if let Some(p) = w.client.as_ref().map(|c| c.process.as_str()).filter(|p| !p.is_empty()) {
            meta.insert("caller_lineage".into(), json!(truncate_chars(p, 120)));
        }
    }
    if let Some(id) = res
        .headers()
        .get("x-amux-interaction-id")
        .and_then(|v| v.to_str().ok())
    {
        meta.insert("interaction_id".into(), json!(id));
    }
    if let Some(kind) = res
        .headers()
        .get("x-amux-command-kind")
        .and_then(|v| v.to_str().ok())
    {
        meta.insert("command_kind".into(), json!(kind));
    }
    if !query.is_empty() {
        meta.insert("query".into(), json!(truncate_chars(&redact_secrets(&query), QUERY_CHARS)));
    }
    if !content_type.is_empty() {
        meta.insert("content_type".into(), json!(content_type));
    }
    // AMUX-3513: an endpoint with requested-wait semantics (browser `wait`
    // polls up to a caller-chosen budget) declares it via this response
    // header, and the latency detectors skip the row — a timed-out wait is
    // the budget the CALLER asked for, not the service getting slower.
    if let Some(v) = res
        .headers()
        .get("x-amux-slow-ok")
        .and_then(|v| v.to_str().ok())
    {
        meta.insert("slow_ok".into(), json!(truncate_chars(v, 40)));
    }
    // AMUX-4779: which VERB a multi-verb route ran. `POST /api/browser/action`
    // is one path over seven actions whose costs differ by three orders of
    // magnitude (p50 9ms, p99 12698ms over 7 days), so the path alone is a
    // grouping key coarser than the population it groups, and a latency card
    // quoting a slow `wait` beside a `click`'s baseline points at the wrong
    // verb. Recorded the same way `command_kind` and `slow_ok` already are:
    // the handler sets a header, this lifts it.
    if let Some(v) = res
        .headers()
        .get("x-amux-action")
        .and_then(|v| v.to_str().ok())
    {
        if !v.is_empty() {
            meta.insert("action".into(), json!(truncate_chars(v, 40)));
        }
    }
    let full_dump = res.headers().contains_key("x-amux-full-dump");
    let finish = move |meta: serde_json::Map<String, Value>, inferred: Option<InferredCaller>| {
        let mut meta = meta;
        if let Some(i) = &inferred {
            meta.insert("caller_infer".into(), json!(i.verdict));
            if let Some(w) = &i.worker {
                meta.insert("caller_inferred".into(), json!(w));
            }
            if let Some(l) = &i.lineage {
                meta.insert("caller_lineage".into(), json!(truncate_chars(l, 120)));
            }
        }
        if full_dump {
            // AF-1789: one line per whole-board read, naming who made it.
            tracing::warn!(
                target: "board",
                verdict = "board_full_dump",
                caller_session = %amux_session,
                caller_inferred = %inferred.as_ref().and_then(|i| i.worker.as_deref()).unwrap_or(""),
                caller_infer = inferred.as_ref().map(|i| i.verdict).unwrap_or("not_needed"),
                caller_lineage = %inferred.as_ref().and_then(|i| i.lineage.as_deref()).unwrap_or(""),
                caller_ua = %user_agent,
                resp_bytes = resp_bytes.unwrap_or(-1),
                latency_ms = latency_ms as u64,
                "GET /api/board returned the whole board with every desc and log; \
                 ?session= or ?match= answers the usual question in a fraction of it (AF-1789)"
            );
        }
        let req_meta = if meta.is_empty() {
            None
        } else {
            Some(Value::Object(meta).to_string())
        };
        logger.send(LogRow {
            ts,
            method,
            path,
            family,
            status,
            latency_ms,
            client_ip,
            user_agent,
            amux_session,
            worker,
            req_bytes,
            resp_bytes,
            answered_by,
            error_body,
            req_meta,
            client,
        });
    };
    match inference {
        // The row waits for the lookup; the response does not.
        Some(handle) => {
            tokio::spawn(async move {
                let inferred = match tokio::time::timeout(INFER_WAIT, handle).await {
                    Ok(Ok(i)) => i,
                    _ => InferredCaller::verdict("timeout"),
                };
                finish(meta, Some(inferred));
            });
        }
        None => finish(meta, infer_eligible.then(|| InferredCaller::verdict("busy"))),
    }
    res
}

// ---------------------------------------------------------------------------
// Caller inference for headerless local requests (AF-1790)
// ---------------------------------------------------------------------------
//
// A curl from a worker's shell sends no X-Amux-Session: CLAUDE.md's read
// recipes do not set it. Measured 2026-12-11: 1,466 board requests a day came
// from local processes with no caller, 362 of them whole-board dumps, and the
// heavy readers could only be found by grepping transcripts. The caller's
// process still holds its end of the socket, and its environment carries
// AMUX_SESSION, so the server can name it. Limited to the board family and to
// INFER_MAX_IN_FLIGHT lookups at once: one lsof is ~60 ms, and every unnamed
// request (143k a day, mostly /api/computer) would be hours of CPU.

/// Where lsof is: macOS keeps it in /usr/sbin, Linux usually /usr/bin; the bare
/// name last, for anywhere else.
const LSOF_PATHS: &[&str] = &["/usr/sbin/lsof", "/usr/bin/lsof", "lsof"];

/// Longest the log row waits for a lookup before recording `timeout`.
const INFER_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
/// Concurrent lookups allowed; past it the row records `busy`.
const INFER_MAX_IN_FLIGHT: usize = 2;
static INFER_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A held lookup slot, released on drop.
struct InferSlot;

impl InferSlot {
    fn take() -> Option<Self> {
        use std::sync::atomic::Ordering::SeqCst;
        INFER_IN_FLIGHT
            .fetch_update(SeqCst, SeqCst, |n| (n < INFER_MAX_IN_FLIGHT).then_some(n + 1))
            .ok()
            .map(|_| InferSlot)
    }
}

impl Drop for InferSlot {
    fn drop(&mut self) {
        INFER_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Whose process sent a request, and how sure we are.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InferredCaller {
    /// `resolved`, `no_session` (process found, no AMUX_SESSION),
    /// `no_process` (socket already closed or not found), `unavailable`
    /// (lsof could not run), `timeout`.
    pub verdict: &'static str,
    pub pid: Option<u32>,
    pub worker: Option<String>,
    /// The process and its parents, `curl<bash<python3`, so a caller that
    /// carries no AMUX_SESSION (a script, a shell schedule) is still named.
    pub lineage: Option<String>,
}

impl InferredCaller {
    fn verdict(v: &'static str) -> Self {
        Self { verdict: v, pid: None, worker: None, lineage: None }
    }
}

/// A request worth a lookup: no caller named, not a dashboard tab (those send
/// X-Amux-Client), from this machine, and on the board.
fn should_infer_caller(caller: &str, has_client: bool, ip: std::net::IpAddr, family: &str) -> bool {
    caller.is_empty() && !has_client && ip.is_loopback() && family.starts_with("/api/board")
}

/// Pids from `lsof -F p` output other than `own`, in order.
fn pids_from_lsof(out: &str, own: u32) -> Vec<u32> {
    let mut pids: Vec<u32> = out
        .lines()
        .filter_map(|l| l.strip_prefix('p'))
        .filter_map(|p| p.trim().parse().ok())
        .filter(|p| *p != own)
        .collect();
    pids.dedup();
    pids
}

/// AMUX_SESSION from a process environment: NUL-separated (/proc) or the
/// space-separated tail of `ps -E` (macOS). The last occurrence wins, since on
/// macOS the command line comes first and may itself mention the variable.
fn session_from_env(env: &str) -> Option<String> {
    worker_from_env(env, &["AMUX_SESSION="])
}

/// Every variable a launch names its worker in. An isolated worker's launch
/// clears AMUX_SESSION and leaves its name in the others.
const WORKER_VARS: &[&str] = &["AMUX_SESSION=", "AMUX_WORKER=", "AMUX_ISOLATED_WORKER=", "AMUX_STATUS_WORKER="];

fn worker_from_env(env: &str, vars: &[&str]) -> Option<String> {
    env.split(['\0', ' ', '\n'])
        .filter_map(|kv| vars.iter().find_map(|v| kv.strip_prefix(v)))
        .map(str::trim)
        .rfind(|v| !v.is_empty())
        .map(str::to_string)
}

fn process_env(pid: u32) -> Option<String> {
    if let Ok(bytes) = std::fs::read(format!("/proc/{pid}/environ")) {
        return Some(String::from_utf8_lossy(&bytes).into_owned());
    }
    let args = ["-E".to_string(), "-ww".into(), "-o".into(), "command=".into(), "-p".into(), pid.to_string()];
    let out = ["/bin/ps", "/usr/bin/ps", "ps"].iter().find_map(|b| std::process::Command::new(b).args(&args).output().ok())?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The worker whose process holds the client end of a local TCP connection
/// from `peer_port`. Blocking: run it off the runtime.
pub(crate) fn infer_local_caller(peer_port: u16) -> InferredCaller {
    // By path first: the server runs under launchd with a PATH that has no
    // /usr/sbin, where macOS keeps lsof, so the bare name failed in production
    // (every lookup read `unavailable`, 2026-12-11) while the test, run from a
    // shell, passed.
    let args = ["-nP".to_string(), format!("-iTCP:{peer_port}"), "-sTCP:ESTABLISHED".into(), "-Fp".into()];
    let Some(out) = LSOF_PATHS.iter().find_map(|bin| std::process::Command::new(bin).args(&args).output().ok()) else {
        return InferredCaller::verdict("unavailable");
    };
    let pids = pids_from_lsof(&String::from_utf8_lossy(&out.stdout), std::process::id());
    let Some(&pid) = pids.first() else {
        return InferredCaller::verdict("no_process");
    };
    caller_of_pid(pid)
}

/// [`infer_local_caller`] off the runtime, bounded: at most [`INFER_WAIT`]-style
/// `wait`, and `busy` when the lookup slots are taken.
pub(crate) async fn infer_within(peer_port: u16, wait: std::time::Duration) -> InferredCaller {
    let Some(slot) = InferSlot::take() else { return InferredCaller::verdict("busy") };
    let task = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        infer_local_caller(peer_port)
    });
    match tokio::time::timeout(wait, task).await {
        Ok(Ok(i)) => i,
        _ => InferredCaller::verdict("timeout"),
    }
}

/// The parent pid and a short name for `pid`, from `ps`: the command's base
/// name, and for an interpreter the script it runs (`bash amuxhelper-poll.sh`),
/// since a chain of bare `bash` names nothing (12-12: the 5-minute whole-board
/// reader read `curl<bash`).
fn parent_and_comm(pid: u32) -> Option<(u32, String)> {
    let args = ["-o".to_string(), "ppid=,args=".into(), "-p".into(), pid.to_string()];
    let out = ["/bin/ps", "/usr/bin/ps", "ps"].iter().find_map(|b| std::process::Command::new(b).args(&args).output().ok())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (ppid, rest) = text.trim().split_once(char::is_whitespace)?;
    Some((ppid.trim().parse().ok()?, short_command(rest)))
}

/// `/bin/bash /x/scripts/poll.sh --flag` -> `bash poll.sh`; `/usr/bin/curl -sk ...` -> `curl`.
fn short_command(args: &str) -> String {
    let mut words = args.split_whitespace();
    let base = |w: &str| w.rsplit('/').next().unwrap_or(w).to_string();
    let Some(first) = words.next().map(base) else { return String::new() };
    let interpreter = matches!(first.trim_start_matches('-'), "bash" | "sh" | "zsh" | "dash" | "python" | "python3" | "node" | "ruby" | "perl");
    match words.find(|w| !w.starts_with('-')).filter(|_| interpreter) {
        Some(script) => format!("{} {}", first.trim_start_matches('-'), base(script)),
        None => first.trim_start_matches('-').to_string(),
    }
}

/// How far up the parents a lookup walks for an AMUX_SESSION.
const LINEAGE_DEPTH: usize = 4;

/// Name the worker behind `pid`: its own AMUX_SESSION, else the nearest of up
/// to LINEAGE_DEPTH parents that has one. Measured 2026-12-12: every
/// full-board dump that found its process read `no_session`. On macOS `ps -E`
/// shows no environment for Apple's own binaries (/usr/bin/curl, /bin/bash,
/// /bin/sh), so a worker's `curl` never shows its AMUX_SESSION; the agent
/// process two levels up does. The process and its parents are recorded either
/// way, so a caller with no worker anywhere above it is still named.
fn caller_of_pid(pid: u32) -> InferredCaller {
    caller_of_pid_within(pid, LINEAGE_DEPTH, session_from_env).0
}

/// [`caller_of_pid`] looking up to `most` parents, and whether it reached the
/// top of the process tree. "No worker" means nothing if it did not.
fn caller_of_pid_within(pid: u32, most: usize, named: fn(&str) -> Option<String>) -> (InferredCaller, bool) {
    let mut chain: Vec<String> = Vec::new();
    let mut at = pid;
    let mut top = false;
    for depth in 0..=most {
        let up = parent_and_comm(at);
        if let Some((_, comm)) = &up {
            chain.push(comm.clone());
        }
        if let Some(w) = process_env(at).as_deref().and_then(named) {
            return (InferredCaller {
                verdict: if depth == 0 { "resolved" } else { "resolved_parent" },
                pid: Some(pid), worker: Some(w), lineage: Some(chain.join("<")),
            }, true);
        }
        match up {
            Some((ppid, _)) if ppid > 1 && ppid != std::process::id() && depth < most => at = ppid,
            Some((ppid, _)) => {
                top = ppid <= 1 || ppid == std::process::id();
                break;
            }
            None => break,
        }
    }
    (InferredCaller { verdict: "no_session", pid: Some(pid), worker: None, lineage: (!chain.is_empty()).then(|| chain.join("<")) }, top)
}

/// Whether the local process on the other end of `peer_port` runs under a
/// worker: `Ok(Some(worker))`, `Ok(None)` when it was followed to the top of
/// the process tree and no worker is above it, `Err(why)` when that could not
/// be established. For a decision only a person may make (api/reviews.rs).
pub(crate) async fn worker_behind(peer_port: u16) -> Result<Option<String>, &'static str> {
    let task = tokio::task::spawn_blocking(move || {
        let args = ["-nP".to_string(), format!("-iTCP:{peer_port}"), "-sTCP:ESTABLISHED".into(), "-Fp".into()];
        let out = LSOF_PATHS.iter().find_map(|bin| std::process::Command::new(bin).args(&args).output().ok()).ok_or("lsof is not installed")?;
        let text = String::from_utf8_lossy(&out.stdout);
        let own = std::process::id();
        let pids = pids_from_lsof(&text, own);
        let Some(&pid) = pids.first() else {
            // Our own end is still open and nobody visible holds the other: it
            // belongs to another user (the Tailscale proxy, say). Workers run as
            // this user, so theirs are always visible. Our end gone too means the
            // caller hung up before it could be looked at.
            return if text.lines().any(|l| l == format!("p{own}")) { Ok(None) } else { Err("the caller hung up before it could be traced") };
        };
        match caller_of_pid_within(pid, 40, |e| worker_from_env(e, WORKER_VARS)) {
            (InferredCaller { worker: Some(w), .. }, _) => Ok(Some(w)),
            (_, true) => Ok(None),
            (_, false) => Err("its parent processes could not be read"),
        }
    });
    match tokio::time::timeout(std::time::Duration::from_secs(8), task).await {
        Ok(Ok(r)) => r,
        _ => Err("the lookup took too long"),
    }
}

// ---------------------------------------------------------------------------
// Derivations
// ---------------------------------------------------------------------------

/// Family = the boundary-registry family that owns this path (longest
/// match), else the first two segments (`/api/<seg>`). Registry-derived so
/// sweep groupings share the predicate of the ownership table they report
/// on; the fallback covers python-only paths (e.g. `/api/git/...`) that a
/// client sent to this origin.
pub fn family_of(path: &str) -> String {
    let mut best: Option<&str> = None;
    let owns =
        |fam: &str| path == fam || (path.starts_with(fam) && path[fam.len()..].starts_with('/'));
    for (fam, _) in super::py_proxy::NATIVE_FAMILIES {
        if owns(fam) && best.is_none_or(|b| fam.len() > b.len()) {
            best = Some(fam);
        }
    }
    for f in super::py_proxy::PROXIED_FAMILIES {
        if owns(f.family) && best.is_none_or(|b| f.family.len() > b.len()) {
            best = Some(f.family);
        }
    }
    best.map(str::to_string)
        .unwrap_or_else(|| path.split('/').take(3).collect::<Vec<_>>().join("/"))
}

/// Path-derived TARGET worker: `/api/sessions/{name}/*` -> name,
/// `/api/workers/{id}/*` -> id, else None. This single derivation is what
/// makes the worker log a subset of the global log. `/api/sessions/self`
/// resolves through its `?session=` query param (that route's contract)
/// rather than recording the literal "self".
pub fn worker_of(path: &str, query: &str) -> Option<String> {
    for prefix in ["/api/sessions/", "/api/workers/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            let seg = rest.split('/').next().unwrap_or("");
            if seg.is_empty() {
                return None;
            }
            let name = percent_decode(seg);
            if name == "self" {
                return query
                    .split('&')
                    .find_map(|kv| {
                        kv.strip_prefix("session=")
                            .or_else(|| kv.strip_prefix("worker="))
                    })
                    .map(percent_decode)
                    .filter(|s| !s.is_empty());
            }
            return Some(name);
        }
    }
    None
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Char-boundary-safe truncation (a byte slice through a UTF-8 char panics).
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

/// Decode a captured error body for storage, honouring `Content-Encoding`.
///
/// INCIDENT (AF-57, found by the 2026-08-15 log sweep). This middleware is the
/// OUTERMOST layer — deliberately, so it records the RAW path the client sent —
/// which means it runs AFTER `CompressionLayer`, so for any client sending
/// `Accept-Encoding: gzip` the bytes here are already gzipped. They were then
/// put through `String::from_utf8_lossy` and stored, which does not merely make
/// them unreadable: 875 of ~3.8KB became U+FFFD in the specimen, so `\x1f\x8b`
/// is now `\x1f\xef\xbf\xbd` and the gzip stream is UNRECOVERABLE. The field
/// exists so a 5xx can be diagnosed without a repro, and `/api/why` and autofix
/// both read it; for every compressed error response all three got noise, and
/// 2KB of destroyed bytes was written per row to hold it.
///
/// It hid because the failure is invisible from the producer's side and only
/// SOMETIMES fires: a curl without `Accept-Encoding` stores perfect JSON, so the
/// same endpoint reads fine or reads as mojibake depending on the client. Half
/// the groups in that sweep were readable, which is exactly what makes the
/// broken half look like a weird payload rather than a logging bug.
///
/// Every branch is honest: decode when we can, and when we cannot say SO in the
/// stored text rather than writing bytes that merely look like data. A marker a
/// reader can act on beats a plausible-looking string that is noise (ethos rule
/// 4 — a wrong answer must be detectable from what we keep).
fn decoded_error_body(bytes: &[u8], content_encoding: &str) -> String {
    let enc = content_encoding.trim().to_ascii_lowercase();
    let raw: std::borrow::Cow<'_, [u8]> = match enc.as_str() {
        "" | "identity" => std::borrow::Cow::Borrowed(bytes),
        "gzip" | "x-gzip" => {
            use std::io::Read;
            let mut out = Vec::new();
            match flate2::read::GzDecoder::new(bytes)
                .take(ERROR_BODY_DECODE_LIMIT)
                .read_to_end(&mut out)
            {
                Ok(_) => std::borrow::Cow::Owned(out),
                // Truncated or corrupt stream: say which, rather than storing
                // the compressed bytes and letting a reader think it is content.
                Err(e) => {
                    // WARN, not silence: this is the two-fixes rule applied to
                    // the fix itself. The marker below reaches the daily sweep
                    // (it lands in /api/logs/analyze's sample), but a sweep runs
                    // once a day and a reader has to be looking at error_body.
                    // A WARN puts the same fact where a log sweep finds it too.
                    tracing::warn!(target: "request_log",
                        "[error-body/AF-57] gzip error body failed to decode ({e}) — \
                         {} compressed bytes stored as a marker. Diagnostics for this \
                         status are degraded until it is fixed.", bytes.len());
                    return format!(
                        "<gzip error body could not be decoded: {e}; {} compressed bytes>",
                        bytes.len()
                    );
                }
            }
        }
        other => {
            // Not deduped deliberately. This fires only when a NEW Content-
            // Encoding appears on a response — i.e. someone changed the
            // compression layer — which is not a steady state. If it ever does
            // become a storm, the storm IS the signal, and a silenced one-shot
            // would hide exactly the fleet-wide change worth knowing about.
            tracing::warn!(target: "request_log",
                "[error-body/AF-57] error body is {other}-encoded and this build cannot \
                 decode it — {} bytes stored as a marker. Every error body in this \
                 encoding is now undiagnosable; teach decoded_error_body about {other}.",
                bytes.len());
            return format!(
                "<error body is {other}-encoded and this build cannot decode it; \
                 {} encoded bytes>",
                bytes.len()
            );
        }
    };
    let text = String::from_utf8_lossy(&raw);
    let n = text.chars().count();
    if n <= ERROR_BODY_CHARS {
        return text.into_owned();
    }
    // SAY that it was cut (AF-59). Error bodies are JSON, so a bare truncation
    // produces a string that is INVALID JSON and indistinguishable from a
    // malformed response — a consumer calling serde_json::from_str just fails,
    // and the natural conclusion is "the endpoint returned garbage" rather than
    // "the log trimmed it". Measured 2026-08-15: 6 of 277 bodies in 24h sat at
    // the cap, every one unparseable, including two gate-409s minutes old.
    //
    // AMUX-3132 already hit this and raised the cap 500 -> 2000, which moved the
    // threshold without changing the failure: anything over the new number is
    // silently invalid in exactly the same way. A cap that announces itself
    // stops being a trap at every size, which is why this is the fix rather than
    // a third number.
    let kept: String = text.chars().take(ERROR_BODY_CHARS).collect();
    format!(
        "{kept}\u{2026}<truncated by the request log: kept {ERROR_BODY_CHARS} of {n} chars; \
             this string is deliberately NOT valid JSON>"
    )
}

/// Cap on DECOMPRESSED error-body bytes. A compressed body is an amplification
/// vector — a few KB of gzip can expand to gigabytes — and this runs on every
/// 4xx/5xx, so the bound is on the output, not the input. Generous next to
/// `ERROR_BODY_CHARS` (2000) because truncation there should be what trims the
/// text; this is the safety net, not the policy.
const ERROR_BODY_DECODE_LIMIT: u64 = 1 << 20;

/// Minimal %XX decoder for path segments (session names arrive encoded from
/// the SPA). Invalid escapes pass through untouched.
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 3 <= bytes.len() {
            if let Some(b) = s
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// GET /api/logs + /api/logs/raw (the SPA Logs tab)
// ---------------------------------------------------------------------------

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(get_logs))
        .route("/raw", get(get_logs_raw))
        // Deterministic analysis (AMUX-2610): pure computation over the
        // request log — no model call anywhere in either handler.
        .route("/analyze", get(analyze))
        .route("/stats", get(stats))
        .route("/writers", get(writers))
}

/// GET /api/logs — Python's LIVE handler shape (amux-server.py:67673):
/// `{"events": [...], "count": N}`, params `category` / `session` / `limit`
/// (SPA sends `limit=500` + optional `category`, app.js:16520). Events carry
/// the exact key set of Python's ring events (ts/type/action/target/session/
/// detail/status/ip/actor/req/resp/method/ms) plus additive fields the sweep
/// needs (family/worker/latency_ms/answered_by/level/source/...).
///
/// Additive params (not sent by the SPA today, needed by the daily sweep —
/// docs/rust-migration/log-sweep.md): `worker` (the per-worker subset),
/// `amux_session` (the CALLER, exactly — see AF-521 at its clause below; this is
/// the attribution step 5 mandates and `session=` deliberately does not give),
/// `since` + `until` (unix ts, a HALF-OPEN window `since < ts <= until`),
/// `family`, `min_status`, `max_status`, `answered_by`. Additive response fields:
/// `total_matched` — the pre-LIMIT count, so volume questions are
/// answerable without paging (the page-vs-corpus trap) — and `ignored_params`,
/// the keys the caller sent that this endpoint did not consume.
///
/// `until` exists because this list used to stop at `since` (AF-230), and a
/// lower bound alone is not a window: with `ORDER BY ts DESC LIMIT <=2000`
/// every call returns the same newest rows, so paging backward was
/// impossible and a caller asking for 24h got an unannounced slice of it.
/// `total_matched` is the pre-LIMIT count and stays the right answer for
/// "how many" — `until` is for when you need the ROWS across a window
/// wider than 2000 of them.
/// Query keys `GET /api/logs` actually consumes. Anything else is DROPPED by
/// design — AF-402 settled that ("the fix is to make the param real rather than
/// to start rejecting unknown ones"), and a blanket 400 is unsafe here because
/// any client may append a cache-buster. The decision this list serves is the
/// other one: a drop that nobody can SEE is what makes the class recur.
///
/// Four endpoints have now shipped the same defect and been fixed one at a time
/// — AF-402 (`max_status`, this endpoint), BACKE-3228 (/api/board), MF-822
/// (/api/health), AF-518 (/api/scope). Every instance has the same shape: an
/// ignored filter returns a SUPERSET that looks exactly like an answer, so the
/// caller reads a confident wrong result rather than an error.
const RECOGNISED_LOG_PARAMS: &[&str] = &[
    "limit",
    "category",
    "session",
    "worker",
    "amux_session",
    "family",
    "since",
    "until",
    "min_status",
    "max_status",
    "answered_by",
    // `ip`, because the sweep's step 4 is "group by client IP" and without a
    // filter it can only be answered by paging unfiltered rows. Found by the
    // 2026-09-09 sweep: `?ip=100.66.26.84` came back `ignored_params: ["ip"]`
    // with `total_matched` 222,564 — the WHOLE log under one address's name,
    // which is the AF-521 shape the `session=` note below is about. The
    // question it blocked was "has this client recovered", which needs that
    // one client's history and nothing else.
    "ip",
];

/// Keys the caller sent that `GET /api/logs` neither consumed nor treats as a
/// benign cache-buster: the ones they think are filtering and that did nothing.
///
/// Pure over the key set so it is tested without an HTTP round-trip, and sorted
/// so the assertion does not depend on HashMap order.
fn ignored_log_params<'a>(keys: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut out: Vec<String> = keys
        .filter(|k| {
            let lk = k.to_ascii_lowercase();
            !RECOGNISED_LOG_PARAMS.contains(&lk.as_str())
                && !crate::api::board::BENIGN_QUERY_KEYS.contains(&lk.as_str())
        })
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

async fn get_logs(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let limit: i64 = q
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(200)
        .clamp(1, 2000);
    let category = q.get("category").map(String::as_str).unwrap_or("");
    // This EARLY RETURN was the bug (owner: "these tabs in the logs dont
    // work"). It answered empty for every category except http, so five of the
    // six Logs tabs were dead — and the comment justified it by saying the
    // categories "live in python's process", which stopped being true when this
    // origin became the only server.
    //
    // The row already carries `family`, and a category is just a human grouping
    // OF families, so the filter is a family clause rather than a fabrication.
    // `http` keeps meaning "everything not in a named group", which is what the
    // tab has always shown.

    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<rusqlite::types::Value> = Vec::new();
    if !category.is_empty() {
        let fams = families_for_category(category);
        if fams.is_empty() {
            // "http" = everything NOT claimed by a named group, so it is the
            // complement rather than a list.
            let named = NAMED_CATEGORY_FAMILIES.join("','");
            clauses.push(format!("COALESCE(family,'') NOT IN ('{named}')"));
        } else {
            let holes = fams.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            clauses.push(format!("COALESCE(family,'') IN ({holes})"));
            for f in fams {
                params.push(rusqlite::types::Value::Text(f.to_string()));
            }
        }
    }
    if let Some(s) = q.get("session").filter(|s| !s.is_empty()) {
        // Python's `session` concept on http events mixes the TARGET session
        // (classified from the path) with the caller header; match either so
        // neither reading silently filters to zero.
        clauses.push("(worker = ? OR amux_session = ?)".into());
        params.push(s.clone().into());
        params.push(s.clone().into());
    }
    if let Some(w) = q.get("worker").filter(|s| !s.is_empty()) {
        clauses.push("worker = ?".into());
        params.push(w.clone().into());
    }
    // `amux_session` — the CALLER, exactly, with no worker fallback (AF-521).
    //
    // The sweep contract's step 5 mandates this attribution in bold ("Attribute
    // on `amux_session` ONLY. Never fall back to `worker`") and says the endpoint
    // enforces it. That is true of `/api/logs/writers`, the AGGREGATE. On THIS
    // endpoint — the deep dive the same step routes you to when you need the
    // rows — the rule had no query at all: `session=` is deliberately the OR
    // above, `worker=` is the forbidden half on its own, and `amux_session=`
    // was not a param, so it was dropped and the answer was the whole log.
    //
    // Measured 2026-09-06: `session=fourthcoffee` returned 146 rows of which 137 have
    // an EMPTY amux_session; fourthcoffee made 9. `amux_session=fourthcoffee` returned
    // 46,729 — every row in the window. The drop fails toward the accusation,
    // which is the one direction this step must never fail in.
    if let Some(a) = q.get("amux_session").filter(|s| !s.is_empty()) {
        clauses.push("amux_session = ?".into());
        params.push(a.clone().into());
    }
    if let Some(f) = q.get("family").filter(|s| !s.is_empty()) {
        clauses.push("family = ?".into());
        params.push(f.clone().into());
    }
    // EXACT match, not a prefix or LIKE. An IP is an identifier, and a prefix
    // match on one silently widens 100.66.26.8 into 100.66.26.84's rows.
    //
    // THE COLUMN IS `client_ip`; `ip` is only its name in the RESPONSE JSON.
    // The first cut of this filter wrote `ip = ?` and every call 500'd with
    // `no such column: ip`, while its test passed: the test scraped the source
    // for the clause STRING, which was present and wrong. A filter's column
    // name cannot be checked against the handler, only against the schema.
    if let Some(ip) = q.get("ip").filter(|s| !s.is_empty()) {
        clauses.push("client_ip = ?".into());
        params.push(ip.clone().into());
    }
    if let Some(ts) = q.get("since").and_then(|v| v.parse::<f64>().ok()) {
        clauses.push("ts > ?".into());
        params.push(ts.into());
    }
    // UPPER bound, so the window is PAGEABLE (AF-230). `since` alone plus
    // `ORDER BY ts DESC LIMIT <=2000` means every call returns the same newest
    // N rows and there is no way to walk backward — so a caller asking about a
    // 24h window silently gets whatever slice 2000 rows happens to cover. On
    // 2026-08-26 that was 2,000 of 123,645 rows: 0.48 HOURS of the 24 the daily
    // sweep's step 5 believed it was judging, taken from one end.
    //
    // That step decides whether any worker is doing mutating work with no board
    // trace — an accusation the contract itself calls "the expensive kind" — and
    // it was reaching that verdict from 1.6% of its window. The endpoint's own
    // doc comment lists the params added FOR this sweep and this is the one that
    // was missing, which is why the contract carries a workaround telling the
    // reader to state the blind spot, or to go read the store directly. Routing
    // a caller off the sanctioned instrument onto raw SQL is the ethos rule 6
    // shape; giving the instrument the bound removes the need.
    if let Some(ts) = q.get("until").and_then(|v| v.parse::<f64>().ok()) {
        clauses.push("ts <= ?".into());
        params.push(ts.into());
    }
    if let Some(ms) = q.get("min_status").and_then(|v| v.parse::<i64>().ok()) {
        clauses.push("status >= ?".into());
        params.push(ms.into());
    }
    // `max_status`, the other half of a status BAND (AF-402).
    //
    // The sweep contract's step 4 says "keep status 401/403", and a reader who
    // expresses that as `min_status=403&max_status=403` got a SUPERSET with no
    // signal: on 2026-09-02 that returned 1448 rows, identical to `min_status=401`
    // alone, and `max_status=403` by itself returned 82,639 of 82,640. An ignored
    // filter is worse than an absent one, because the response looks like an
    // answer. It cost this sweep a session breakdown of "403 rows" that was
    // actually every error in the window, caught only because the count happened
    // to equal a number seen a step earlier.
    //
    // Unknown params are silently dropped by design here, which is right for
    // forward compatibility and is exactly what made this invisible. The fix is to
    // make the param real rather than to start rejecting unknown ones.
    if let Some(ms) = q.get("max_status").and_then(|v| v.parse::<i64>().ok()) {
        clauses.push("status <= ?".into());
        params.push(ms.into());
    }
    if let Some(a) = q.get("answered_by").filter(|s| !s.is_empty()) {
        clauses.push("answered_by = ?".into());
        params.push(a.clone().into());
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };

    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    // THE COUNT IS BOUNDED IN TIME, NOT IN ROWS (AF-1044). `total_matched` is
    // the exact pre-LIMIT count the log sweep reads for volume, so a row cap
    // would change its meaning. But it scans every matching row in the window
    // (1.58M in 24h on 2026-10-30), and under load one `?session=` read took
    // 154s on a pooled read connection while /health went 503 with the store
    // "hung". Past the budget the count is interrupted and says so: `null`
    // with the reason, never a number that is not the count.
    let budget = count_budget();
    let total: Option<i64> = match count_within(
        &conn,
        &format!("SELECT COUNT(*) FROM _amux_request_log{where_sql}"),
        &params,
        budget,
    ) {
        Ok(n) => n,
        Err(e) => return internal(e),
    };
    if total.is_none() {
        tracing::warn!(
            verdict = "logs_count_budget_exceeded",
            budget_ms = budget.as_millis() as u64,
            filter = %where_sql,
            "[/api/logs AF-1044] total_matched not counted: the count ran past its budget \
             and was interrupted so it could not hold a read connection. The page below is \
             still served. Narrow `since`, or read volume from /api/logs/stats."
        );
    }
    let sql = format!(
        "SELECT ts, method, path, family, status, latency_ms, client_ip, user_agent, \
                amux_session, worker, req_bytes, resp_bytes, answered_by, error_body, req_meta, client \
         FROM _amux_request_log{where_sql} ORDER BY ts DESC LIMIT {limit}"
    );
    let events: Vec<Value> = match (|| -> rusqlite::Result<Vec<Value>> {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), row_to_event)?;
        rows.collect()
    })() {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    // SAY THAT THIS IS A SLICE (AF-230, the second half). `until` lets a
    // caller page the window; these fields are what tell them they NEED to.
    // The 2026-08-26 sweep read 2,000 of 123,645 rows and reported on "the
    // 24h window" — `total_matched` was right there and disagreed, but
    // nothing in the body said "you are holding 0.48 hours", so the mismatch
    // had to be noticed rather than read. `analyze` and `stats` already
    // publish `scan_truncated`/`actual_window_h` for exactly this reason;
    // this is the same admission on the endpoint that lacked it, so the next
    // capped read announces itself in the payload the caller already opens
    // instead of being inferred by whoever happens to compare two numbers.
    // An uncounted window is truncated whenever the page is full: the rows may go on.
    let truncated = events.len() as i64 == limit && total.is_none_or(|t| t > events.len() as i64);
    let span_h = match (events.first(), events.last()) {
        (Some(a), Some(b)) => {
            let (hi, lo) = (
                a["ts"].as_f64().unwrap_or(0.0),
                b["ts"].as_f64().unwrap_or(0.0),
            );
            ((hi - lo) / 3600.0 * 100.0).round() / 100.0
        }
        _ => 0.0,
    };
    // AF-320: `count: 0` is ambiguous on its own — no matching events, or a
    // window nobody read. n_considered is the matched population, which is the
    // number that disambiguates it.
    // WHAT YOU SENT THAT DID NOTHING (AF-521). Always present, empty when the
    // query was fully consumed, so it answers "did my filter run" in the same
    // payload as the rows — ethos rule 4's "a count beside a zero", applied to a
    // filter instead of a measurement.
    //
    // In the BODY, not a response header. /api/board's fix for the same class
    // put its disclosure in a header, and ~/.claude/CLAUDE.md already records
    // what that costs: the reader pipes curl into python and never sees one.
    let ignored_params = ignored_log_params(q.keys());
    if !ignored_params.is_empty() {
        tracing::warn!(
            ignored = ?ignored_params,
            recognised = ?RECOGNISED_LOG_PARAMS,
            total_matched = ?total,
            "[/api/logs AF-521] query param(s) DROPPED — the rows returned are a \
             SUPERSET of what was asked for, not an answer to it. Filter on a \
             recognised key, or read `ignored_params` in the body."
        );
    }
    let body = json!({
        "events": events,
        "count": events.len(),
        "total_matched": total,
        // Present only when the count was cut off (AF-1044), saying why it is null.
        "total_matched_unmeasured": total.is_none().then(|| format!(
            "the count ran past its {}ms budget and was interrupted (AMUX_LOGS_COUNT_BUDGET_MS); \
             this is not zero. Narrow `since`, or read volume from /api/logs/stats.",
            budget.as_millis()
        )),
        "ignored_params": ignored_params,
        // True = you are holding the newest `limit` rows, NOT the window you
        // asked for. Page backward with `until=<oldest ts you got>`.
        "truncated": truncated,
        // The span the returned rows ACTUALLY cover, so a window claim can be
        // checked against the page rather than assumed from `since`.
        "page_span_h": span_h,
        "note": if truncated {
            "TRUNCATED: these are the newest rows, not the whole window. \
             Page backward with `until=<the oldest ts in this page>`, or read \
             `total_matched` for volume. Do not describe this page as the window."
        } else { "" },
    });
    // An interrupted count does not know its population, so it says so rather
    // than offering the page size as n_considered (land review F1, AF-1044).
    Json(match total {
        Some(t) => crate::api::measured::measured(body, t.max(0) as usize),
        None => crate::api::measured::measured_unknown_population(
            body,
            "the count ran past its budget and was interrupted (total_matched_unmeasured)",
        ),
    })
    .into_response()
}

/// How long `/api/logs` may spend counting `total_matched` (AF-1044).
fn count_budget() -> std::time::Duration {
    std::time::Duration::from_millis(
        std::env::var("AMUX_LOGS_COUNT_BUDGET_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5_000),
    )
}

/// Run a single-value COUNT, interrupting it past `budget`. `Ok(None)` means it
/// was interrupted; any other error is returned as is.
///
/// The timer is JOINED before this returns, so it can fire only during the
/// count or while the connection runs nothing (where an interrupt is a no-op).
/// A detached timer would outlive the count and abort the page query that
/// follows on the same pooled connection.
pub(crate) fn count_within(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &[rusqlite::types::Value],
    budget: std::time::Duration,
) -> rusqlite::Result<Option<i64>> {
    use std::sync::mpsc;
    let (done, wait) = mpsc::channel::<()>();
    let handle = conn.get_interrupt_handle();
    let timer = std::thread::spawn(move || {
        if let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(budget) {
            handle.interrupt();
        }
    });
    let got = conn.query_row(sql, rusqlite::params_from_iter(params.iter()), |r| r.get(0));
    let _ = done.send(());
    let _ = timer.join();
    match got {
        Ok(n) => Ok(Some(n)),
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::OperationInterrupted => Ok(None),
        Err(e) => Err(e),
    }
}

/// One DB row -> one Python-ring-shaped event (+ additive fields).
fn row_to_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let ts: f64 = r.get(0)?;
    let method: String = r.get(1)?;
    let path: String = r.get(2)?;
    let family: String = r.get(3)?;
    let status: i64 = r.get(4)?;
    let latency_ms: f64 = r.get(5)?;
    let client_ip: Option<String> = r.get(6)?;
    let user_agent: Option<String> = r.get(7)?;
    let amux_session: Option<String> = r.get(8)?;
    let worker: Option<String> = r.get(9)?;
    let req_bytes: Option<i64> = r.get(10)?;
    let resp_bytes: Option<i64> = r.get(11)?;
    let answered_by: String = r.get(12)?;
    let error_body: Option<String> = r.get(13)?;
    let req_meta: Option<String> = r.get::<_, Option<String>>(14)?.map(|m| redact_secrets(&m).into_owned());
    let client: Option<String> = r.get(15)?;
    let session = worker
        .clone()
        .or_else(|| amux_session.clone())
        .unwrap_or_default();
    let level = if status >= 500 {
        "error"
    } else if status >= 400 {
        "warn"
    } else {
        "info"
    };
    Ok(json!({
        // Python ring-event keys, verbatim (amux-server.py:3809):
        "ts": ts,
        "type": "http",
        "action": method.to_lowercase(),
        "target": path,
        "session": session,
        "detail": "",
        "status": status,
        "ip": client_ip.clone().unwrap_or_default(),
        "actor": amux_session.clone().unwrap_or_default(),
        "req": req_meta.clone().unwrap_or_default(),
        "resp": error_body.clone().unwrap_or_default(),
        "method": method,
        "ms": latency_ms.round() as i64,
        // Additive (rust request log; the sweep's discriminators):
        //
        // DERIVED from the family, not hardcoded "http" (owner, 2026-08-10:
        // "these tabs in the logs dont work"). The Logs view offers
        // All/Board/Workers/Memory/Files/HTTP, but every row claimed "http", so
        // five of the six tabs matched ZERO events — the filter worked, the data
        // could never satisfy it. The family is already on this row, so the
        // answer was present and being overwritten with a constant.
        "category": category_of(&family),
        "level": level,
        "latency_ms": latency_ms,
        "family": family,
        "worker": worker,
        "amux_session": amux_session,
        "answered_by": answered_by,
        "req_bytes": req_bytes,
        "resp_bytes": resp_bytes,
        "user_agent": user_agent,
        "client": client,
        "source": "request_log",
    }))
}

/// GET /api/logs/raw — Python's shape (`{"lines": [...], "total": N}`,
/// param `lines`; SPA sends `lines=300`, app.js:16549). Python tails its
/// server.log; this origin's equivalents are BOTH the tracing tail
/// (`~/.amux/logs/server-rs.log`) and the request log formatted in Python's
/// own slog line format, merged by timestamp. The additive parallel
/// `sources` array names where each line came from (`server_log` /
/// `request_log`) without perturbing the lines the SPA renders.
async fn get_logs_raw(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let lines_n = q
        .get("lines")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 5000);
    let log_path = super::settings::amux_home()
        .join("logs")
        .join("server-rs.log");
    match raw_payload(&log_path, lines_n, &state) {
        Ok(v) => {
            // n_considered is the whole tailable population (log file lines +
            // request-log rows), not the page returned — `lines: []` with a
            // large population is a filter result, with a zero it is an empty
            // log, and the page length cannot tell them apart (AF-320).
            let n = v.get("total").and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
            Json(crate::api::measured::measured(v, n)).into_response()
        }
        // A 500 here used to answer with no `lines` key at all, which any
        // tolerant reader renders as "no log lines". Keep the status, and say
        // in the body that nothing was read.
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(crate::api::measured::unmeasured(
                json!({ "lines": [], "total": 0, "error": e.to_string() }),
                "the log tail could not be built, so no line was read",
            )),
        )
            .into_response(),
    }
}

fn raw_payload(log_path: &Path, lines_n: usize, state: &AppState) -> anyhow::Result<Value> {
    // Tracing tail. Missing file = empty, not an error (Python parity:
    // FileNotFoundError answers {"lines": [], "total": 0}).
    let text = std::fs::read_to_string(log_path).unwrap_or_default();
    let file_total = text.lines().count();
    let mut merged: Vec<(f64, String, &'static str)> = Vec::new();
    let mut last_ts = 0.0f64;
    for line in text
        .lines()
        .rev()
        .take(lines_n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        // tracing fmt lines start with an RFC3339 timestamp; continuation
        // lines (panics, multi-line fields) inherit the previous line's ts.
        if let Some(ts) = line
            .split_whitespace()
            .next()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        {
            last_ts = ts.timestamp() as f64 + f64::from(ts.timestamp_subsec_millis()) / 1000.0;
        }
        merged.push((last_ts, line.to_string(), "server_log"));
    }

    let conn = state.store.read()?;
    let reqlog_total: i64 =
        conn.query_row("SELECT COUNT(*) FROM _amux_request_log", [], |r| r.get(0))?;
    let mut stmt = conn.prepare(
        "SELECT ts, method, path, status, latency_ms, client_ip, amux_session, worker, answered_by \
         FROM _amux_request_log ORDER BY ts DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map([lines_n as i64], |r| {
        let ts: f64 = r.get(0)?;
        let method: String = r.get(1)?;
        let path: String = r.get(2)?;
        let status: i64 = r.get(3)?;
        let latency_ms: f64 = r.get(4)?;
        let ip: Option<String> = r.get(5)?;
        let session: Option<String> = r.get(6)?;
        let worker: Option<String> = r.get(7)?;
        let answered_by: String = r.get(8)?;
        Ok((
            ts,
            method,
            path,
            status,
            latency_ms,
            ip,
            session,
            worker,
            answered_by,
        ))
    })?;
    for row in rows {
        let (ts, method, path, status, latency_ms, ip, session, worker, answered_by) = row?;
        // Python's slog line format ("%Y-%m-%d %H:%M:%S [ip] METHOD path
        // status Nms"), so the SPA's raw-log styling treats both sources the
        // same; attribution fields append only when present.
        let when = chrono::Local
            .timestamp_opt(ts as i64, 0)
            .single()
            .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| format!("{ts:.0}"));
        let mut line = format!(
            "{when} [{}] {method} {path} {status} {:.0}ms",
            ip.unwrap_or_default(),
            latency_ms
        );
        if let Some(s) = session.filter(|s| !s.is_empty()) {
            line.push_str(&format!(" session={s}"));
        }
        if let Some(w) = worker.filter(|w| !w.is_empty()) {
            line.push_str(&format!(" worker={w}"));
        }
        if answered_by != "native" {
            line.push_str(&format!(" via={answered_by}"));
        }
        merged.push((ts, line, "request_log"));
    }

    merged.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let tail: Vec<_> = merged
        .into_iter()
        .rev()
        .take(lines_n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Ok(json!({
        "lines": tail.iter().map(|(_, l, _)| l.clone()).collect::<Vec<_>>(),
        "total": file_total as i64 + reqlog_total,
        "sources": tail.iter().map(|(_, _, s)| *s).collect::<Vec<_>>(),
    }))
}

use super::internal;

// ---------------------------------------------------------------------------
// ROUTE_TABLE — the routing truth (AMUX-2610)
// ---------------------------------------------------------------------------
//
// Why a hand-maintained table: axum's Router cannot enumerate its routes, and
// the alternative — a model grepping mod.rs + every module's routes() to
// answer "is PATCH routed at /api/board/statuses/{sid}?" — is exactly the
// expensive token spend AMUX-2610 exists to delete (ethos rule 2: model calls
// for judgment, computation for everything computable). The table is kept
// honest BOTH directions by tests/route_table.rs, which walks every entry
// against the real `api::router()` composition:
//   - a claimed path that is not routed fails (OPTIONS answers the SPA
//     catch-all's signature instead of the route's method router);
//   - a claimed method set that disagrees with what axum actually mounts
//     fails (the 405 `Allow` header is compared as a SET, so both an
//     over-claimed and an under-claimed method are caught), and a negative
//     twin — a method NOT listed — is fired and must 405.
//
// What is deliberately NOT a row:
//   - module-internal catch-alls whose only job is answering a JSON 404
//     (`/api/fs/{*rest}`, `/api/browser/{*rest}`, `/api/dictation/{*rest}`,
//     `/api/scope/{*rest}`, `/api/tags/{*rest}`, `/api/file/{*rest}`) — they
//     are "no such route" answerers, not capabilities;
//   - the SPA shell (`GET /` + GET-only `/{*path}`). Its GET-only-ness is
//     load-bearing for verdicts below: ANY non-GET to an unrouted path
//     answers 405 (with `Allow: GET`) from the catch-all, which reads like
//     "path exists, wrong method" and is really "no such path" — the exact
//     misdiagnosis /api/logs/analyze exists to prevent.
//
// `methods: &["*"]` = axum `any()` — the route accepts every method.

/// One routed path pattern (axum `{param}` / `{*rest}` syntax) + its methods.
pub struct RouteEntry {
    pub path: &'static str,
    pub methods: &'static [&'static str],
}

const ANY: &[&str] = &["*"];

/// Every route the composed router mounts (mod.rs + each module's routes()),
/// public and protected alike. Ordering is by mount site for diffability;
/// matching specificity is computed, not positional.
pub const ROUTE_TABLE: &[RouteEntry] = &[
    RouteEntry {
        path: "/api/connection/security",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/connection/session",
        methods: &["POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/connection/sessions",
        methods: &["GET", "DELETE"],
    },
    RouteEntry {
        path: "/api/connection/sessions/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/desktop/handoff",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/connection/certificate",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/brex/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/brex/card",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/brex/webhook",
        methods: &["POST"],
    },
    // -- public (outside require_bearer)
    RouteEntry {
        path: "/health",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/health",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/sign",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/sign/",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/sign/a/{file}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/sign/api/open",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/sign/api/code",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/sign/api/verify",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/sign/api/submit",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/sign/api/decline",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/sign/api/check",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/sign/api/document",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/{slug}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/m/{key}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/poll/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/a/{file}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/api/home",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/api/type/{slug}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/api/times/{slug}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/api/book/{slug}",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/book/api/m/{key}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/pub/book/api/m/{key}/cancel",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/book/api/m/{key}/move",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/book/api/poll/{id}",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/pub/t/a.js",
        methods: &["GET"],
    },
    // These answer a browser's OPTIONS preflight themselves, so the walk cannot read a
    // method list off them (tests/route_table.rs): POST and OPTIONS.
    RouteEntry {
        path: "/pub/t/e/",
        methods: &["*"],
    },
    RouteEntry {
        path: "/pub/t/i/v0/e/",
        methods: &["*"],
    },
    RouteEntry {
        path: "/pub/t/capture/",
        methods: &["*"],
    },
    RouteEntry {
        path: "/pub/t/batch/",
        methods: &["*"],
    },
    RouteEntry {
        path: "/pub/t/flags/",
        methods: &["*"],
    },
    RouteEntry {
        path: "/pub/t/decide/",
        methods: &["*"],
    },
    RouteEntry {
        path: "/api/bookings",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/bookings/settings",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/bookings/types",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/bookings/types/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/bookings/types/{id}/link",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/bookings/schedules",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/bookings/schedules/{id}",
        methods: &["PUT", "DELETE"],
    },
    RouteEntry {
        path: "/api/bookings/meetings",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/bookings/meetings/{id}/cancel",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/bookings/meetings/{id}/calendar",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/bookings/polls",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/bookings/polls/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/analytics",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/analytics/{p}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/meta",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/query",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/web",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/events",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/people",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/people/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/saved",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/saved/{id}",
        methods: &["PUT", "DELETE"],
    },
    RouteEntry {
        path: "/api/analytics/sites",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/analytics/release",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/verify",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/analytics/{p}/sql",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pub/{id}",
        methods: &["*"],
    },
    RouteEntry {
        path: "/pub/{id}/",
        methods: &["*"],
    },
    RouteEntry {
        path: "/pub/{id}/{*rest}",
        methods: &["*"],
    },
    RouteEntry {
        path: "/api/_clear_sw",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/manifest.json",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/calendar.ics",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/tmux",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/scan",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/sse",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board-groom/staleness",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board-groom/{lane}",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/debug/send-profile",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/downtime",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/logs",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/context-health",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/boundary",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/legacy-port",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/routes",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/duplicate-deliveries",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/needsyou-digest",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/system-jobs",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/system-jobs/{id}/run",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/health/invariants",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/invariants",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/ops",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ops",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ops/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ops/{id}/{action}",
        methods: &["POST"],
    },
    // AMUX-4682: deterministic stale/unverifiable dependency-citation scan.
    RouteEntry {
        path: "/api/debug/dependency-audit",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/gmail/callback",
        methods: &["GET"],
    },
    // AF-540 approval fate. Mounted at email.rs:71 and unlisted until AMUX-4668.
    RouteEntry {
        path: "/api/email/approval/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/invite/{token}",
        methods: &["GET", "POST"],
    },
    // -- core state
    RouteEntry {
        path: "/api/interactions/recent",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/interactions/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/interactions/{id}/effects",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/interactions/{id}/why",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/interactions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/state/summary",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/sync",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/events",
        methods: &["GET"],
    },
    // -- board
    RouteEntry {
        path: "/api/board",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/board-lifecycle",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/export",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/statuses",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/board/statuses/reorder",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/board/statuses/{sid}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/board/session-gates",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/board/nudges",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/board/changes",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/derived",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/clear-done",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/board/lease-next",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/board/overlap",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/board/overlap/deployment-permit",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/overlap/{coordination_id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    // The workflow-engine landing (board.rs:80-83) mounted these four and did
    // not add them here, which is what reddened `rust`. Methods read off the
    // router, not guessed: capsule/verifications are GET, artifacts is
    // GET+POST, artifacts/{aid} is PATCH+DELETE.
    RouteEntry {
        path: "/api/board/{id}/capsule",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/{id}/verifications",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/{id}/artifacts",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/board/{id}/artifacts/{aid}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/board/{id}/archive",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/board/{id}/restore",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/board/{id}/undelete",
        methods: &["POST"],
    },
    // -- workers (+dead-letters merge)
    RouteEntry {
        path: "/api/workers",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/workers/{id}/start",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/stop",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/pause",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/resume",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/peek",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/workers/{id}/send",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/duplicate",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/wake",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/reset",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/clear",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/resize",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/keys",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/report",
        methods: &["POST"],
    },
    // `*`, not GET/POST/DELETE: the route is mounted with `any`, so the router
    // advertises no Allow set and the table must say what the ROUTER accepts,
    // not what the verb happens to implement. Mounting the three explicitly
    // would 405 a PATCH the catch-all currently passes through to steer_mutate,
    // which forks the promoted spelling's behaviour from the legacy one.
    RouteEntry {
        path: "/api/workers/{id}/steer",
        methods: &["*"],
    },
    RouteEntry {
        path: "/api/workers/{id}/config",
        methods: &["PATCH"],
    },
    RouteEntry {
        path: "/api/workers/{id}/share",
        methods: &["*"],
    },
    RouteEntry {
        path: "/api/workers/{id}/instructions",
        methods: &["*"],
    },
    RouteEntry {
        path: "/api/workers/{id}/memory",
        methods: &["*"],
    },
    // The checkout sub-resource (AF-291). Listed per sub-verb on purpose: a
    // wildcard would make the table unable to say which parts exist, which is
    // the defect AF-204 retires the catch-all for.
    RouteEntry {
        path: "/api/workers/{id}/git",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/git/commits",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/workers/{id}/git/commit-detail",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/workers/{id}/git/diff",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/workers/{id}/git/dirty",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/workers/{id}/git/push",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/git/commit-report",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{id}/git/tracked-files",
        methods: &["*"],
    },
    RouteEntry {
        path: "/api/workers/{id}/git/commit-guard",
        methods: &["*"],
    },
    RouteEntry {
        path: "/api/workers/{id}/dead-letters",
        methods: &["GET"],
    },
    // -- memories / messages / schedules / verify / prefs / criteria
    RouteEntry {
        path: "/api/memories",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/memories/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/messages/accountability",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/schedules",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/schedules/runs",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/schedules/audit",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/schedules/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/schedules/{id}/run",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/schedules/shell",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/schedules/{id}/output",
        methods: &["GET"],
    },
    // AMUX-5237: named clearance signals.
    RouteEntry {
        path: "/api/signals",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/signals/{name}",
        methods: &["GET", "POST"],
    },
    // Event subscriptions (api/signals.rs `subscription_routes`, migration 0130).
    RouteEntry {
        path: "/api/subscriptions",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/subscriptions/emit",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/subscriptions/fires",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/subscriptions/catalog",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/subscriptions/events",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/subscriptions/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/verify/{id}",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/pipelines",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/pipelines/budgets",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/pipelines/search",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/pipelines/priority",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/network",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/network/traffic",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/network/check",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/network/checks/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/network/devices/{id}",
        methods: &["PATCH"],
    },
    RouteEntry {
        path: "/api/network/findings/{id}",
        methods: &["PATCH"],
    },
    RouteEntry {
        path: "/api/security",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/boxes",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/boxes/{id}/verify",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/boxes/{id}/exec",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/boxes/{id}/down",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/boxes/quote",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/boxes/{id}/ui",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/boxes/{id}/ui/release",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/policy",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/policy/evaluate",
        methods: &["POST"],
    },
    // -- the policy use cases, for the saved policy (GET) or a draft (POST)
    RouteEntry {
        path: "/api/policy/use-cases",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/policy/approvals",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/policy/receipts",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/harness/checkpoints/{id}",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/harness/handoffs/{id}",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/harness/budgets/{id}",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/harness/sensors",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/harness/sensors/{task_type}",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/harness/guides",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/harness/compile",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/harness/ratchet",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/harness/traces/{turn_id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/harness/work-metrics",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/harness/adaptive-wip",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/harness/goals",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/harness/goals/{id}",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/harness/goals/{id}/nodes",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/harness/planning-nodes/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/harness/planning-nodes/{id}/plan",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/harness/reconciliations",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/harness/reconciliations/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/harness/reconciliations/{id}/promote",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/harness/health",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/clipboard",
        methods: &["GET", "DELETE"],
    },
    RouteEntry {
        path: "/api/clipboard/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/clipboard/{id}/copy",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/clipboard/{id}/pin",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/prefs",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/criteria/{id}",
        methods: &["GET", "PUT"],
    },
    // -- metrics / usage / alerts / stats
    RouteEntry {
        path: "/api/metrics",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/host",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/host/action",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/metrics/host/history",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/host/pressure",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/workers",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/workers/live",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/workers/priority",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/telemetry",
        methods: &["GET"],
    },
    // Worker boundaries (boundaries.toml) and resource awareness.
    RouteEntry {
        path: "/api/boundaries",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/resources",
        methods: &["GET"],
    },
    // Agent trace archive (370787b2), pinned launchers and the credential vault.
    RouteEntry {
        path: "/api/traces",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/traces/file",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/palette",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/palette/history",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/palette/visit",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/palette/history/import",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/file-pins",
        methods: &["GET", "POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/pinned",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/pinned/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/pinned/{id}/launch",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/vault",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/vault/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/vault/{id}/fill",
        methods: &["POST"],
    },
    RouteEntry { path: "/api/vault/order-holds", methods: &["GET"] },
    RouteEntry { path: "/api/vault/order-holds/{id}", methods: &["DELETE"] },
    RouteEntry {
        path: "/api/vault/secrets",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/vault/secrets/import",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/vault/secrets/audit",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/vault/secrets/{id}",
        methods: &["PUT", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/vault/secrets/{id}/reveal",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/vault/secrets/{id}/access",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/chat-delegate",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/chat-delegate/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/chats",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/chats/warm",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/chats/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/chats/{id}/push",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/chatgpt-app",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/chatgpt-app/requests/{id}/approve",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/chatgpt-app/requests/{id}/deny",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/chatgpt-app/grants/{id}/revoke",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/mcp",
        methods: &["GET", "POST", "DELETE"],
    },
    RouteEntry {
        path: "/oauth/register",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/oauth/authorize",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/oauth/authorize/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/oauth/token",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/.well-known/oauth-protected-resource",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/.well-known/oauth-protected-resource/mcp",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/.well-known/oauth-authorization-server",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/.well-known/openid-configuration",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/fleet",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/host/series",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/host/moment",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/metrics/replay",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/reclaim/scan",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/reclaim/scan/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/reclaim/scan/{id}/cancel",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/reclaim/tree/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/reclaim/growth/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/reclaim/folder",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/reclaim/quarantine",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/reclaim/quarantine/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/reclaim/quarantine/{id}/restore",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/reclaim/snapshots",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/reclaim/skipped",
        methods: &["GET", "DELETE"],
    },
    RouteEntry {
        path: "/api/tiering",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/tiering/config",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/tiering/folders",
        methods: &["POST", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/tiering/move",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/tiering/run",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/usage",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/velocity",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/velocity/optimize",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/velocity/{worker}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/velocity/{worker}/projection",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/usage/attribution",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/usage/report.md",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/usage/profiles",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/usage/accounts",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/usage/outside",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/usage/accounts/pin",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/usage/accounts/readings",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/alert/config",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/alert/owner",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/stats/daily",
        methods: &["GET"],
    },
    // -- branding
    RouteEntry {
        path: "/api/branding",
        methods: &["GET", "POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/branding/asset/{fname}",
        methods: &["GET"],
    },
    // -- email / calendar events
    RouteEntry {
        path: "/api/email/send",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/email/reply",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/email/inbox",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/message/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/message/{id}/attachments/{attachment_id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/search",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/attachment",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/log",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/approve/{id}",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/email/reject/{id}",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/email/approvals",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/approvals/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/approvals/{id}/edit",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/email/approvals/{id}/withdraw",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/email/approvals/{id}/attachments/{index}",
        methods: &["GET"],
    },
    // AMUX-3998: email_intel's routes, merged into email::routes() so they
    // share its EmailCtx -- AMUX-93 found these were mounted and working
    // (a direct POST to /themes/refresh reached the real handler, HTTP 502
    // from a downstream model-call failure, not a 404) but never added
    // here, so route.callers_have_routes filed a false "no route matches"
    // against this static table rather than the live router.
    RouteEntry {
        path: "/api/email/themes",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/themes/refresh",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/email/ranked",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/email/annotate",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/cal-events",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/cal-events/upcoming",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/cal-events/{id}",
        methods: &["PATCH", "DELETE"],
    },
    // Google Calendar (api/gcal.rs): live read, create, edit, answer, move and delete against
    // the connected Google grants. Distinct from /api/cal-events above.
    RouteEntry {
        path: "/api/gcal/accounts",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/gcal/events",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/gcal/events/{account}/{calendar}/{event}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/gcal/events/{account}/{calendar}/{event}/rsvp",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/gcal/events/{account}/{calendar}/{event}/move",
        methods: &["POST"],
    },
    // -- sessions (legacy list + native per-name verbs) / identity / scope
    RouteEntry {
        path: "/api/sessions",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/sessions-git",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/worker-worktrees",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/worktrees",
        methods: &["GET"],
    },
    // The git hooks' endpoint. Listed here because "is it routed?" was the
    // question nobody could answer for the whole cutover: the hook's
    // `except: return 0` hid the 405, so the only visible symptom was silence.
    RouteEntry {
        path: "/api/git/staged-guard",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/git/observed-edits",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/git/guard-outcome",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/debug/guard-outcomes",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/sessions/{name}",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/sessions/{name}/{*verb}",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/idle-workers",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/idle-workers/stop",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/identity",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/offline-origin",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/page-links",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/page-links/{id}",
        methods: &["DELETE", "PATCH"],
    },
    RouteEntry {
        path: "/api/page-links/{id}/approve",
        methods: &["POST"],
    },
    RouteEntry { path: "/pub/t/s/", methods: &["*"] },
    RouteEntry { path: "/pub/t/r.js", methods: &["GET"] },
    RouteEntry { path: "/pub/t/c", methods: &["GET"] },
    RouteEntry { path: "/api/analytics/links", methods: &["POST"] },
    RouteEntry { path: "/api/analytics/{p}/attribution", methods: &["POST"] },
    RouteEntry { path: "/api/analytics/{p}/reach", methods: &["POST"] },
    RouteEntry { path: "/api/analytics/{p}/errors", methods: &["POST", "PUT"] },
    RouteEntry { path: "/api/analytics/{p}/vitals", methods: &["POST"] },
    RouteEntry { path: "/api/analytics/{p}/survey/{id}", methods: &["POST"] },
    RouteEntry { path: "/api/analytics/{p}/cohort", methods: &["POST"] },
    RouteEntry { path: "/api/analytics/{p}/replays", methods: &["GET"] },
    RouteEntry { path: "/api/analytics/{p}/replays/{session}", methods: &["GET"] },
    RouteEntry { path: "/api/analytics/{p}/heatmap", methods: &["POST"] },
    RouteEntry { path: "/api/analytics/{p}/experiment", methods: &["POST"] },
    RouteEntry { path: "/api/domains", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/domains/connection", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/domains/{host}", methods: &["POST", "DELETE"] },
    RouteEntry { path: "/api/page-links/{id}/domains", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/page-links/{id}/domains/{host}", methods: &["POST", "DELETE"] },
    RouteEntry { path: "/app-signin/{id}", methods: &["GET"] },
    RouteEntry {
        path: "/api/page-links/{id}/api",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/page-links/{id}/app-token",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/page-links/{id}/open",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/page-links/site-view",
        methods: &["POST"],
    },
    // People's pictures (avatars.rs).
    RouteEntry {
        path: "/api/avatars",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/avatars/{email}",
        methods: &["GET", "PUT", "DELETE"],
    },
    // What each person has open right now (whereabouts.rs).
    RouteEntry {
        path: "/api/presence/where",
        methods: &["GET", "POST"],
    },
    // Copied file and worker links build on this (deep_links.rs).
    RouteEntry {
        path: "/api/deep-link",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/scope",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/audit",
        methods: &["GET"],
    },
    // -- compliance (governance PR 21)
    RouteEntry {
        path: "/api/compliance/access-review",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/compliance/timeline",
        methods: &["GET"],
    },
    // -- browser
    RouteEntry {
        path: "/api/browser/routing/config",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/browser/routing/request",
        methods: &["POST"],
    },
    RouteEntry { path: "/api/browser/routing/batch", methods: &["POST"] },
    RouteEntry { path: "/api/browser/routing/wait-sign-in", methods: &["POST"] },
    RouteEntry { path: "/api/browser/login-where", methods: &["GET"] },
    RouteEntry { path: "/api/browser/login-check", methods: &["POST"] },
    RouteEntry { path: "/api/browser/sync-site", methods: &["POST"] },
    RouteEntry {
        path: "/api/browser/start",
        methods: &["POST"],
    },
    // The simulator is nested inside browser::routes(), one composition level
    // below api/mod.rs. Keep its real verbs visible to request-log verdicts
    // and route.callers_have_routes, just like the desktop browser verbs.
    RouteEntry {
        path: "/api/browser/ios/targets",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/ios/start",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/ios/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/ios/stop",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/ios/state",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/ios/screenshot",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/ios/screenshot/file",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/ios/action",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/ios/inspect",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/ios/inspect/clear",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/stop",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/identify",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/profiles",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/profiles/{name}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/browser/profile-for",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/profile/meta",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/sync-logins",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/complete-order",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/profile-access",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/profile/create",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/profile/{name}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/browser/navigate",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/screenshot",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/trace",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/screenshot/file",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/state",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/action",
        methods: &["POST"],
    },
    // Verb aliases for /action, and the profile list (4b084e95, AMUX-5490).
    RouteEntry {
        path: "/api/browser/profile/list",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/eval",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/click",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/type",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/key",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/scroll",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/wait",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/extract",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/back",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/resize",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/keepalive",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/control",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/browser/live",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/hold",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/inspect",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/inspect/clear",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/search",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/sessions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/history",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/pw-profiles",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/save-profile",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/agent",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/profile/combine",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/import/discover",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/import",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/watch",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/browser/watch/start",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/browser/watch/stop",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/start",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/computer/context",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/computer/screenshot",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/computer/click",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/double_click",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/move",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/type",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/key",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/scroll",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/open",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/stop",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/mac/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/computer/mac/tools",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/computer/mac/call",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/mac/activity",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/computer/mac/broker/next",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/computer/mac/broker/result",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/computer/mac/control",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/mac-permissions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/mac-permissions/request",
        methods: &["POST"],
    },
    // -- file viewer / files / fs
    RouteEntry {
        path: "/api/file",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/raw",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/raw-path/{*rest}",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/hls",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/xlsx",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/vtt",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/prepare",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/history",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/creator",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/preview-image",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/archive",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/sqlite",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/zip",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/file/transcode",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/library",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/files",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/files/download",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/files/upload",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/debug/legacy-routes",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/fs/mkdir",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/open",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/upload",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/rename",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/move",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/read",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/search",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/list",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/delete",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/versions",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/versions/content",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/versions/restore",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/doc",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/doc/edit",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/doc/edits",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/record-versions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/record-versions/restore",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/versions/pin",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/versions/stats",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/resolve",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/fs/opened",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/ls",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/autocomplete/dir",
        methods: ANY,
    },
    // -- uploads
    RouteEntry {
        path: "/api/upload/start",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/upload/{id}/chunk/{n}",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/upload/{id}/finish",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/uploads/{filename}",
        methods: &["GET"],
    },
    // -- groups / tags
    RouteEntry {
        path: "/api/groups",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/groups/{*rest}",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/tags",
        methods: ANY,
    },
    // -- tailnet join (api/tailnet_join.rs)
    RouteEntry {
        path: "/api/tailnet/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/tailnet/join",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/tailnet/leave",
        methods: &["POST"],
    },
    // -- journal / layout presets
    RouteEntry {
        path: "/api/journal",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/journal/tags",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/journal/config",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/journal/import",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/journal/media/{id}",
        methods: &["GET", "DELETE"],
    },
    RouteEntry {
        path: "/api/journal/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/journal/{id}/media",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/layout-presets",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/layout-presets/{name}",
        methods: &["DELETE"],
    },
    // -- Social posting (api/social.rs, AA-42)
    RouteEntry {
        path: "/api/social",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/social/posts",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/social/posts/track",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/social/posts/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/social/posts/{id}/metrics",
        methods: &["GET"],
    },
    // The posting queue (api/social_publish.rs).
    RouteEntry {
        path: "/api/social/queue",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/social/queue/{id}/cancel",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/social/queue/{id}/edit",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/social/queue/{id}/approve",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/social/queue/{id}/reject",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/social/queue/{id}/reschedule",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/social/queue/{id}/edit",
        methods: &["POST"],
    },
    // Posting slots and per-account analytics (api/social_slots.rs).
    RouteEntry {
        path: "/api/social/slots",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/social/slots/{platform}/{account}",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/social/analytics",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/social/{platform}/analytics",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/social/tokens",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/social/tokens/refresh",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/social/{platform}/{verb}",
        methods: &["POST"],
    },
    // -- New Worker / Connect modals (api/worker_create.rs, AMUX-2871)
    RouteEntry {
        path: "/api/templates",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/git-check",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/git-branches",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/worktree-profiles",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/suggest-branch",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/outcome/plan",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/intent/plan",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workspace/plan",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pipelines/runs",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/pipelines/runs/templates",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/pipelines/runs/{id}",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/pipelines/runs/{id}/events",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pipelines/runs/{id}/check",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pipelines/runs/{id}/decide",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pipelines/opportunities",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/pipelines/opportunities/start",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pipelines/opportunities/refresh",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pipelines/opportunities/settings",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/pipelines/opportunities/{id}/start",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pipelines/opportunities/{id}/dismiss",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pipelines/opportunities/{id}/restore",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/work",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/work/{name}",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/work/{name}/send",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/work/{name}/jobs",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/work/{name}/track",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/work/{name}/promote",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/work/{name}/export",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/intent/outcomes",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/intent/outcomes/{id}",
        methods: &["DELETE", "GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/intent/outcomes/{id}/change",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/intent/stats",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/intent/home",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/intent/helpers",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/intent/tidy",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/intent/reminders",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/intent/todos",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/tmux-sessions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/iterm2/sessions",
        methods: &["GET"],
    },
    // -- worker types + chat renderer (api/worker_exec.rs, ACW-1)
    RouteEntry {
        path: "/api/worker-types",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/sessions/{name}/chat",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/sessions/{name}/chat/stream",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/sessions/{name}/chat/interrupt",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/sessions/{name}/chat/warm",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/sessions/{name}/chat/terminal",
        methods: &["POST"],
    },
    // -- sidecars: named terminals beside a worker (api/sidecars.rs)
    RouteEntry { path: "/api/sessions/{name}/sidecars", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/sessions/{name}/sidecars/{id}", methods: &["PATCH", "DELETE"] },
    RouteEntry { path: "/api/sessions/{name}/sidecars/{id}/stop", methods: &["POST"] },
    RouteEntry { path: "/api/sessions/{name}/sidecars/{id}/start", methods: &["POST"] },
    RouteEntry { path: "/api/sessions/{name}/sidecars/{id}/peek", methods: &["GET"] },
    RouteEntry { path: "/api/sessions/{name}/sidecars/{id}/send", methods: &["POST"] },
    RouteEntry { path: "/api/sessions/{name}/sidecars/{id}/keys", methods: &["POST"] },
    // -- realtime rooms (api/rt.rs): WebSocket + SSE/POST fallback + debug
    RouteEntry { path: "/api/rt", methods: &["GET"] },
    RouteEntry { path: "/api/rt/events", methods: &["GET"] },
    RouteEntry { path: "/api/rt/send", methods: &["POST"] },
    RouteEntry { path: "/api/debug/rt", methods: &["GET"] },
    // -- composer typing presence (api/typing.rs, AC-474)
    RouteEntry {
        path: "/api/sessions/{name}/typing",
        methods: &["GET", "POST"],
    },
    // -- a worker's task-name changes, newest first (sessions_legacy::task_history)
    RouteEntry {
        path: "/api/sessions/{name}/task-history",
        methods: &["GET"],
    },
    // -- retired worker names and the worker each became (session_verbs::session_renames)
    RouteEntry {
        path: "/api/session-renames",
        methods: &["GET"],
    },
    // -- a worker's plan window and limit-killed agents (agent_limit_resume::worker_quota)
    RouteEntry {
        path: "/api/sessions/{name}/quota",
        methods: &["GET"],
    },
    // -- the files a worker created or edited, from its transcripts (worker_files::files_written)
    RouteEntry {
        path: "/api/sessions/{name}/files-written",
        methods: &["GET"],
    },
    // -- the documents one worker made: what it wrote plus its folder (artifacts::worker_artifacts)
    RouteEntry {
        path: "/api/sessions/{name}/artifacts",
        methods: &["GET"],
    },
    RouteEntry { path: "/api/sessions/{name}/monitoring", methods: &["GET"] },
    RouteEntry { path: "/api/sessions/{name}/monitoring/moment", methods: &["GET"] },
    // -- the documents every worker made, by deepest folder (artifacts::all_artifacts)
    RouteEntry { path: "/api/artifacts", methods: &["GET"] },
    // -- what one artifact address names (artifact_address::resolve)
    RouteEntry { path: "/api/artifacts/resolve", methods: &["GET"] },
    // -- every worker's tasks, oldest first (sessions_legacy::task_list, the Tasks tab)
    RouteEntry {
        path: "/api/task-history",
        methods: &["GET"],
    },
    // -- the task each worker was on at given times (sessions_legacy::task_at_batch)
    RouteEntry { path: "/api/task-history/at", methods: &["GET"] },
    // -- one task's commits, closed requests and handoff (sessions_legacy::task_links)
    RouteEntry { path: "/api/task-history/links", methods: &["GET"] },
    RouteEntry { path: "/api/task-history/requests", methods: &["GET"] },
    RouteEntry { path: "/api/requests", methods: &["GET"] },
    RouteEntry { path: "/api/requests/rollup", methods: &["GET"] },
    RouteEntry { path: "/api/requests/unreleased", methods: &["GET"] },
    RouteEntry { path: "/api/requests/{id}", methods: &["GET"] },
    // -- Converse tab: voice conversations with a worker (api/converse.rs)
    RouteEntry { path: "/api/converse/config", methods: &["GET"] },
    RouteEntry { path: "/api/converse/tools", methods: &["GET"] },
    RouteEntry { path: "/api/converse/sweep", methods: &["POST"] },
    RouteEntry { path: "/api/converse/realtime-models", methods: &["GET"] },
    RouteEntry { path: "/api/converse/realtime-test", methods: &["POST"] },
    RouteEntry { path: "/api/converse/{worker}/realtime-session", methods: &["POST"] },
    RouteEntry { path: "/api/converse/{worker}/tool", methods: &["POST"] },
    RouteEntry { path: "/api/converse/{worker}/context", methods: &["GET"] },
    RouteEntry { path: "/api/converse/{worker}/settings", methods: &["GET", "PUT"] },
    RouteEntry { path: "/api/converse/search", methods: &["GET"] },
    RouteEntry { path: "/api/converse/conversations", methods: &["GET"] },
    RouteEntry { path: "/api/converse/{worker}/conversations", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/converse/{worker}/conversations/{id}", methods: &["GET", "DELETE"] },
    RouteEntry { path: "/api/converse/{worker}/conversations/{id}/audio", methods: &["GET", "PUT"] },
    // -- Messages: channels, direct messages, worker threads (api/conversations.rs)
    RouteEntry { path: "/api/conversations", methods: &["GET"] },
    RouteEntry { path: "/api/conversations/search", methods: &["GET"] },
    RouteEntry { path: "/api/conversations/mentions", methods: &["GET"] },
    RouteEntry { path: "/api/conversations/{conv}/posts", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/conversations/{conv}/read", methods: &["POST"] },
    RouteEntry { path: "/api/conversations/{conv}/typing", methods: &["POST"] },
    RouteEntry { path: "/api/conversations/posts/{id}", methods: &["PATCH", "DELETE"] },
    RouteEntry { path: "/api/conversations/posts/{id}/reactions", methods: &["POST"] },
    RouteEntry { path: "/api/conversations/posts/{id}/pin", methods: &["POST"] },
    RouteEntry { path: "/api/conversations/unfurl", methods: &["GET"] },
    RouteEntry { path: "/api/conversations/channels", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/conversations/channels/{name}", methods: &["PATCH"] },
    RouteEntry { path: "/api/conversations/channels/{name}/members", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/conversations/channels/{name}/members/{email}", methods: &["DELETE"] },
    RouteEntry { path: "/api/conversations/{conv}/unread", methods: &["POST"] },
    RouteEntry { path: "/api/conversations/reminders", methods: &["GET"] },
    RouteEntry { path: "/api/conversations/posts/{id}/remind", methods: &["POST", "DELETE"] },
    // Threads, Activity, Later, drafts, scheduled posts, settings (api/conversations/collab.rs)
    RouteEntry { path: "/api/conversations/threads", methods: &["GET"] },
    RouteEntry { path: "/api/conversations/threads/{root}", methods: &["POST"] },
    RouteEntry { path: "/api/conversations/activity", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/conversations/saved", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/conversations/saved/{id}", methods: &["PATCH", "DELETE"] },
    RouteEntry { path: "/api/conversations/drafts", methods: &["GET"] },
    RouteEntry { path: "/api/conversations/scheduled/{id}", methods: &["PATCH", "DELETE"] },
    RouteEntry { path: "/api/conversations/status", methods: &["PUT"] },
    RouteEntry { path: "/api/conversations/usergroups", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/conversations/usergroups/{handle}", methods: &["DELETE"] },
    RouteEntry { path: "/api/conversations/{conv}/draft", methods: &["PUT"] },
    RouteEntry { path: "/api/conversations/{conv}/schedule", methods: &["POST"] },
    RouteEntry { path: "/api/conversations/{conv}/prefs", methods: &["PATCH"] },
    RouteEntry { path: "/api/conversations/{conv}/topic", methods: &["PUT"] },
    RouteEntry { path: "/api/conversations/{conv}/files", methods: &["GET"] },
    RouteEntry { path: "/api/profiles", methods: &["GET"] },
    RouteEntry { path: "/api/profiles/avatar/{name}", methods: &["GET"] },
    RouteEntry { path: "/api/profiles/{key}/avatar", methods: &["POST"] },
    // -- saved messages / habits / token-baseline reset (AMUX-2871)
    RouteEntry {
        path: "/api/saved-messages",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/saved-messages/{id}",
        methods: &["DELETE", "PATCH"],
    },
    RouteEntry {
        path: "/api/habits",
        methods: &["GET", "PUT"],
    },
    // CRM (AMUX-2929). Mounted via .nest("/api/crm", crm::routes()), which the
    // completeness test could not see until AMUX-2917 taught it to follow
    // nests — so these answered 200 while the census called them unrouted.
    // Nested-router capabilities that were never tabled (AMUX-2937). All eight
    // answer JSON from their handlers — probed live, not the SPA catch-all's
    // HTML — so the census was calling real routes unrouted. Found once the
    // completeness test learned to follow .nest() (AMUX-2917); it previously
    // scanned only api/mod.rs's own .route() calls.
    RouteEntry {
        path: "/api/board/contract",
        methods: &["GET"],
    },
    // Per-rule verdict counts (contract rule 14, 52e13648).
    RouteEntry {
        path: "/api/contract/counters",
        methods: &["GET"],
    },
    // The land queue (e52a4aef).
    RouteEntry {
        path: "/api/land",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/land/policy",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/land/{id}",
        methods: &["DELETE"],
    },
    // The chat bridge (api/bridge.rs).
    RouteEntry { path: "/api/bridge", methods: &["GET"] },
    RouteEntry { path: "/api/bridge/links", methods: &["POST"] },
    RouteEntry { path: "/api/bridge/links/{platform}/{conversation}", methods: &["DELETE"] },
    RouteEntry { path: "/api/bridge/outbound/{id}", methods: &["GET"] },
    RouteEntry { path: "/api/bridge/outbound/{id}/approve", methods: &["POST"] },
    RouteEntry { path: "/api/bridge/hook/whatsapp", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/bridge/hook/slack", methods: &["POST"] },
    // Outbound phone calls (api/calls.rs).
    RouteEntry { path: "/api/calls", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/calls/{id}", methods: &["GET"] },
    RouteEntry { path: "/api/calls/{id}/approve", methods: &["POST"] },
    RouteEntry { path: "/api/calls/{id}/control", methods: &["POST"] },
    RouteEntry { path: "/api/calls/{id}/decline", methods: &["POST"] },
    RouteEntry { path: "/api/calls/{id}/events", methods: &["POST"] },
    RouteEntry { path: "/api/calls/{id}/result", methods: &["POST"] },
    // The owner's approval of an owner-gated change (scripts/land_gate.py).
    RouteEntry {
        path: "/api/land/approvals",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/land/approvals/request",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/contract/done-line/{epic}",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/board/orchestrations",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/derived",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/ready",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/drain",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/changes",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/bulk-migrate",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/board/{id}/decompose",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/board/needsyou",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/schedules/{id}/skip",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/search",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/search/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/search/reindex",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/why",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/why/contract",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/why/{kind}/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/contacts",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/contacts/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/contacts/{id}/interactions",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/interactions/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/followups",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/accounts",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/accounts/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/accounts/{id}/interactions",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/deals",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/deals/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/lookalikes",
        methods: &["POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/summary",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/channels",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/channels/due",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/channels/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/channels/{id}/observed",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/touches",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/touches/{id}",
        methods: &["PATCH"],
    },
    RouteEntry {
        path: "/api/crm/touches/{id}/approve",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/touches/{id}/done",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/enroll",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/stop",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/reopen",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/preview",
        methods: &["GET"],
    },
    // crm_seq_approval.rs (0198): the owner's sequence approval and the
    // per-touch hold and browser window.
    RouteEntry {
        path: "/api/crm/sequences/{id}/approval",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/approve",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/pause",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/resume",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/replan",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/touches/{id}/hold",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/touches/{id}/window",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/progress",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/people/{contact}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/contacts/{id}/brief",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/voices",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/voices/{id}",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/crm/voices/{id}/check",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/activity",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/funnel",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/llms.txt",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/discover",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/openapi.json",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/discover/search",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/discover/{family}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/mcp-server",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/campaigns",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/campaigns/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/mailboxes",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/mailboxes/{address}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/touches/{id}/accepted",
        methods: &["POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/replies/{id}/intent",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/deals/{id}/stages",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/intake/rb2b",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/import/instantly",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/deals/{id}/demo-done",
        methods: &["POST"],
    },
    // Fields, lists, views, sources and A/B results (crm_model.rs, crm_hub.rs, crm_seq_rules.rs).
    RouteEntry {
        path: "/api/crm/attributes",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/attributes/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/attributes/{id}/todo",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/records/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/records/{id}/values",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/crm/records/{id}/history",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/assert/{object}",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/crm/lists",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/lists/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/lists/{id}/entries",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/entries/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/crm/views",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/crm/views/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/query",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/hub",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/hub/seen",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/hub/{source}",
        methods: &["PATCH"],
    },
    RouteEntry {
        path: "/api/crm/hub/{source}/run",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/people/{contact}/pause",
        methods: &["POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/crm/sequences/{id}/results",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/crm/contacts/{id}/check-email",
        methods: &["POST"],
    },
    // Speedtest (AMUX-2890): the Metrics tab's Run-speed-test button, unrouted
    // since the python retirement — clicks errored against the SPA catch-all.
    RouteEntry {
        path: "/api/speedtest/download",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/speedtest/upload",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/stats/reset",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/observability",
        methods: &["GET"],
    },
    // Connectors (integrations): registry + status, credential paste, OAuth
    // begin/callback, live Test, and the DWD token mint (AMUX-3362). `list` is
    // GET; credentials/auth/test/token are POST; callback is the GET landing.
    // POST declares a connector at runtime, DELETE forgets one (AMUX-3993).
    // Owner-approved ad-hoc permission grants (AMUX-3997).
    RouteEntry {
        path: "/api/config/cross-group",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/config/board-drain",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/grants",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/grants/{id}/approve",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/grants/{id}/reject",
        methods: &["POST"],
    },
    // AMUX-5270 standing approvals.
    RouteEntry {
        path: "/api/approvals/standing",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/approvals/standing/uses",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/approvals/standing/check",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/approvals/standing/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    // AMUX-5286 needs-input triage queue.
    RouteEntry {
        path: "/api/needs-input",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/needs-input/snooze",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/needs-input/log",
        methods: &["POST"],
    },
    // AMUX-5301 automatic approval of needs-input items.
    RouteEntry {
        path: "/api/needs-input/auto",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/needs-input/auto/sweep",
        methods: &["POST"],
    },
    // A named sender's interrupting instruction, which the worker has to answer.
    RouteEntry {
        path: "/api/sessions/{name}/directive",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/directives",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/directives/{id}/ack",
        methods: &["POST"],
    },
    // Z15 daily decision digest.
    RouteEntry {
        path: "/api/decision-digest",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/decision-digest/veto",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/decision-digest/recommendation",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/connectors",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/connectors/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/connectors/accounts",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/connectors/maintenance",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/photos/connections",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/photos/active",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/photos/signup",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/photos/library",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/photos/search",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/photos/similar",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/photos/media",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/photos/import",
        methods: &["GET", "POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/photos/drop/{batch}",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/photos/people",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/photos/original/{photo_id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/photos/{provider}",
        methods: &["GET", "POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/connectors/{id}/credentials",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/connectors/{id}/auth",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/connectors/{id}/guide",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/connectors/{id}/api",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/connectors/{id}/test",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/connectors/{id}/accounts/{account}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/connectors/{id}/token",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/connectors/{id}/approve-send",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/connectors/{family}/callback",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/telegram/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/telegram/send",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/telegram/send-file",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pull",
        methods: &["GET", "POST"],
    },
    // AMUX-2888: mounted ahead of the tunnel client port so the SPA panel and
    // `amux tunnel` stop getting a 404 (status) and a 405 (the POSTs, from the
    // GET-only SPA catch-all) — neither of which a caller can tell from "amux
    // is broken".
    RouteEntry {
        path: "/api/tunnel/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/tunnel/start",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/tunnel/stop",
        methods: &["POST"],
    },
    // The D1-exit pair. Reached by the bash CLI's own curl, which the caller
    // census does not enumerate — so these 405'd for the whole cutover while
    // every layer that mentions them kept routing sessions at them.
    RouteEntry {
        path: "/api/board/{id}/status-request",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/board/{id}/status-update",
        methods: &["POST"],
    },
    // AMUX-3131: `amux board claim <id>` POSTs here; it was unmounted (405) and
    // the CLI exited 0 with the card untouched. Now routed to claim_card.
    RouteEntry {
        path: "/api/board/{id}/claim",
        methods: &["POST"],
    },
    // -- skills / slash-commands / map / history
    RouteEntry {
        path: "/api/mcp",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/mcp/{name}",
        methods: &["DELETE"],
    },
    // GET-only ollama model listing (workers::ollama_models) — mounted in
    // api/mod.rs on the AMUX-3145 ollama work but never tabled, so the route
    // census reported it unrouted while it answered fine (AMUX-2871 class).
    RouteEntry {
        path: "/api/ollama/models",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/peek/steps",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/models",
        methods: &["GET"],
    },
    // Scratchpad expiry setting (owner, 2026-10-09).
    RouteEntry {
        path: "/api/scratchpad/config",
        methods: &["GET", "PUT"],
    },
    // Mounted-but-untabled, all found by curling the census's "missing" list
    // against the live server (AMUX-2871). Each was reported as unrouted while
    // answering, because the census reads this table.
    RouteEntry {
        path: "/api/client-debug",
        methods: &["GET", "POST"],
    },
    // Both of screen::routes()'s paths. The census reads this TABLE, so a
    // mounted-but-unlisted route answers fine while every count reports it as
    // unrouted (AMUX-4661's route, listed here after proxy_composition and this
    // census both went red on origin/main).
    RouteEntry {
        path: "/api/screen/capture",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/screen/capture/file",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/memory/global",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/review/week",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/review/digest",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/channels",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/channels/{a}/{b}/messages",
        methods: &["GET", "POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/log-search",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/sql",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/sql/ask",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/sql/schema",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/sql/rows",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/page-api/metrics",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/page-api/calls/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/page-api/{name}/users",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/page-api/{name}/users/{user_id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/pages",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/pages/{name}",
        methods: &["GET", "DELETE"],
    },
    RouteEntry {
        path: "/api/pages/{name}/html",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/pages/{name}/sql",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pages/{name}/ask",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/pages/{name}/version",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/pages/{name}/file",
        methods: &["GET"],
    },
    RouteEntry { path: "/api/pages/{name}/artifact", methods: &["GET"] },
    RouteEntry { path: "/api/pages/{name}/artifact/bytes", methods: &["GET"] },
    RouteEntry {
        path: "/api/pages/{name}/snapshots",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/pages/{name}/restore",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/pages/{name}",
        methods: &["GET"],
    },
    RouteEntry { path: "/api/app-cicd", methods: &["GET"] },
    RouteEntry { path: "/api/app-cicd/{app}", methods: &["GET", "PUT", "DELETE"] },
    RouteEntry { path: "/api/app-cicd/{app}/release", methods: &["POST"] },
    RouteEntry { path: "/api/app-cicd/{app}/releases/{id}", methods: &["GET"] },
    RouteEntry { path: "/api/app-cicd/{app}/rollback", methods: &["POST"] },
    RouteEntry { path: "/api/app-cicd/{app}/land", methods: &["POST"] },
    RouteEntry { path: "/api/app-cicd/{app}/lands/{id}", methods: &["GET"] },
    RouteEntry { path: "/api/app-cicd/{app}/workers/{worker}", methods: &["PUT", "DELETE"] },
    RouteEntry { path: "/pages/{name}/api/{*api_path}", methods: &["*"] },
    RouteEntry {
        path: "/pages/{name}/",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/skills",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/skills/usage",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/skills/{name}",
        methods: &["GET", "POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/skills/{name}/examples",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/slash-commands",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/slash-commands/{name}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/signatures",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/signatures/config",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/signatures/config/test",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/signatures/templates",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/signatures/templates/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/signatures/{id}",
        methods: &["GET", "PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/source",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/finished",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/audit",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/send",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/void",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/remind",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/copy",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/template",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/signers/{signer}",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/signatures/{id}/signers/{signer}/link",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/tools",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/tools/{id}/install",
        methods: &["POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/healthkit/samples",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/healthkit/types",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/healthkit/daily",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/map/pins",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/map/search",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/photo",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/reverse",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/directions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/meta",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/map/pins/bulk",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/map/pins/merge",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/map/pins/{id}",
        methods: &["PUT", "DELETE"],
    },
    RouteEntry {
        path: "/api/map/pins/{id}/history",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/duplicates",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/visits/match",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/map/places/link",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/map/places/refresh",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/map/lists/{id}/share",
        methods: &["GET", "POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/share/push/{token}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/share/map/{token}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/s/map/{token}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/inference/targets",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/inference/runtimes",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/inference/models",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/inference/models/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/inference/models/{id}/install",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/inference/run",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/inference/ollama/pull",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/inference/runners/connect",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/inference/runners/result",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/screens",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/screens/view",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/screens/host",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/screens/host/session",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/bluetooth/readings",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/bluetooth/file",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/bluetooth/live",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/bluetooth/live/latest",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/bluetooth/devices",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/bluetooth/system",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/bluetooth/known",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/bluetooth/forwards",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/bluetooth/forwards/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/map/location/points",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/map/location/points/range",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/map/location/visits",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/map/location/timeline",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/location/segments/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/location/summary",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/location/motion",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/map/location/stats",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/location/heatmap",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/map/location/export",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/graph/fleet",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/graph/board",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/graph/board/verify",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/graph/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/graph/{id}/import-vault",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/graph/{id}/nodes/{nid}",
        methods: &["PATCH"],
    },
    RouteEntry {
        path: "/api/terminal/create",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/terminal/{id}/input",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/terminal/{id}/resize",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/terminal/{id}/output",
        methods: &["GET"],
    },
    // The terminal's WebSocket (an HTTP/1.1 GET upgrade). tests/terminal_ws.rs.
    RouteEntry {
        path: "/api/terminal/{id}/ws",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/terminal/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/tailnet/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/tailnet/join",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/tailnet/leave",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/reports/types",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/reports",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/reports/{id}",
        methods: &["DELETE", "PATCH"],
    },
    RouteEntry {
        path: "/api/reports/{id}/refresh",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/reports/{id}/data",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/env/apply",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/env/schema",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/env/export",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/env/factory-templates",
        methods: &["GET"],
    },
    RouteEntry { path: "/api/message-codes/read", methods: &["POST"] },
    RouteEntry {
        path: "/api/history",
        methods: &["GET", "POST", "DELETE"],
    },
    RouteEntry {
        path: "/api/history/import",
        methods: &["POST"],
    },
    // gs12 review finding 9: dry-run count, owner-only apply.
    RouteEntry {
        path: "/api/history/redact-stored",
        methods: &["POST"],
    },
    // Rebuild cmd_history rows from session_events: dry run, owner-only apply.
    RouteEntry {
        path: "/api/history/backfill",
        methods: &["POST"],
    },
    // AMUX-4664: ask a question of the messages.
    RouteEntry {
        path: "/api/history/ask",
        methods: &["POST"],
    },
    // Nested sub-router routes that were missing from the table (AMUX-3083): they
    // answer for real (POST /api/orchestrate/plan -> 400 transcript-required, GET
    // /api/history/{id} -> the row) while /api/debug/routes and the
    // route.callers_have_routes census read the TABLE and reported them unrouted.
    // Caught by tests/route_table.rs's completeness scan (both were named).
    RouteEntry {
        path: "/api/history/pins",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/history/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/history/{id}/pin",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/history/{id}/reply",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/history/{id}/card",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/orchestrate/plan",
        methods: &["POST"],
    },
    // -- logs (this module)
    RouteEntry {
        path: "/api/logs",
        methods: &["GET"],
    },
    // Ported in d177625. Missing from this table meant /api/debug/routes
    // reported it NOT MOUNTED while the handler was answering — the instrument
    // CLAUDE.md tells people to consult instead of grepping, lying about the
    // very route that was just added.
    RouteEntry {
        path: "/api/lookup",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/lookup/bulk",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/skin",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/config/export",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/config/apply",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/move/export",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/move/import",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/board/themes",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/commit-mentions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/board/deleted-substrate",
        methods: &["GET"],
    },
    // -- which app or viewer opens a file (file_openers.rs)
    RouteEntry { path: "/api/file-openers", methods: &["GET"] },
    RouteEntry { path: "/api/file-openers/capabilities", methods: &["GET"] },
    RouteEntry {
        path: "/api/logs/raw",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/logs/analyze",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/logs/stats",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/logs/writers",
        methods: &["GET"],
    },
    // -- settings / push / dictation
    RouteEntry {
        path: "/api/settings/default-model",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/settings/commit-guard",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/settings/task-guard",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/settings/env",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/push/public-key",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/push/subscribe",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/push/unsubscribe",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/push/test",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/push/subscriptions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/push/presence",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/dictation/history",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/dictation/history/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/dictation/history/{id}/edit",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/dictation/dict",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/dictation/dict/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry { path: "/api/dictation/dict/export", methods: &["GET"] },
    RouteEntry { path: "/api/dictation/dict/import", methods: &["POST"] },
    RouteEntry { path: "/api/dictation/clean", methods: &["POST"] },
    RouteEntry { path: "/api/dictation/command", methods: &["POST"] },
    RouteEntry {
        path: "/api/dictation/config",
        methods: ANY,
    },
    RouteEntry {
        path: "/api/dictation/settings",
        methods: &["GET", "PUT"],
    },
    RouteEntry { path: "/api/dictation/events", methods: &["POST"] },
    RouteEntry { path: "/api/dictation/diagnostics", methods: &["GET"] },
    RouteEntry { path: "/api/transcription/transcribe", methods: &["POST"] },
    RouteEntry { path: "/api/dictation/stats", methods: &["GET"] },
    RouteEntry { path: "/api/dictation/snippets", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/dictation/snippets/{id}", methods: &["PATCH", "DELETE"] },
    RouteEntry { path: "/api/page-api", methods: &["GET"] },
    RouteEntry { path: "/api/page-api/calls", methods: &["GET"] },
    RouteEntry { path: "/api/page-api/ui", methods: &["GET"] },
    RouteEntry { path: "/api/page-api/{name}/routes", methods: &["GET", "PUT"] },
    RouteEntry { path: "/api/page-api/{name}/api-keys", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/page-api/{name}/api-keys/{key_id}", methods: &["DELETE"] },
    RouteEntry { path: "/api/page-api/{name}/calls", methods: &["GET"] },
    RouteEntry { path: "/api/page-api/{name}/openapi", methods: &["GET"] },
    RouteEntry { path: "/api/page-api/{name}/site", methods: &["GET", "PUT"] },
    RouteEntry { path: "/api/page-api/{name}/parts", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/page-api/{name}/gateway", methods: &["GET"] },
    RouteEntry { path: "/api/page-api/{name}/gateway/cache", methods: &["DELETE"] },
    RouteEntry { path: "/api/pages/{name}/studio", methods: &["GET", "PUT"] },
    RouteEntry { path: "/api/pages/{name}/studio/render", methods: &["POST"] },
    RouteEntry { path: "/api/page-studio", methods: &["GET"] },
    RouteEntry {
        path: "/api/dictate",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/transcription",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/recordings",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/recordings/config",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/recordings/upload",
        methods: &["POST"],
    },
    // Screen recording: a device's started/stopped/failed events.
    RouteEntry {
        path: "/api/recordings/screen/events",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/recordings/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/recordings/{id}/transcribe",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/recordings/{id}/trim",
        methods: &["POST"],
    },
    // Recording sessions (docs/design/recorder.md).
    RouteEntry {
        path: "/api/recordings/sessions",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/recordings/sessions/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/recordings/sessions/{id}/chunks/{track}/{seq}",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/recordings/sessions/{id}/finish",
        methods: &["POST"],
    },
    // Live transcripts, meeting notes and filing (api/recording_live.rs).
    RouteEntry {
        path: "/api/recordings/options",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/recordings/sessions/{id}/live",
        methods: &["GET", "POST"],
    },
    // The meeting notetaker (api/notetaker.rs).
    RouteEntry {
        path: "/api/recordings/notetaker",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/recordings/notetaker/{id}/{action}",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/recordings/sessions/{id}/notes",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/recordings/{id}/notes",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/recordings/sessions/{id}/send-to",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/recordings/{id}/ask",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/recordings/{id}/words",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/recordings/{id}/send",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/recordings/{id}/edit",
        methods: &["PATCH"],
    },
    RouteEntry {
        path: "/api/tts",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/tts/voices",
        methods: &["GET"],
    },
    // -- torrents / org / gmail
    RouteEntry {
        path: "/api/torrents",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/torrents/config",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/torrents/{gid}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/torrents/{gid}/file",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/torrents/{gid}/{action}",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/org",
        methods: &["GET", "PATCH"],
    },
    RouteEntry {
        path: "/api/org/members",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/org/members/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/org/teams",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/org/teams/{id}",
        methods: &["PATCH", "DELETE"],
    },
    RouteEntry {
        path: "/api/org/invites",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/org/invites/{token}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/org/people",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/org/people/{email}/access",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/org/people/{email}/{op}",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/gmail/accounts",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/gmail/auth",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/gmail/account",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/gmail/connect",
        methods: &["POST"],
    },
    // Mailbox half (api/gmail.rs, AMUX-2883).
    RouteEntry {
        path: "/api/gmail/labels",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/gmail/inbox",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/gmail/thread/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/gmail/send",
        methods: &["POST"],
    },
    // The Email tab's Gmail-shaped mailbox (integrations/gmail_mailbox.rs).
    RouteEntry {
        path: "/api/gmail/threads",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/gmail/counts",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/gmail/threads/modify",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/gmail/threads/trash",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/gmail/attachment",
        methods: &["GET"],
    },
    // Merged-router routes the census scanner could not see until it learned
    // to follow `.merge()` (AMUX-2883's table pass): four runtime-jobs debug
    // surfaces and the workers-spelling of the session verb dispatcher.
    RouteEntry {
        path: "/api/debug/steering",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/board-drive",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/autofix",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/debug/storage",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ledger",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ledger/verify",
        methods: &["GET"],
    },
    RouteEntry { path: "/api/ledger/graph", methods: &["GET"] },
    RouteEntry { path: "/api/ledger/tools", methods: &["GET"] },
    RouteEntry { path: "/api/ledger/ask", methods: &["POST"] },
    RouteEntry {
        path: "/api/ledger/overview",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ledger/outcomes",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ledger/events",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ledger/story",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ledger/event",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ledger/image",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ledger/package",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/audit/export",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/audit/coverage",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/audit/holds",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/audit/holds/{id}/lift",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/audit/person",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/audit/person/erase",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/audit/kill-switch",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/mfa/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/mfa/enroll",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/mfa/enroll/confirm",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/mfa/verify",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/mfa/step-up",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/mfa/recovery-codes",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/mfa/reset",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/org/sessions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/org/sessions/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/sso/config",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/security/posture",
        methods: &["GET", "PUT"],
    },
    RouteEntry {
        path: "/api/sso/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/scim/tokens",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/scim/tokens/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/trace/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/otel/v1/logs",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/otel/v1/metrics",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/ledger/checkpoints",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/ledger/checkpoints/key",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/ledger/at/{seq}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/workers/{name}/capabilities",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/approvals/decide",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/outbound",
        methods: &["GET", "POST"],
    },
    RouteEntry {
        path: "/api/outbound/feed",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/outbound/{id}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/outbound/{id}/attachments/{index}",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/outbound/check",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/outbound/text-gate",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/outbound/{id}/approve",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/outbound/{id}/reject",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/outbound/{id}/withdraw",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/outbound/{id}/cancel",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/whatsapp/status",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/whatsapp/link",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/whatsapp/link/qr.svg",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/whatsapp/send",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/outbound/{id}/done",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/outbound/{id}/edit",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/approvals/cards",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/decisions",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/decisions/readiness",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/decisions/rules",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/decisions/export",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/decisions/{id}",
        methods: &["DELETE"],
    },
    RouteEntry {
        path: "/api/replay",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/replay/turns",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/replay/turns/{id}/open",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/replay/forget",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/land/approvals/reject",
        methods: &["POST"],
    },
    // Who reviewed which version of a change (api/reviews.rs).
    RouteEntry { path: "/api/reviews", methods: &["GET", "POST"] },
    RouteEntry { path: "/api/reviews/{id}", methods: &["GET"] },
    RouteEntry { path: "/api/reviews/{id}/decide", methods: &["POST"] },
    RouteEntry { path: "/api/reviews/{id}/withdraw", methods: &["POST"] },
    RouteEntry {
        path: "/api/schedules/{id}/reown",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{name}/sponsor",
        methods: &["PUT"],
    },
    RouteEntry {
        path: "/api/org/members/{email}/offboard",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{name}/history",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/workers/{name}/sandbox",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/workers/{name}/checkpoints",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/workers/{name}/checkpoints/{n}/restore",
        methods: &["POST"],
    },
    RouteEntry {
        path: "/api/workers/{name}/isolation",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/security/at-rest",
        methods: &["GET"],
    },
    RouteEntry {
        path: "/api/security/at-rest/decrypt",
        methods: &["POST"],
    },
];

/// Match `path` against an axum-style pattern, returning a specificity score
/// (higher = more specific) or None. Scoring mirrors matchit's precedence —
/// literal (3) > `{param}` (1) > `{*wildcard}` (0) per segment — so the best
/// match here is the route axum would actually dispatch to.
fn pattern_score(pattern: &str, path: &str) -> Option<u32> {
    let pat: Vec<&str> = pattern.split('/').collect();
    let segs: Vec<&str> = path.split('/').collect();
    let mut score = 0u32;
    let mut i = 0;
    for (pi, p) in pat.iter().enumerate() {
        if p.starts_with("{*") {
            // Tail wildcard: consumes the (non-empty) remainder.
            return if segs.len() > i && pi == pat.len() - 1 {
                Some(score)
            } else {
                None
            };
        }
        let s = segs.get(i)?;
        if p.starts_with('{') {
            score += 1;
        } else if p == s {
            score += 3;
        } else {
            return None;
        }
        i += 1;
    }
    if i == segs.len() {
        Some(score)
    } else {
        None
    }
}

/// The table entry axum would dispatch `path` to (most specific match).
fn best_route(path: &str) -> Option<&'static RouteEntry> {
    ROUTE_TABLE
        .iter()
        .filter_map(|e| pattern_score(e.path, path).map(|s| (s, e)))
        .max_by_key(|(s, _)| *s)
        .map(|(_, e)| e)
}

/// Normalized grouping target: the ROUTE_TABLE pattern the path dispatches
/// to (`/api/board/AMUX-123` -> `/api/board/{id}`), so a thousand ids fold
/// into one group. Unrouted paths fall back to a conservative collapse: any
/// id-shaped segment after `/api/<family>` becomes `{id}` (digits, percent
/// escapes, or 24+ chars), literal words stay literal — `/api/stripe/status`
/// keeps its shape, `/api/foo/AMUX-9` folds.
pub fn normalize_target(path: &str) -> String {
    if let Some(e) = best_route(path) {
        return e.path.to_string();
    }
    path.split('/')
        .enumerate()
        .map(|(i, seg)| {
            if i >= 3 && !seg.is_empty() && id_ish(seg) {
                "{id}"
            } else {
                seg
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Is this path segment an identifier rather than a route word?
///
/// Lifted out of `normalize_target`'s closure so `normalize_target_verb` below
/// applies the SAME rule. Two spellings of "is this an id" would drift, and the
/// one that drifts is the one that decides whether a target fragments per id.
fn id_ish(seg: &str) -> bool {
    seg.contains('%') || seg.len() >= 24 || seg.chars().any(|c| c.is_ascii_digit())
}

/// `normalize_target`, with a WILDCARD route's first tail segment restored.
///
/// # Why a second normalizer instead of changing the first (AMUX-3869)
///
/// `normalize_target` returns the route-table pattern, which is right for
/// request-log grouping: a thousand ids fold into one row. But a `{*wildcard}`
/// route folds *verbs* too, and verbs are not interchangeable the way ids are.
/// Measured over 7 days, `/api/sessions/{name}/{*verb}` is ONE target holding
/// `peek` (424,888 rows), `report` (82,313 at a 21ms mean), `send` (625 at a
/// 1216ms mean, long by design) and `wake` (3 at 5302ms). A latency floor
/// judged against that group is judged against `peek`, so `send`'s ordinary
/// p99 tail files cards while a genuinely sick `report` would need ~475x its
/// own mean to trip.
///
/// Only the FIRST tail segment is taken, and only when it is not id-shaped.
/// Both guards exist to bound cardinality: the SPA shell is `GET /{*path}`, and
/// restoring its whole tail would mint a target per URL. One non-id segment
/// keeps this at the number of VERBS a route has, which is what the caller
/// wants a baseline per.
///
/// This is deliberately NOT what `normalize_target` does, because the request
/// log's own rollups want the coarse shape. Only latency outlier detection
/// needs the finer axis.
pub fn normalize_target_verb(path: &str) -> String {
    let target = normalize_target(path);
    let tsegs: Vec<&str> = target.split('/').collect();
    let Some(wi) = tsegs.iter().position(|s| s.starts_with("{*")) else {
        return target;
    };
    // Strip a query string before reading the segment: `?` is not a path
    // separator, so it would otherwise ride along into the target.
    let clean = path.split(['?', '#']).next().unwrap_or(path);
    let psegs: Vec<&str> = clean.split('/').collect();
    let Some(verb) = psegs.get(wi) else {
        return target;
    };
    if verb.is_empty() || id_ish(verb) {
        return target;
    }
    let mut out: Vec<&str> = tsegs[..wi].to_vec();
    out.push(verb);
    out.join("/")
}

/// The literal values sitting where the matched route declares a `{param}`.
///
/// AMUX-3573, and the specimen is this repo's own: the SPA asked
/// `/api/board/gate?item=...` for two years' worth of gate dialogs. That path IS
/// routed — `/api/board/{id}` matches it — so `route.callers_have_routes` passed
/// the whole time while every request 404'd inside the handler looking for a
/// card named "gate", and the client silently fell back to a resolver its own
/// comment calls wrong. A static segment colliding with a param route is
/// invisible to any check that asks "does a route match this".
///
/// The discriminator is the literal itself, and it is not a heuristic. Measured
/// over the live log: 404s under `/api/board/` carried `session-gates` 2281
/// times, `gate` 25, `commit-mentions` 12, `--help` 11 — against real card ids
/// at 4 and 5. Records that are genuinely missing are missing one at a time;
/// a route collision hammers one constant string.
///
/// All four of those top literals were real collisions, and three had ALREADY
/// been fixed by mounting the route (`session-gates`, `commit-mentions`) or
/// guarding the caller (`--help`); their newest hits are 14, 14 and 9 days old,
/// against `gate` at 12 minutes. So the signal is 4 for 4 on the live log, and
/// the three stale ones are the useful control: this ranks by a literal's
/// share of its group, not by recency, so a fixed collision keeps showing until
/// it ages out of the window. Read `last` before filing anything from it.
fn param_literals_of(path: &str) -> Vec<String> {
    let Some(e) = best_route(path) else {
        return Vec::new();
    };
    let want = path.split('?').next().unwrap_or(path);
    e.path
        .split('/')
        .zip(want.split('/'))
        .filter(|(decl, _)| decl.starts_with('{') || decl.starts_with(':'))
        // A wildcard tail (`{*verb}`) can swallow several segments and the zip
        // only lines up the first, so it is skipped rather than reported half
        // right — a partial literal would read as a collision that is not one.
        .filter(|(decl, lit)| !decl.contains('*') && !lit.is_empty())
        .map(|(_, lit)| lit.to_string())
        .collect()
}

/// The methods actually mounted where `path` dispatches (`["*"]` = any), or
/// empty when no route claims the path at all.
pub(crate) fn routed_methods_at(path: &str) -> Vec<&'static str> {
    best_route(path)
        .map(|e| e.methods.to_vec())
        .unwrap_or_default()
}

/// Up to `n` sibling routes by shared prefix — the "did you mean" list for
/// 404s. Only prefixes extending past "/api/" count as kinship.
pub(crate) fn nearest_routes(path: &str, n: usize) -> Vec<&'static str> {
    let common = |a: &str, b: &str| a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    let mut scored: Vec<(usize, &'static str)> = ROUTE_TABLE
        .iter()
        .map(|e| (common(e.path, path), e.path))
        .filter(|(c, _)| *c > "/api/".len())
        .collect();
    // Longest shared prefix first; shorter (more general) pattern breaks ties.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.len().cmp(&b.1.len())));
    scored.into_iter().take(n).map(|(_, p)| p).collect()
}

// ---------------------------------------------------------------------------
// GET /api/logs/analyze + /api/logs/stats + /api/debug/routes (AMUX-2610)
// ---------------------------------------------------------------------------

/// Bound on rows a single analyze/stats call will scan — 14 days of retained
/// traffic fits comfortably; the cap only exists so no request is unbounded.
///
/// A cap's DIRECTION is part of its correctness, not an implementation detail
/// (AF-131). Both consumers must scan `ORDER BY ts DESC` so the capped slice
/// is the TRAILING window: with no ORDER BY (stats) and an explicit ASC
/// (analyze), truncation kept the oldest rows — a "trailing norm" that was
/// actually days 8-5 fabricated a 6.46x p95 finding (honest: 1.07x), and a
/// what-is-failing instrument would have dropped the newest errors, the
/// actionable end. Anything that keys on iteration position (first/last_ts,
/// sample choice) must be order-independent, or flipping the scan direction
/// creates the inverse defect — see the min/max and sample_ts rules in the
/// group assembly.
#[cfg(not(test))]
const ANALYZE_SCAN_CAP: i64 = 200_000;
// The over-cap test crosses this cap with 2.6k rows instead of 260k: inserting
// those through a debug SQLite with five indexes took 227 to 280 s, the whole
// tail of the lib suite (docs/design/cicd-two-minutes.md, Z8). Every behaviour
// it pins is relative to the cap, so a hundredth of it pins the same edges.
#[cfg(test)]
const ANALYZE_SCAN_CAP: i64 = 2_000;
/// Groups returned by /analyze (sorted by count desc before the cut).
const ANALYZE_GROUP_CAP: usize = 200;
/// slow_outliers cap in /stats.
const OUTLIER_CAP: usize = 20;

fn since_h_of(q: &HashMap<String, String>) -> f64 {
    q.get("since_h")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(24.0)
        .clamp(0.01, 24.0 * 365.0)
}

pub(crate) fn local_when(ts: f64) -> String {
    chrono::Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| format!("{ts:.0}"))
}

/// Client identity for distinct-counting: the attributed session when the
/// caller sent X-Amux-Session, else the socket IP. On an all-localhost box
/// the IP collapses to one value, so the session header is the discriminator
/// worth having (and its absence is itself a finding — see AMUX-1812).
pub(crate) fn client_identity(session: &str, ip: &str) -> String {
    if !session.is_empty() {
        format!("session:{session}")
    } else if !ip.is_empty() {
        format!("ip:{ip}")
    } else {
        "unknown".into()
    }
}

struct ErrGroup {
    count: u64,
    first_ts: f64,
    last_ts: f64,
    /// ts of the row `sample` came from — sample choice must not depend on
    /// scan order (AF-131 flipped the scan to DESC; the old overwrite rule
    /// silently keyed "newest" to iteration position).
    sample_ts: f64,
    clients: std::collections::BTreeSet<String>,
    sample: Value,
    sample_has_body: bool,
    sample_path: String,
    method: String,
    status: i64,
    family: String,
    /// AMUX-3573. How often each LITERAL value appeared where `normalize_target`
    /// wrote a `{param}`. A 404 on `/api/board/{id}` is two completely different
    /// bugs depending on this: many DISTINCT ids is someone asking for records
    /// that are gone, one REPEATED literal is a static path colliding with the
    /// param route and never reaching a handler. Normalizing is what makes this
    /// log readable and it is also what fused those two, so the discriminator
    /// has to be kept alongside the group rather than recovered from it.
    param_literals: std::collections::HashMap<String, u64>,
    /// AF-232. For gate 409s: how often each (session, the exact gate_checked
    /// the caller sent) was refused. A 409 here is the gate WORKING, which is
    /// true of one refusal and wrong of the 340th — and the group renders both
    /// identically, so a caller wedged in a permanent retry loop looks exactly
    /// like a fleet touching gates normally.
    ///
    /// Same observation as `param_literals` one status code over: one value
    /// carrying most of a multi-hit group means a caller is hammering
    /// something that never resolves. Kept alongside the group for the same
    /// reason — grouping is what makes the log readable and it is also what
    /// fuses "25 lanes hit a gate twice" with "one lane hit it 349 times".
    rejected_acks: std::collections::HashMap<RejectedAck, u64>,
}

/// The identity of one refused gate acknowledgement: who asked, what
/// transition, what they sent, what was required. All four come out of the
/// 409 body the server already writes (AMUX-3132 raised the error_body cap to
/// 2000 chars precisely so `you_sent` and `missing` survive truncation).
type RejectedAck = (String, String, String, String);

/// Pull (session, attempted_status, you_sent, gate) out of a gate-refusal
/// body. `None` for any 409 that is not a gate refusal — board 409s also
/// carry claim conflicts and browser-already-running, and counting those as
/// stuck acks would manufacture the very false confidence this exists to
/// remove.
fn rejected_ack_of(session: &str, error_body: Option<&str>) -> Option<RejectedAck> {
    let b: Value = serde_json::from_str(error_body?).ok()?;
    // `gate` is the required criteria; its presence is what marks this body a
    // gate refusal rather than some other 409.
    let gate = b.get("gate").filter(|g| !g.is_null())?;
    let sent = b.get("you_sent").cloned().unwrap_or(Value::Null);
    Some((
        session.to_string(),
        b.get("attempted_status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        serde_json::to_string(&sent).ok()?,
        serde_json::to_string(gate).ok()?,
    ))
}

/// GET /api/logs/analyze?since_h=24 — the diagnosis endpoint. Groups every
/// error row (status >= 400) in the window by (status, method, family,
/// normalized target) and, for 404/405 groups, annotates each with the
/// ROUTE_TABLE's answer to the question a debugging model used to burn
/// tokens deriving: which methods ARE mounted there (`routed_methods`), and
/// for 404s which routes are nearby (`nearest_routes`). `verdicts` then
/// states the 405 conclusion outright, in one computed sentence per group —
/// including the two non-obvious cells: a 405 at a path with NO route is the
/// GET-only SPA catch-all answering a non-GET (an unknown path wearing a
/// 405), and a 405 whose method IS routed in the current build means the
/// rows predate the route (the build changed since — re-run before filing).
async fn analyze(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let since_h = since_h_of(&q);
    let cutoff = unix_now() - since_h * 3600.0;
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let mut groups: std::collections::BTreeMap<(i64, String, String, String), ErrGroup> =
        Default::default();
    let mut scanned = 0i64;
    let mut oldest_scanned: Option<f64> = None;
    let res = (|| -> rusqlite::Result<()> {
        let mut stmt = conn.prepare(
            "SELECT ts, method, path, family, status, latency_ms, client_ip, user_agent, \
                    amux_session, worker, answered_by, error_body, req_meta \
             FROM _amux_request_log WHERE status >= 400 AND ts >= ?1 \
             ORDER BY ts DESC LIMIT ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![cutoff, ANALYZE_SCAN_CAP])?;
        while let Some(r) = rows.next()? {
            scanned += 1;
            let ts: f64 = r.get(0)?;
            oldest_scanned = Some(oldest_scanned.map_or(ts, |p: f64| p.min(ts)));
            let method: String = r.get(1)?;
            let path: String = r.get(2)?;
            let family: String = r.get(3)?;
            let status: i64 = r.get(4)?;
            let latency_ms: f64 = r.get(5)?;
            let client_ip: Option<String> = r.get(6)?;
            let user_agent: Option<String> = r.get(7)?;
            let amux_session: Option<String> = r.get(8)?;
            let worker: Option<String> = r.get(9)?;
            let answered_by: String = r.get(10)?;
            let error_body: Option<String> = r.get(11)?;
            let req_meta: Option<String> = r.get::<_, Option<String>>(12)?.map(|m| redact_secrets(&m).into_owned());
            let target = normalize_target(&path);
            let ident = client_identity(
                amux_session.as_deref().unwrap_or(""),
                client_ip.as_deref().unwrap_or(""),
            );
            let has_body = error_body.as_deref().is_some_and(|b| !b.is_empty());
            let interaction = req_meta
                .as_deref()
                .and_then(|m| serde_json::from_str::<Value>(m).ok())
                .unwrap_or(Value::Null);
            let sample = json!({
                "ts": ts, "when": local_when(ts), "method": method, "path": path,
                "status": status, "latency_ms": latency_ms,
                "client_ip": client_ip, "user_agent": user_agent,
                "amux_session": amux_session, "worker": worker,
                "answered_by": answered_by, "error_body": error_body,
                "req_meta": req_meta,
                "interaction_id": interaction["interaction_id"],
                "command_kind": interaction["command_kind"],
            });
            let key = (status, method.clone(), family.clone(), target.clone());
            let g = groups.entry(key).or_insert_with(|| ErrGroup {
                count: 0,
                first_ts: ts,
                last_ts: ts,
                sample_ts: ts,
                clients: Default::default(),
                sample: sample.clone(),
                sample_has_body: has_body,
                sample_path: path.clone(),
                method,
                status,
                family,
                param_literals: std::collections::HashMap::new(),
                rejected_acks: std::collections::HashMap::new(),
            });
            g.count += 1;
            if g.status == 409 && g.rejected_acks.len() < 200 {
                if let Some(k) =
                    rejected_ack_of(amux_session.as_deref().unwrap_or(""), error_body.as_deref())
                {
                    *g.rejected_acks.entry(k).or_insert(0) += 1;
                }
            }
            // min/max, never positional: the scan is newest-first now
            // (AF-131), and `last_ts = ts` under DESC would report the
            // group's OLDEST hit as its most recent.
            g.first_ts = g.first_ts.min(ts);
            g.last_ts = g.last_ts.max(ts);
            if g.param_literals.len() < 200 {
                for lit in param_literals_of(&path) {
                    *g.param_literals.entry(lit).or_insert(0) += 1;
                }
            }
            if g.clients.len() < 1000 {
                g.clients.insert(ident);
            }
            // Sample = the newest row that carries an error_body (a body
            // beats a newer bodyless row; among equally-bodied rows, newest
            // ts wins). Decided on ts, never iteration position (AF-131).
            let better = (has_body && !g.sample_has_body)
                || (has_body == g.sample_has_body && ts > g.sample_ts);
            if better {
                g.sample = sample;
                g.sample_has_body = has_body;
                g.sample_path = path;
                g.sample_ts = ts;
            }
        }
        Ok(())
    })();
    if let Err(e) = res {
        return internal(e);
    }

    let mut sorted: Vec<ErrGroup> = groups.into_values().collect();
    sorted.sort_by(|a, b| {
        b.count.cmp(&a.count).then(
            b.last_ts
                .partial_cmp(&a.last_ts)
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    let groups_total = sorted.len();
    sorted.truncate(ANALYZE_GROUP_CAP);

    let mut verdicts: Vec<String> = Vec::new();
    let out: Vec<Value> = sorted
        .iter()
        .map(|g| {
            let target = normalize_target(&g.sample_path);
            let mut v = json!({
                "status": g.status, "method": g.method, "family": g.family,
                "target": target,
                "count": g.count,
                "first_ts": g.first_ts, "first": local_when(g.first_ts),
                "last_ts": g.last_ts, "last": local_when(g.last_ts),
                "distinct_clients": g.clients.len(),
                "clients": g.clients.iter().take(5).collect::<Vec<_>>(),
                "sample": g.sample,
            });
            // AF-232: a stuck caller, stated. One (session, gate_checked)
            // pair carrying most of a multi-hit 409 group is a caller
            // retrying an acknowledgement the gate has already refused —
            // invisible in the group line, which shows only a count and a
            // client tally and so renders "one lane refused 349 times"
            // exactly like "25 lanes hit a gate twice". The floor mirrors
            // `dominant_param_literal` above: 5, because 2-of-2 proves
            // nothing.
            //
            // The verdict does NOT guess the cause beyond what the body
            // settles, and here the body settles a real fork. `you_sent`
            // present and disjoint from `gate` is a caller sending the WRONG
            // criteria (it has them hardcoded, or read the type default
            // instead of the card's resolved gate). `you_sent` null is a
            // caller not acknowledging at all. Those are different bugs with
            // different fixes, and naming the wrong one sends the reader to
            // rewrite working code.
            if g.status == 409 && !g.rejected_acks.is_empty() {
                let mut acks: Vec<(&RejectedAck, &u64)> = g.rejected_acks.iter().collect();
                acks.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
                if let Some(((sess, attempted, sent, gate), n)) = acks.first().copied() {
                    v["top_rejected_ack"] = json!({
                        "session": sess, "attempted_status": attempted,
                        "you_sent": sent, "gate_required": gate, "count": n,
                    });
                    v["distinct_rejected_acks"] = json!(g.rejected_acks.len());
                    let wedged = *n >= 5 && *n * 2 > g.count;
                    if wedged {
                        let who = if sess.is_empty() { "(unattributed)" } else { sess.as_str() };
                        let reading = if sent == "null" {
                            "the caller is not acknowledging the gate at all"
                        } else if sent == gate {
                            "the caller sent exactly the required gate — if this is still \
                             refused, the SERVER side is what to check"
                        } else {
                            "the caller is sending the WRONG criteria (hardcoded, or the \
                             type default rather than the card's resolved gate — \
                             GET /api/board/contract?card=<id> is the resolved one)"
                        };
                        verdicts.push(format!(
                            "409 {} {}: {} of {} are ONE caller ({}) retrying the SAME refused \
                             acknowledgement for `{}` — {}. A single gate 409 is the gate \
                             working; this many identical ones is a caller wedged in a loop, \
                             and the two look the same in the group line. it sent {} where the \
                             gate requires {}.",
                            g.method, target, n, g.count, who, attempted, reading, sent, gate,
                        ));
                    }
                    // AMUX-4591: SAY THAT A GATE 409 IS BY DESIGN, on the GROUP
                    // rather than in `verdicts`.
                    //
                    // `verdicts` means ANOMALY — the branch above names a caller
                    // wedged in a loop, and the test one screen down asserts that
                    // a diffuse group stays out of that list ("the control group
                    // must be silent"). That is right and this does not change it.
                    //
                    // What was missing is that silence has two readings. Measured
                    // 2026-09-16: the largest 409 group on this box is 205
                    // refusals over 57 distinct (session, acknowledgement) pairs,
                    // with no verdict, and a sweep reading the endpoint filed it
                    // as 68 unexplained errors in an hour (AMUX-4591). The group
                    // carried `distinct_rejected_acks` the whole time; nothing
                    // said what the number MEANT.
                    //
                    // A gate 409 is the discovery step, not a failure: the move
                    // is sent, the refusal names the card's resolved criteria,
                    // the caller re-sends the ones that are true. It cannot be
                    // removed by sending the acknowledgement up front, because
                    // the acknowledgement is an attestation the caller has to
                    // make.
                    //
                    // States the shape and names what would look different, so a
                    // reader is not told to stop looking: a fleet-wide regression
                    // is also diffuse.
                    // `designed` MIRRORS THE DOMINANCE TEST, and the first
                    // version of this did not — it said `true` for every gate
                    // 409, so a wedged-caller group carried the verdict above
                    // calling it a fault AND a field calling it by design, in
                    // one payload. A reader believes whichever they read first.
                    v["refusal_shape"] = json!({
                        "designed": !wedged,
                        "what": if wedged {
                            "NOT the ordinary shape: one caller is carrying most of this group. \
                             See the verdict for who and what they sent."
                        } else {
                            "a gate refusal: the board names the card's resolved criteria and \
                             the caller re-sends with the ones that are true. The round trip IS \
                             the mechanism — an acknowledgement is an attestation, so it cannot \
                             be pre-filled by the CLI without bypassing the gate."
                        },
                        "distinct_callers": g.rejected_acks.len(),
                        "per_caller": if g.rejected_acks.is_empty() { 0.0 }
                                      else { (g.count as f64 / g.rejected_acks.len() as f64 * 10.0).round() / 10.0 },
                        "what_would_be_a_fault": "one (session, acknowledgement) pair carrying most \
                                 of the group, which gets its own verdict above; or this count \
                                 climbing while distinct_callers stays flat, which is one caller \
                                 re-wedging under different cards.",
                    });
                }
            }
            if g.status == 404 || g.status == 405 {
                let routed = routed_methods_at(&g.sample_path);
                v["routed_methods"] = json!(routed);
                if g.status == 404 {
                    v["nearest_routes"] = json!(nearest_routes(&g.sample_path, 3));
                    // AMUX-3573: separate "records are missing" from "a static
                    // path is being eaten by the param route". Both render as
                    // the same normalized target, which is what hid this for so
                    // long, so the split is stated rather than left derivable.
                    let mut lits: Vec<(&String, &u64)> = g.param_literals.iter().collect();
                    lits.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
                    if let Some((top, n)) = lits.first().copied() {
                        v["top_param_literals"] = json!(lits
                            .iter()
                            .take(5)
                            .map(|(l, c)| json!({ "value": l, "count": c }))
                            .collect::<Vec<_>>());
                        v["distinct_param_literals"] = json!(g.param_literals.len());
                        // One literal carrying most of a multi-hit group means a
                        // caller is hammering a value that never resolves. The
                        // floor is there because 2-of-2 proves nothing.
                        //
                        // The verdict deliberately does NOT pick between the two
                        // causes. The first draft asserted "a path that is not
                        // mounted", which was true of the specimen that motivated
                        // it (`/api/board/gate`) and WRONG about three of the
                        // four groups it flagged on first run: `ollama-ui-e2e`
                        // 7135x and `amax-gtm` 686x are a dead session and a typo
                        // of `amux-gtm`, where the path shape is right and the
                        // RESOURCE is absent. Both are real bugs worth the alarm
                        // — a 686-times misspelling is exactly what this should
                        // surface — but an instrument that names a cause
                        // confidently gets believed, and naming the wrong one
                        // sends the reader to check the route table for a typo.
                        // State the observation, offer both readings, name the
                        // endpoint that decides.
                        if g.count >= 5 && *n * 2 > g.count && g.param_literals.len() > 1 {
                            v["dominant_param_literal"] = json!(top);
                            verdicts.push(format!(
                                "404 {} {}: {} of {} used the SAME literal '{}' where the route \
                                 declares a parameter — one caller hammering one value that never \
                                 resolves, not records going missing one at a time. Two causes fit \
                                 and the fix differs: '{}' was meant to be its OWN ROUTE and the \
                                 param route is swallowing it, or '{}' is a RESOURCE that does not \
                                 exist (a typo, or a reference to something deleted). \
                                 `/api/debug/routes` settles which.",
                                g.method, target, n, g.count, top, top, top
                            ));
                        }
                    }
                }
                if g.status == 405 {
                    verdicts.push(verdict_405(&g.method, &target, &routed, &g.sample_path));
                }
            }
            v
        })
        .collect();

    // AF-320. `total_errors: 0` is the reading this endpoint most often serves
    // and the one it can least afford to serve ambiguously: no errors in the
    // window, or a window that was never scanned. n_considered is rows scanned.
    Json(crate::api::measured::measured(
        json!({
        "since_h": since_h,
        "window_start": cutoff, "window_start_local": local_when(cutoff),
        "generated_at": unix_now(),
        "total_errors": scanned,
        "scan_truncated": scanned >= ANALYZE_SCAN_CAP,
        // AF-131: the REAL covered span. Under truncation this is smaller
        // than since_h, and saying so is the difference between "the last N
        // hours" and a confident answer about a window that was not read.
        "actual_window_h": oldest_scanned.map(|o| ((unix_now() - o) / 3600.0 * 100.0).round() / 100.0),
        "groups": out,
        "groups_total": groups_total,
        "verdicts": verdicts,
        "route_table_size": ROUTE_TABLE.len(),
        }),
        scanned as usize,
    ))
    .into_response()
}

/// The computed 405 one-liner — the sentence a model used to have to derive
/// from grep + handler-reading. Three cells, one per honest state:
/// unrouted path (the catch-all trap), wrong method on a real path (the
/// classic), and method-now-routed (the build moved since the rows).
pub(crate) fn verdict_405(method: &str, target: &str, routed: &[&str], raw_path: &str) -> String {
    if routed.is_empty() {
        let near = nearest_routes(raw_path, 3);
        let near = if near.is_empty() {
            String::from("none")
        } else {
            near.join(", ")
        };
        format!(
            "{method} {target}: no route exists at this path — the 405 is the GET-only \
             SPA catch-all answering a non-GET; treat as an unknown path (404-class). \
             Nearest routes: {near}"
        )
    } else if routed.contains(&"*") || routed.contains(&method) {
        format!(
            "{method} {target}: {method} IS routed here in the CURRENT build (routed: {}) — \
             these 405 rows predate the route or hit a different build; re-run the request \
             before filing anything",
            routed.join(", ")
        )
    } else {
        format!(
            "{method} {target}: not routed; routed there: {}",
            routed.join(", ")
        )
    }
}

/// Nearest-rank percentile over an ASCENDING-sorted slice: the value at
/// 1-based rank ceil(q*n). Always an actually-observed latency — never an
/// interpolation — so p50/p95 can be grepped back to real rows.
pub(crate) fn percentile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (q * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

struct FamAcc {
    latencies: Vec<f64>,
    error_count: u64,
    proxy_count: u64,
    origins: std::collections::BTreeMap<String, u64>,
    workers: std::collections::BTreeSet<String>,
    clients: std::collections::BTreeSet<String>,
}

/// GET /api/logs/stats?since_h=24 — per-family traffic/latency/error rollup
/// plus `slow_outliers` (rows > 5x their family's p50, capped 20 overall,
/// ranked by ratio). Percentiles: nearest-rank over the window's sorted
/// per-family latencies (see [`percentile_sorted`]); `percentile_method` in
/// the response names it so the sweep never has to guess. `proxy_count` is
/// strictly `answered_by == "python-proxy"` (the strangler-fig hop that must
/// trend to zero); the per-origin breakdown — the table carries both origins
/// since AF-36 — rides in `origins`.
async fn stats(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let since_h = since_h_of(&q);
    let cutoff = unix_now() - since_h * 3600.0;
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let mut fams: std::collections::BTreeMap<String, FamAcc> = Default::default();
    let mut scanned = 0i64;
    let mut oldest_ts: Option<f64> = None;
    // Restart-spanning rows, excluded from the latency statistics and COUNTED
    // (AF-186). Counted rather than silently dropped for AF-178's reason: a
    // detector that quietly removes rows is one nobody can audit, and a zero
    // here is a measurement where silence would not be.
    let proc_boot = crate::runtime_jobs::heartbeat::boot_at();
    let mut spanned = 0u64;
    let mut spanned_by_family: std::collections::BTreeMap<String, u64> = Default::default();

    // SAMPLE THE WINDOW; DO NOT TRUNCATE IT (AF-261).
    //
    // The cap used to keep the NEWEST `cap` rows, which is right when a window
    // fits and silently destroys the comparison when it does not. On 2026-08-27
    // a single day exceeded the cap for the first time (214,320 rows, +74% in
    // a day), so `since_h=24` and `since_h=192` returned the SAME 200,000 rows:
    // identical `actual_window_h` of 21.52, and every family's p95 ratio exactly
    // 1.00x. The trailing norm, which is the entire point of the second call,
    // had become a comparison of a window with itself — and "1.00x everywhere"
    // is the most reassuring output a non-functioning check can produce
    // (AF-253's class, at the level of a whole sweep step).
    //
    // Raising the cap only defers that to the next volume step. Percentiles are
    // exactly the statistic a uniform sample estimates well, so when the window
    // is bigger than the cap we take every Nth row ACROSS THE WHOLE WINDOW
    // instead of all of the newest ones. `id` is an INTEGER PRIMARY KEY (a rowid
    // alias) and both id and ts are monotonic with insertion, so `id % stride`
    // is uniform in time without needing a random() sort the planner would have
    // to materialise.
    //
    // The point of the change is that `actual_window_h` becomes the window that
    // was ASKED for rather than the slice that fitted, which is what makes the
    // norm a norm again.
    let window_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM _amux_request_log WHERE ts >= ?1",
            [cutoff],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let stride: i64 = if window_rows > ANALYZE_SCAN_CAP {
        (window_rows + ANALYZE_SCAN_CAP - 1) / ANALYZE_SCAN_CAP
    } else {
        1
    };
    let sampled = stride > 1;

    let res = (|| -> rusqlite::Result<()> {
        let mut stmt = conn.prepare(
            // AF-131: ORDER BY ts DESC is load-bearing. With no ORDER BY,
            // SQLite returned insertion order and LIMIT kept the OLDEST rows,
            // so a truncated "trailing" window was actually days 8-5 — and
            // actual_window_h (computed from the slice) then claimed the full
            // requested span. Both lies at once: a 6.46x p95 "regression" on
            // 42k requests was 1.07x against an honest window. Newest-first
            // makes the slice the trailing window everyone assumes AND makes
            // actual_window_h truthful by construction.
            // `?3 = 1` makes the modulus a no-op, so the unsampled path is the
            // same statement and the same plan it has always been.
            "SELECT family, status, latency_ms, answered_by, worker, amux_session, client_ip, ts, \
             boot_at \
             FROM _amux_request_log WHERE ts >= ?1 AND (id % ?3) = 0 \
             ORDER BY ts DESC LIMIT ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![cutoff, ANALYZE_SCAN_CAP, stride])?;
        while let Some(r) = rows.next()? {
            scanned += 1;
            let family: String = r.get(0)?;
            let status: i64 = r.get(1)?;
            let latency_ms: f64 = r.get(2)?;
            let answered_by: String = r.get(3)?;
            let worker: Option<String> = r.get(4)?;
            let amux_session: Option<String> = r.get(5)?;
            let client_ip: Option<String> = r.get(6)?;
            let ts: f64 = r.get(7)?;
            let row_boot: Option<f64> = r.get(8)?;
            // A REQUEST WHOSE CLOCK SPANS A RESTART IS NOT A SLOW REQUEST (AF-186).
            //
            // `latency_ms` is wall time from arrival to completion, so a request
            // that arrived before the serving process started measured the
            // OUTAGE. autofix stopped counting these in AF-175; this endpoint —
            // the one a HUMAN opens — still did, and on 2026-08-24 the daily
            // sweep's slow_outliers was six of them at 33-58s, completing 5s
            // apart with latencies falling by exactly 5s. That is one dashboard
            // poll draining across a restart, and /api/board's real p50 in the
            // same window is 0.3ms.
            //
            // The predicate is IMPORTED from autofix rather than re-derived
            // here. Two spellings of one rule is how the outlier path kept the
            // wrong one for a day after the p95 path was fixed.
            if crate::runtime_jobs::autofix::spans_own_restart(ts, latency_ms, row_boot, proc_boot)
            {
                spanned += 1;
                *spanned_by_family.entry(family.clone()).or_insert(0u64) += 1;
                continue;
            }
            oldest_ts = Some(oldest_ts.map_or(ts, |prev: f64| prev.min(ts)));
            let f = fams.entry(family).or_insert_with(|| FamAcc {
                latencies: Vec::new(),
                error_count: 0,
                proxy_count: 0,
                origins: Default::default(),
                workers: Default::default(),
                clients: Default::default(),
            });
            f.latencies.push(latency_ms);
            if status >= 400 {
                f.error_count += 1;
            }
            // The table carries BOTH origins (AF-36, log-sweep.md):
            // `python-proxy` alone is the strangler-fig hop that must trend
            // to zero; `python` rows are the OTHER origin's own traffic, so
            // counting them as "proxied" would fake a cutover regression.
            // The full breakdown rides in `origins`.
            if answered_by == "python-proxy" {
                f.proxy_count += 1;
            }
            *f.origins.entry(answered_by).or_insert(0) += 1;
            if let Some(w) = worker.filter(|w| !w.is_empty()) {
                f.workers.insert(w);
            }
            f.clients.insert(client_identity(
                amux_session.as_deref().unwrap_or(""),
                client_ip.as_deref().unwrap_or(""),
            ));
        }
        Ok(())
    })();
    if let Err(e) = res {
        return internal(e);
    }

    // Percentiles + the outlier pass. Outlier rows are re-read per family
    // (indexed on (family, ts)) so the first pass never has to hold whole
    // rows — only latency vectors — in memory.
    let mut fam_rows: Vec<(String, Value, f64)> = Vec::new(); // (family, json, p50)
    let mut outliers: Vec<(f64, Value)> = Vec::new(); // (ratio, row)
    let mut total_count = 0u64;
    let mut total_errors = 0u64;
    let mut total_proxy = 0u64;
    let mut all_workers: std::collections::BTreeSet<String> = Default::default();
    let mut all_clients: std::collections::BTreeSet<String> = Default::default();
    let mut all_origins: std::collections::BTreeMap<String, u64> = Default::default();
    for (family, mut acc) in fams {
        acc.latencies
            .sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = acc.latencies.len();
        let p50 = percentile_sorted(&acc.latencies, 0.50);
        let p95 = percentile_sorted(&acc.latencies, 0.95);
        let max = acc.latencies.last().copied().unwrap_or(0.0);
        total_count += n as u64;
        total_errors += acc.error_count;
        total_proxy += acc.proxy_count;
        for (origin, c) in &acc.origins {
            *all_origins.entry(origin.clone()).or_insert(0) += c;
        }
        all_workers.extend(acc.workers.iter().cloned());
        all_clients.extend(acc.clients.iter().cloned());
        #[allow(clippy::cast_precision_loss)]
        let error_rate = if n == 0 {
            0.0
        } else {
            acc.error_count as f64 / n as f64
        };
        fam_rows.push((
            family.clone(),
            json!({
                "family": family,
                "count": n,
                "p50_ms": round2(p50), "p95_ms": round2(p95), "max_ms": round2(max),
                "error_count": acc.error_count,
                "error_rate": round4(error_rate),
                // Zero is the healthy answer and it is PUBLISHED (AF-186/AF-180).
                // Silence would be indistinguishable from "the exclusion is not
                // wired in", which is the defect this endpoint had.
                "restart_spanning_excluded": spanned_by_family.get(&family).copied().unwrap_or(0),
                "proxy_count": acc.proxy_count,
                "origins": acc.origins,
                "distinct_workers": acc.workers.len(),
                "distinct_clients": acc.clients.len(),
            }),
            p50,
        ));
        // Outliers: > 5x family p50. Re-query capped per family, merged and
        // re-capped globally by ratio.
        if p50 > 0.0 {
            let threshold = 5.0 * p50;
            let r = (|| -> rusqlite::Result<()> {
                let mut stmt = conn.prepare_cached(
                    "SELECT ts, method, path, status, latency_ms, worker, boot_at, \
                            amux_session, client_ip \
                     FROM _amux_request_log \
                     WHERE family = ?1 AND ts >= ?2 AND latency_ms > ?3 \
                     ORDER BY latency_ms DESC LIMIT ?4",
                )?;
                let mut rows = stmt.query(rusqlite::params![
                    family,
                    cutoff,
                    threshold,
                    OUTLIER_CAP as i64
                ])?;
                while let Some(r) = rows.next()? {
                    let ts: f64 = r.get(0)?;
                    let method: String = r.get(1)?;
                    let path: String = r.get(2)?;
                    let status: i64 = r.get(3)?;
                    let latency_ms: f64 = r.get(4)?;
                    let worker: Option<String> = r.get(5)?;
                    let row_boot: Option<f64> = r.get(6)?;
                    let amux_session: Option<String> = r.get(7)?;
                    let client_ip: Option<String> = r.get(8)?;
                    // The same exclusion as the first pass (AF-186). Applied
                    // here TOO rather than relying on the pass above, because
                    // this is a separate re-read: on 2026-08-24 the outlier
                    // list was six restart-spanning rows at 33-58s while the
                    // family p50 was 0.3ms, and the p95 path had already been
                    // fixed in autofix while this one had not. Two scans, one
                    // rule — the second scan is exactly where the rule got lost
                    // last time.
                    if crate::runtime_jobs::autofix::spans_own_restart(
                        ts, latency_ms, row_boot, proc_boot,
                    ) {
                        continue;
                    }
                    outliers.push((
                        latency_ms / p50,
                        json!({
                            "ts": ts, "when": local_when(ts), "method": method, "path": path,
                            "status": status, "latency_ms": round2(latency_ms),
                            "family": family, "family_p50_ms": round2(p50),
                            "ratio": round2(latency_ms / p50), "worker": worker,
                            // WHO MADE THE CALL (AF-260). The row already carries
                            // `amux_session` and `client_ip` — this list shipped
                            // neither, so the one question you ask of a latency
                            // outlier could not be answered from it. Only `worker`
                            // was here, and the sweep contract says in as many
                            // words: "Attribute on `amux_session` ONLY. Never fall
                            // back to `worker`" — because `worker` is PATH-derived,
                            // so it is null for every /api/board row and names the
                            // SUBJECT rather than the caller for /api/sessions/{n}.
                            //
                            // Measured on the 2026-08-27 sweep: all 20 outliers
                            // reported worker=null, including five /api/board GETs
                            // at 24-32s inside one 90-second window. The cluster is
                            // real and it is still unattributed.
                            "amux_session": amux_session, "client_ip": client_ip,
                            // AMUX-3647: how far into its own process's life this
                            // request ARRIVED. A row a few seconds in was competing
                            // with a cold cache, migrations and ~15 background
                            // loops, and until 2026-08-24 rows like that were
                            // deleted from this list by latency arithmetic that
                            // claimed to be a restart filter. Reported rather than
                            // hidden, so the reader makes that call with the number
                            // in front of them. NULL means the row predates
                            // migration 0030.
                            "since_boot_s": row_boot.map(|b| round2(ts - b)),
                        }),
                    ));
                }
                Ok(())
            })();
            if let Err(e) = r {
                return internal(e);
            }
        }
    }
    fam_rows.sort_by(|a, b| {
        let ca = a.1["count"].as_u64().unwrap_or(0);
        let cb = b.1["count"].as_u64().unwrap_or(0);
        cb.cmp(&ca)
    });
    outliers.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    outliers.truncate(OUTLIER_CAP);

    let now = unix_now();
    let actual_window_h = oldest_ts.map(|ots| (now - ots) / 3600.0);
    // AF-320. `window_rows` is the true pre-sample population, which is exactly
    // the n_considered this contract asks for: a families list that comes back
    // empty over 0 rows and over 40,000 rows are different answers.
    Json(crate::api::measured::measured(
        json!({
        "since_h": since_h,
        "actual_window_h": actual_window_h.map(round2),
        "oldest_row_ts": oldest_ts,
        "oldest_row_local": oldest_ts.map(local_when),
        "window_start": cutoff, "window_start_local": local_when(cutoff),
        "generated_at": now,
        "percentile_method": "nearest-rank: value at 1-based rank ceil(q*n) of the window's \
                              sorted per-family latencies (always an observed latency, \
                              never interpolated)",
        // TRUNCATED and SAMPLED are different facts and must not be conflated
        // (AF-261). `scan_truncated` keeps its meaning — the answer covers LESS
        // than you asked for — and is now FALSE while sampling, because a
        // sampled read covers the whole window. That is the point of the
        // change: `actual_window_h` becomes the window that was asked for, so
        // the trailing norm is a norm again.
        "scan_truncated": stride == 1 && scanned >= ANALYZE_SCAN_CAP,
        // Every family `count` below is the number of rows USED. When sampling,
        // that is 1 in `sample_stride` of the real traffic — stated here rather
        // than left to be inferred, because a sampled count read as a volume is
        // exactly the wrong-by-a-constant-factor error this endpoint exists to
        // prevent. `window_rows` is the true pre-sample count for the window.
        "sampled": sampled,
        "sample_stride": stride,
        "window_rows": window_rows,
        // Past this many days only writes, failures, slow requests and workers'
        // own requests are left, so a longer window is not a traffic norm.
        "routine_reads_kept_days": routine_days_config().min(retain_days_config()),
        "sampling_note": if sampled {
            "counts below are SAMPLED (1 in `sample_stride`); multiply by              `sample_stride` for volume, or read `window_rows` for the window total.              Percentiles are unbiased under uniform sampling; a family whose sampled              count is small is not a reliable percentile — the contract's n<20 rule              applies to the SAMPLED count."
        } else { "" },
        "families": fam_rows.into_iter().map(|(_, v, _)| v).collect::<Vec<_>>(),
        "totals": {
            "count": total_count,
            "error_count": total_errors,
            "proxy_count": total_proxy,
            "origins": all_origins,
            "distinct_workers": all_workers.len(),
            "distinct_clients": all_clients.len(),
            // How many rows the restart exclusion removed from every number
            // above (AF-186). `count` is post-exclusion, so a reader comparing
            // it to raw traffic needs this to reconcile — and a zero says the
            // exclusion RAN, where its absence would say nothing at all.
            "restart_spanning_excluded": spanned,
        },
        "slow_outliers": outliers.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
        }),
        window_rows as usize,
    ))
    .into_response()
}

/// The methods that COUNT AS WORK for step 5 of the daily sweep. Defined here,
/// once, because the contract's first false positive was a lane flagged on 105
/// requests of which 103 were GETs (AF-34): reading the board and peeking at
/// lanes is not silent work, and under the old wording every idle observer
/// looked guilty. A caller who re-types this list can drop a verb and get a
/// quieter answer that looks the same.
const MUTATING_METHODS: &[&str] = &["POST", "PATCH", "PUT", "DELETE"];

/// The most sessions `/api/logs/writers` will return. Not a scan cap — the
/// aggregate below reads the whole window — but the list still has to end
/// somewhere, and `scan_truncated` is computed FROM this rather than written as
/// a constant `false`. A hardcoded completeness field cannot disagree with the
/// run, which is the shape ethos rule 4 is about.
const WRITERS_CAP: usize = 500;

/// GET /api/logs/writers?since_h=24 — which sessions performed MUTATING writes
/// in the window, over the WHOLE window.
///
/// Step 5 of the daily sweep ("worker traffic with no board trace",
/// docs/rust-migration/log-sweep.md) used to answer this by pulling
/// `GET /api/logs?since=$SINCE&limit=2000` and grouping the page by hand. That
/// query is correct and has stopped being sufficient: measured 2026-09-04, one
/// 2000-row page covered **0.85 hours of the 24 it was characterising** —
/// 0.5% of 417,852 matched rows. The set of sessions it yielded was the set
/// that happened to be writing in the last fifty minutes, and the step's output
/// is an accusation the contract itself calls "the expensive kind".
///
/// A `method=` filter on the page was the obvious cheaper fix and it does not
/// work. It rests on mutating rows being a small share of traffic; they are
/// 41.6% (8,314 of 20,000 sampled across 7.19h — 37.2% POST, 4.4% PATCH, no
/// PUT or DELETE at all). Filtering buys ~2.4x on a step that needs ~33x, so
/// one page would reach 1.7h of 24 while the card closed as fixed. That is the
/// same defect one volume-doubling later, with a closed card telling the next
/// sweep not to re-check.
///
/// So the grouping moves to SQL, where there is no page to be a slice of. The
/// three rules step 5 accumulated from its own false positives become
/// properties of this handler instead of instructions a reader re-applies each
/// morning:
///
/// - **Mutating methods only** ([`MUTATING_METHODS`], AF-34).
/// - **Attribute on `amux_session`, NEVER fall back to `worker`.** `worker` is
///   PATH-derived (`/api/sessions/{name}/*`), so an unattributed report *about*
///   lane X is tagged `worker=X` and reads as a mutation *by* X. That fallback
///   flagged `mixpeek-security` for 5 requests it never made. This query does
///   not select `worker` at all, so the mistake is not available here.
/// - **Unattributed rows are their own number, not somebody's.** They are
///   `unattributed_mutations`, published beside the list. With ~7,708
///   unattributed reports a day (AF-67) a reader who cannot see that total
///   cannot tell "nobody wrote this" from "nobody was listed".
///
/// What it deliberately does NOT do: the board cross-check. Whether a lane's
/// mutating work has a card is a judgement with three more documented traps of
/// its own (uncapped `done_limit`, no-cards-here means UNKNOWN, and
/// `max(created, updated)`), and it belongs to the reader making the
/// accusation. This endpoint answers the half that was measured wrongly.
async fn writers(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let since_h = since_h_of(&q);
    let cutoff = unix_now() - since_h * 3600.0;

    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return internal(e),
    };

    // The window's TRUE population, all methods. This is `n_considered`: a
    // writers list that comes back empty over 0 rows and over 400,000 rows are
    // different answers, and the list alone cannot tell them apart.
    let (window_rows, oldest_ts): (i64, Option<f64>) = match conn.query_row(
        "SELECT COUNT(*), MIN(ts) FROM _amux_request_log WHERE ts > ?1",
        rusqlite::params![cutoff],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ) {
        Ok(v) => v,
        Err(e) => return internal(e),
    };

    let holes = MUTATING_METHODS
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT COALESCE(NULLIF(amux_session,''),''), method, COUNT(*), MIN(ts), MAX(ts) \
         FROM _amux_request_log \
         WHERE ts > ?1 AND method IN ({holes}) \
         GROUP BY 1, 2"
    );
    let mut params: Vec<rusqlite::types::Value> = vec![cutoff.into()];
    for m in MUTATING_METHODS {
        params.push(rusqlite::types::Value::Text((*m).to_string()));
    }

    // session -> (total, per-method, first_ts, last_ts)
    type Agg = (u64, serde_json::Map<String, Value>, f64, f64);
    let mut by_session: HashMap<String, Agg> = HashMap::new();
    let mut unattributed: u64 = 0;
    let mut mutating_rows: u64 = 0;
    if let Err(e) = (|| -> rusqlite::Result<()> {
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
        while let Some(r) = rows.next()? {
            let sess: String = r.get(0)?;
            let method: String = r.get(1)?;
            let n: i64 = r.get(2)?;
            let first: f64 = r.get(3)?;
            let last: f64 = r.get(4)?;
            let n = n.max(0) as u64;
            mutating_rows += n;
            if sess.is_empty() {
                unattributed += n;
                continue;
            }
            let e = by_session
                .entry(sess)
                .or_insert_with(|| (0, serde_json::Map::new(), f64::MAX, f64::MIN));
            e.0 += n;
            e.1.insert(method, json!(n));
            e.2 = e.2.min(first);
            e.3 = e.3.max(last);
        }
        Ok(())
    })() {
        return internal(anyhow::Error::from(e));
    }

    let distinct_writers = by_session.len();
    let mut list: Vec<Value> = by_session
        .into_iter()
        .map(|(sess, (total, methods, first, last))| {
            json!({
                "amux_session": sess,
                "mutations": total,
                "methods": methods,
                "first_ts": first,
                "first_local": local_when(first),
                "last_ts": last,
                "last_local": local_when(last),
            })
        })
        .collect();
    list.sort_by(|a, b| {
        let (ca, cb) = (
            a["mutations"].as_u64().unwrap_or(0),
            b["mutations"].as_u64().unwrap_or(0),
        );
        cb.cmp(&ca).then_with(|| {
            a["amux_session"]
                .as_str()
                .unwrap_or("")
                .cmp(b["amux_session"].as_str().unwrap_or(""))
        })
    });
    let truncated = list.len() > WRITERS_CAP;
    list.truncate(WRITERS_CAP);

    let now = unix_now();
    Json(crate::api::measured::measured(
        json!({
            "since_h": since_h,
            // The window the rows ACTUALLY cover. `scan_truncated: false` over
            // six hours of a store that only holds six hours is a complete
            // answer to a smaller question, and only this field says which.
            "actual_window_h": oldest_ts.map(|o| round2((now - o) / 3600.0)),
            "oldest_row_ts": oldest_ts,
            "oldest_row_local": oldest_ts.map(local_when),
            "window_start": cutoff,
            "window_start_local": local_when(cutoff),
            "generated_at": now,
            // Computed from the list, not asserted. The aggregate reads the
            // whole window, so the only way this answer can be partial is more
            // than WRITERS_CAP distinct sessions.
            "scan_truncated": truncated,
            // The population `writers` is drawn from, distinct from
            // `n_considered` (all methods). Both are needed: an empty list over
            // 0 mutating rows in a busy window means the fleet only read.
            "mutating_rows": mutating_rows,
            "mutating_methods": MUTATING_METHODS,
            "distinct_writers": distinct_writers,
            // NOT assigned to anyone. See the doc comment: borrowing `worker`
            // for these is the specific mistake that produced a false
            // accusation, so the number is published unowned instead.
            "unattributed_mutations": unattributed,
            "attribution": "amux_session only; `worker` is path-derived and is never \
                            used here (a report ABOUT a lane is not a write BY it)",
            "writers": list,
        }),
        window_rows.max(0) as usize,
    ))
    .into_response()
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// GET /api/debug/routes — the ROUTE_TABLE as JSON, so "is X routed, with
/// which methods" is a GET, not a grep over mod.rs + every module. Owner
/// (native|proxied) derives from the boundary registry, the same source
/// /api/debug/boundary serves. Mounted in mod.rs next to its debug siblings;
/// public for the same reason boundary is (route names only, nothing secret).
/// Every family claimed by a NAMED tab. `http` is the complement of this set,
/// so the two definitions cannot disagree about what "everything else" means.
const NAMED_CATEGORY_FAMILIES: &[&str] = &[
    "/api/board",
    "/api/board-lifecycle",
    "/api/schedules",
    "/api/cal-events",
    "/api/calendar",
    "/api/sessions",
    "/api/workers",
    "/api/sessions-git",
    "/api/channels",
    "/api/memory",
    "/api/memories",
    "/api/scope",
    "/api/notes",
    "/api/fs",
    "/api/file",
    "/api/files",
    "/api/upload",
    "/api/uploads",
    "/api/library",
];

/// The families a tab selects. Empty for `http`, which is the complement.
///
/// Derived from [`category_of`] rather than written twice — a second list would
/// drift, and then the tab would show rows whose own `category` field disagreed
/// with the tab they arrived under.
fn families_for_category(cat: &str) -> Vec<&'static str> {
    if cat == "http" {
        return Vec::new();
    }
    NAMED_CATEGORY_FAMILIES
        .iter()
        .copied()
        .filter(|f| category_of(f) == cat)
        .collect()
}

/// Which Logs tab a request belongs to.
///
/// The tabs are a HUMAN grouping ("show me board activity"), not a URL prefix,
/// so this maps families onto them rather than exposing the family list raw —
/// a tab per API family would be 49 tabs.
///
/// Anything unmapped stays "http": an honest catch-all beats inventing a
/// category, and the All tab shows it regardless.
fn category_of(family: &str) -> &'static str {
    match family {
        "/api/board"
        | "/api/board-lifecycle"
        | "/api/schedules"
        | "/api/cal-events"
        | "/api/calendar" => "board",
        "/api/sessions" | "/api/workers" | "/api/sessions-git" | "/api/channels" => "session",
        "/api/memory" | "/api/memories" | "/api/scope" | "/api/notes" => "memory",
        "/api/fs" | "/api/file" | "/api/files" | "/api/upload" | "/api/uploads"
        | "/api/library" => "files",
        _ => "http",
    }
}

pub async fn debug_routes() -> axum::Json<Value> {
    let proxied = |path: &str| {
        super::py_proxy::PROXIED_FAMILIES.iter().any(|f| {
            path == f.family
                || (path.starts_with(f.family) && path[f.family.len()..].starts_with('/'))
        })
    };
    // AF-320: the population here is the route table itself, so a truncated or
    // empty listing is readable as such rather than as "the server mounts
    // nothing".
    axum::Json(crate::api::measured::measured(
        json!({
        "count": ROUTE_TABLE.len(),
        "routes": ROUTE_TABLE.iter().map(|e| json!({
            "family": family_of(e.path),
            "path": e.path,
            "methods": e.methods,
            "owner": if proxied(e.path) { "proxied" } else { "native" },
        })).collect::<Vec<_>>(),
        "notes": {
            "any": "methods [\"*\"] = the route accepts every method (axum any())",
            "catchall": "paths NOT listed here: GET answers the SPA shell (non-API) or JSON \
                         404 (/api/*); any other method answers 405 from the GET-only \
                         catch-all — a 405 on an unlisted path means UNKNOWN PATH, not \
                         wrong method",
            "excluded": "module-internal deliberate-404 catch-alls and the SPA shell are \
                         not capabilities and not listed",
            "source": "ROUTE_TABLE in crates/amux-server/src/api/request_log.rs — kept \
                       honest both directions by tests/route_table.rs against the real \
                       router composition",
        },
        }),
        ROUTE_TABLE.len(),
    ))
}

// ---------------------------------------------------------------------------
// Tests — temp DBs only; the middleware is exercised through the SHIPPED
// wiring (layer_with), not a paraphrase of it (ethos rule 7).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {

    #[test]
    fn a_credential_in_a_query_string_is_never_stored_or_served() {
        let q = "_token=Abc-123_xyz&since=5&code=one-time&path=%2Ftmp%2Fa&state=s1&Token=T";
        let out = super::redact_secrets(q);
        for secret in ["Abc-123_xyz", "one-time", "s1", "=T"] {
            assert!(!out.contains(secret), "{secret} survived: {out}");
        }
        assert!(out.contains("_token=[redacted]") && out.contains("since=5") && out.contains("path=%2Ftmp%2Fa"), "{out}");
        // A row written before redaction is served without the value.
        let meta = serde_json::json!({"query": "x=1&_token=Abc"}).to_string();
        let served = super::redact_secrets(&meta);
        assert!(!served.contains("Abc") && served.contains("x=1"), "{served}");
        // A key that merely ends in a secret name is left alone.
        assert_eq!(super::redact_secrets("monkey=1&postcode=2"), "monkey=1&postcode=2");
        // Idempotent.
        assert_eq!(super::redact_secrets(&out), out);
    }
    /// AMUX-3573, from the live specimen rather than a constructed one.
    ///
    /// The SPA called `/api/board/gate?item=...` and `/api/board/{id}` matched
    /// it, so every routing check passed while the handler 404'd looking for a
    /// card named "gate". The fix is to keep the LITERAL that landed in the
    /// param slot, because the normalized target is identical for a collision
    /// and for a record that is genuinely gone.
    ///
    /// The controls carry the weight. A wildcard tail must be skipped (it
    /// swallows several segments and a half-matched literal reads as a
    /// collision that is not one), and a path with no param must yield nothing
    /// at all — otherwise the detector fires on every 404 in the system.
    #[test]
    fn param_literals_keep_the_value_that_a_normalized_target_throws_away() {
        // The specimen: "gate" is what makes this diagnosable at all.
        let lits = super::param_literals_of("/api/board/gate?item=AMUX-1&status=done");
        assert_eq!(
            lits,
            vec!["gate".to_string()],
            "the param literal must survive normalization"
        );

        // ...and it is exactly what normalize_target discards, which is the
        // whole reason this function exists.
        assert_eq!(
            super::normalize_target("/api/board/gate?item=AMUX-1"),
            super::normalize_target("/api/board/AMUX-9999"),
            "precondition: a collision and a missing card normalize IDENTICALLY, \
             so the group alone cannot tell them apart"
        );

        // A real card id lands in the same slot — the function does not judge,
        // it reports, and the count across a group is what discriminates.
        assert_eq!(
            super::param_literals_of("/api/board/AMUX-9999"),
            vec!["AMUX-9999".to_string()]
        );

        // CONTROL: a wildcard tail is skipped rather than half-reported.
        for p in ["/api/sessions/amux/peek", "/api/sessions/amux/send"] {
            let l = super::param_literals_of(p);
            assert!(
                !l.iter().any(|s| s == "peek" || s == "send"),
                "a {{*wildcard}} segment must not be reported as a param literal ({p} -> {l:?})"
            );
        }
    }

    /// `normalize_target_verb` splits a wildcard by verb WITHOUT fragmenting
    /// per id (AMUX-3869).
    ///
    /// The two failure modes pull in opposite directions and both are here.
    /// Refine too little and `send` keeps sharing a latency baseline with
    /// `peek`, which is the bug. Refine too much and `GET /{*path}` (the SPA
    /// shell) mints one target per URL, so the request log grows a target per
    /// visitor and the rollups stop meaning anything.
    #[test]
    fn normalize_target_verb_splits_by_verb_but_never_by_id() {
        use super::{normalize_target, normalize_target_verb as nv};

        // THE POINT: one wildcard route, distinct targets per verb.
        assert_eq!(nv("/api/sessions/amux/send"), "/api/sessions/{name}/send");
        assert_eq!(
            nv("/api/sessions/gtm-ticker/send"),
            "/api/sessions/{name}/send"
        );
        assert_eq!(nv("/api/sessions/amux/peek"), "/api/sessions/{name}/peek");
        assert_ne!(nv("/api/sessions/amux/send"), nv("/api/sessions/amux/peek"));

        // The lane name still folds. Splitting by VERB must not reintroduce a
        // target per session, which is what `normalize_target` exists to stop.
        assert_eq!(nv("/api/sessions/a/send"), nv("/api/sessions/b/send"));

        // A query string is not a path segment and must not ride along.
        assert_eq!(
            nv("/api/sessions/amux/peek?lines=200"),
            "/api/sessions/{name}/peek"
        );

        // NON-WILDCARD ROUTES ARE UNTOUCHED: this is a strictly additive axis,
        // so everything else must agree with `normalize_target` exactly.
        for p in ["/api/board/AMUX-9999", "/api/health", "/api/sessions"] {
            assert_eq!(
                nv(p),
                normalize_target(p),
                "non-wildcard target changed for {p}"
            );
        }

        // THE CARDINALITY GUARD. An id-shaped tail refuses to refine, so a
        // wildcard route carrying ids collapses instead of exploding into one
        // target per id.
        //
        // Specimen chosen so it actually reaches the wildcard branch: an
        // earlier version used `/api/fs/12345`, which never gets there because
        // `best_route` does not match it and `normalize_target`'s fallback
        // collapse returns `/api/fs/{id}`. The guard held; the assertion about
        // HOW was testing a path the code had not taken.
        let a = nv("/api/sessions/amux/12345");
        let b = nv("/api/sessions/amux/67890");
        assert_eq!(
            a, b,
            "id-shaped wildcard tails must not each become their own target"
        );
        assert_eq!(
            a,
            normalize_target("/api/sessions/amux/12345"),
            "an id-shaped tail must leave the target exactly as normalize_target had it: {a}"
        );

        // CONTROL: a fully-static routed path has no literals, so the detector
        // is silent on the majority of traffic instead of flagging all of it.
        assert!(
            super::param_literals_of("/api/board/contract").is_empty(),
            "a static route has no param slot and must yield nothing"
        );
    }

    /// AF-116: ROUTE_TABLE is hand-maintained beside the mounts, so it drifts
    /// exactly the way the MIGRATIONS array did (AF-99: a .sql on disk was
    /// never registered; the fix was a check that fails when the two
    /// disagree). /api/connectors/accounts was mounted and answering 200
    /// while absent here — so /api/debug/routes under-reported ("routing
    /// questions are answered there, never by a grep") and
    /// route.callers_have_routes filed a FALSE failure against a live route,
    /// which trains readers to skim past the 8 real ones next to it.
    ///
    /// WHAT THIS COVERS THAT THE WALK DOES NOT, which is the only reason to
    /// keep it now that `every_directly_routed_api_path_is_in_the_table`
    /// (tests/route_table.rs) follows `.nest()`/`.merge()` and is strictly the
    /// better instrument for anything mounted. That walk starts at
    /// `api/mod.rs` and follows composition, so it can only reach a module the
    /// composition names. This one READS THE FILES — every `.rs` in src/api,
    /// mounted or not — so it still speaks for a module the walk cannot arrive
    /// at, and for a mount shape nobody has taught the walk to follow yet.
    /// Keeping both is deliberate: two instruments on different axes
    /// disagreeing is how the gmail asymmetry (AMUX-2883) was found at all.
    ///
    /// WHAT IT DOES NOT COVER — the name used to claim "every absolute route
    /// literal" and this list is why that was too much:
    ///
    /// - **Only a literal spelled at the call site.** The regex wants
    ///   `.route("` followed by a `"/api/..."` string. A path built from a
    ///   const, a `format!`, or a variable is invisible, and so is any mount
    ///   that is not spelled `.route(`.
    /// - **Only absolute `/api/` paths.** A nested router mounting `"/{id}"`
    ///   is out of scope by the prefix. Deliberate — the absolute literals are
    ///   where this class bit — but it means the walk is the ONLY check on a
    ///   relative literal.
    /// - **Only source→table.** A ROUTE_TABLE row with no mount behind it is
    ///   not this test's business; `route_table_matches_the_real_router_both_directions`
    ///   holds that direction.
    /// - **Only the shipped half of each file** (`#[cfg(test)]` onward is cut,
    ///   because test modules mount fixture paths like `/api/echo`).
    /// - **Only the top level of src/api.** The scan is a flat `read_dir`, so
    ///   if anyone ever adds a SUBDIRECTORY there its routes are skipped in
    ///   silence — `found_any` below cannot see that, since the 81 files
    ///   beside it keep the probe looking alive. There are no subdirectories
    ///   today, which is exactly why this is written down rather than fixed:
    ///   the day one appears, this is the sentence that says so.
    #[test]
    fn absolute_route_literals_in_api_files_are_tabled_even_if_never_mounted() {
        let api_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/api");
        let re = regex::Regex::new(r#"\.route\(\s*"(/api/[^"]+)""#).unwrap();
        let table: std::collections::BTreeSet<&str> =
            super::ROUTE_TABLE.iter().map(|r| r.path).collect();
        let mut missing = Vec::new();
        let mut found_any = false;
        for entry in std::fs::read_dir(&api_dir).expect("src/api readable") {
            let p = entry.expect("dir entry").path();
            if p.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let src = std::fs::read_to_string(&p).expect("source readable");
            // Test-module routers mount fixture paths (/api/echo, /api/thing)
            // that are never in the production table — scan only the shipped
            // half of each file.
            let src = src.split("#[cfg(test)]").next().unwrap_or(&src);
            for cap in re.captures_iter(src) {
                found_any = true;
                let path = cap.get(1).expect("capture").as_str();
                if !table.contains(path) {
                    missing.push(format!(
                        "{}: {}",
                        p.file_name().unwrap_or_default().to_string_lossy(),
                        path
                    ));
                }
            }
        }
        // The empty-grep trap: an extractor that matched nothing is broken,
        // not vindicated (the invariant's own rule, applied to its guard).
        assert!(
            found_any,
            "no .route(\"/api/...\") literals matched — the probe is broken"
        );
        missing.sort();
        missing.dedup();
        assert!(
            missing.is_empty(),
            "mounted but ABSENT from ROUTE_TABLE — debug/routes will under-report these and \
             route.callers_have_routes will file FALSE failures against them (AF-116):\n{}",
            missing.join("\n")
        );
    }

    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::http::StatusCode; // lib no longer needs it; these tests do

    /// AF-1044: a count past its budget is interrupted and reported as None,
    /// a quick one is exact, and the interrupt never reaches the next statement
    /// on the same connection (the page query that follows in /api/logs).
    #[test]
    fn a_count_past_its_budget_is_interrupted_and_does_not_leak() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let endless = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                       SELECT COUNT(*) FROM (SELECT x FROM c LIMIT 1000000000000)";
        let t0 = std::time::Instant::now();
        let got = count_within(&conn, endless, &[], std::time::Duration::from_millis(100)).unwrap();
        assert_eq!(got, None, "an interrupted count is not a number");
        assert!(t0.elapsed() < std::time::Duration::from_secs(10), "the budget bounds it: {:?}", t0.elapsed());
        let quick = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 1000) SELECT COUNT(*) FROM c";
        assert_eq!(count_within(&conn, quick, &[], std::time::Duration::from_millis(300)).unwrap(), Some(1000));
        // The statement after runs longer than that 300ms budget. A timer left
        // running past the quick count would fire inside it and abort it.
        let long = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 20000000) SELECT COUNT(*) FROM c";
        let t1 = std::time::Instant::now();
        let after: i64 = conn.query_row(long, [], |r| r.get(0)).expect("the next statement is not interrupted");
        assert_eq!(after, 20_000_000);
        assert!(t1.elapsed() > std::time::Duration::from_millis(300), "the after-statement must outlast the budget to test anything: {:?}", t1.elapsed());
    }
    use std::sync::Arc;
    use tower::ServiceExt;

    /// Live-oracle fixture: `GET https://localhost:8822/api/logs?limit=3`
    /// captured 2026-08-09 against the running Python server (build of that
    /// day). One representative ring event verbatim — the KEY SET is the
    /// contract the SPA maps over (app.js:16524-16529).
    const PYTHON_LOGS_FIXTURE: &str = r#"{
        "events": [{
            "ts": 1786315119.485713,
            "type": "http",
            "action": "get",
            "target": "/api/sessions/mixpeek-autopilot/peek",
            "session": "",
            "detail": "",
            "status": 304,
            "ip": "127.0.0.1",
            "actor": "",
            "req": "",
            "resp": "",
            "method": "GET",
            "ms": 376
        }],
        "count": 1
    }"#;

    /// `GET https://localhost:8822/api/logs/raw?lines=3`, same capture:
    /// {"lines": ["2026-08-09 18:38:39 [127.0.0.1] GET /api/... 304 377ms",
    /// ...], "total": 334708}.
    const PYTHON_RAW_KEYS: &[&str] = &["lines", "total"];

    fn store() -> (Arc<crate::db::Store>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let s = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        (Arc::new(s), dir)
    }

    fn state(store: Arc<crate::db::Store>) -> AppState {
        AppState {
            store,
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    /// A tiny app behind the SHIPPED layer wiring: routes that let each test
    /// provoke exactly one property (proxy stamp, slow handler, big body,
    /// error body).
    fn test_app(logger: RequestLogger) -> Router {
        let inner: Router = Router::new()
            .route(
                "/api/sessions/{name}/peek",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                    ([("x-amux-answered-by", "python-proxy")], "ok")
                }),
            )
            .route(
                "/api/echo",
                axum::routing::post(|b: axum::body::Bytes| async move { format!("{}", b.len()) })
                    .layer(axum::extract::DefaultBodyLimit::disable()),
            )
            .route(
                "/api/fail",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "E".repeat(10_000)) }),
            )
            .route("/api/board", get(|| async { "[]" }));
        layer_with(inner, logger)
    }

    async fn hit(app: &Router, req: HttpRequest<Body>) -> (StatusCode, Vec<u8>) {
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, body.to_vec())
    }

    /// Poll until the async writer has landed `n` rows (the channel is
    /// deliberately out-of-band; tests wait on the DB, the source of truth).
    async fn wait_rows(store: &crate::db::Store, n: i64) -> i64 {
        for _ in 0..200 {
            let c = store.read().unwrap();
            let got: i64 = c
                .query_row("SELECT COUNT(*) FROM _amux_request_log", [], |r| r.get(0))
                .unwrap();
            if got >= n {
                return got;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let c = store.read().unwrap();
        c.query_row("SELECT COUNT(*) FROM _amux_request_log", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn derivations_worker_and_family() {
        assert_eq!(
            worker_of("/api/sessions/amux/peek", ""),
            Some("amux".into())
        );
        assert_eq!(
            worker_of("/api/sessions/my%20w/send", ""),
            Some("my w".into())
        );
        assert_eq!(
            worker_of("/api/workers/wrk_01ABC/status", ""),
            Some("wrk_01ABC".into())
        );
        assert_eq!(
            worker_of("/api/workers/wrk_01ABC", ""),
            Some("wrk_01ABC".into())
        );
        assert_eq!(worker_of("/api/sessions", ""), None);
        assert_eq!(worker_of("/api/board/AMUX-1", ""), None);
        // /api/sessions/self resolves through its query param, never "self".
        assert_eq!(
            worker_of("/api/sessions/self", "session=amux"),
            Some("amux".into())
        );
        assert_eq!(worker_of("/api/sessions/self", ""), None);

        assert_eq!(family_of("/api/board/AMUX-1"), "/api/board");
        assert_eq!(family_of("/api/sessions/amux/peek"), "/api/sessions");
        assert_eq!(family_of("/api/calendar.ics"), "/api/calendar.ics");
        // Registry miss (python-only path): first two segments.
        assert_eq!(family_of("/api/git/staged-guard"), "/api/git");
    }

    #[tokio::test]
    async fn request_becomes_row_with_attribution_latency_and_answered_by() {
        let (store, _dir) = store();
        let app = test_app(RequestLogger::spawn_with(store.clone(), 14.0, 1_000_000));
        let (st, _) = hit(
            &app,
            HttpRequest::builder()
                .uri("/api/sessions/w1/peek?lines=600")
                .header("x-amux-session", "caller-lane")
                .header("user-agent", "test-agent")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(wait_rows(&store, 1).await, 1);
        let c = store.read().unwrap();
        let (path, family, worker, sess, status, latency, answered, meta): (
            String, String, Option<String>, String, i64, f64, String, Option<String>,
        ) = c
            .query_row(
                "SELECT path, family, worker, amux_session, status, latency_ms, answered_by, req_meta \
                 FROM _amux_request_log",
                [],
                |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
                },
            )
            .unwrap();
        assert_eq!(path, "/api/sessions/w1/peek");
        assert_eq!(family, "/api/sessions");
        assert_eq!(
            worker.as_deref(),
            Some("w1"),
            "worker attribution from path"
        );
        assert_eq!(sess, "caller-lane");
        assert_eq!(status, 200);
        assert!(latency >= 10.0, "handler sleeps 15ms; measured {latency}ms");
        assert_eq!(
            answered, "python-proxy",
            "x-amux-answered-by response header"
        );
        let meta: Value = serde_json::from_str(&meta.unwrap()).unwrap();
        assert_eq!(meta["query"], "lines=600");
    }

    #[tokio::test]
    async fn a_25mb_body_never_lands_in_the_log() {
        let (store, _dir) = store();
        let app = test_app(RequestLogger::spawn_with(store.clone(), 14.0, 1_000_000));
        let big = vec![b'a'; 25 * 1024 * 1024];
        let (st, body) = hit(
            &app,
            HttpRequest::builder()
                .method("POST")
                .uri("/api/echo")
                .header("content-type", "application/octet-stream")
                .header("content-length", big.len().to_string())
                .body(Body::from(big.clone()))
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            body,
            format!("{}", big.len()).into_bytes(),
            "handler saw the full body"
        );
        assert_eq!(wait_rows(&store, 1).await, 1);
        let c = store.read().unwrap();
        let (req_bytes, err_body, meta_len, row_bytes): (i64, Option<String>, i64, i64) = c
            .query_row(
                "SELECT req_bytes, error_body, LENGTH(COALESCE(req_meta,'')), \
                        LENGTH(COALESCE(path,''))+LENGTH(COALESCE(user_agent,''))+\
                        LENGTH(COALESCE(req_meta,''))+LENGTH(COALESCE(error_body,'')) \
                 FROM _amux_request_log",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(req_bytes, 25 * 1024 * 1024, "SIZE is recorded");
        assert_eq!(err_body, None, "success bodies are never captured");
        assert!(meta_len < 700, "req_meta stays capped: {meta_len}");
        assert!(row_bytes < 2000, "whole row stays small: {row_bytes} bytes");
    }

    #[tokio::test]
    async fn error_body_captured_capped_and_response_undamaged() {
        let (store, _dir) = store();
        let app = test_app(RequestLogger::spawn_with(store.clone(), 14.0, 1_000_000));
        let (st, body) = hit(
            &app,
            HttpRequest::builder()
                .uri("/api/fail")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body.len(),
            10_000,
            "client still receives the FULL error body"
        );
        assert_eq!(wait_rows(&store, 1).await, 1);
        let c = store.read().unwrap();
        let (err_body, resp_bytes): (String, i64) = c
            .query_row(
                "SELECT error_body, resp_bytes FROM _amux_request_log",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        // AF-59 changed this contract deliberately: the KEPT payload is still
        // exactly ERROR_BODY_CHARS, but an over-cap body now carries a marker
        // saying so, because a bare truncation is invalid JSON that reads as a
        // malformed response. Assert the kept prefix, not the total length —
        // asserting the total would make the marker's own text load-bearing.
        assert!(
            err_body.starts_with(&"E".repeat(ERROR_BODY_CHARS)),
            "exactly ERROR_BODY_CHARS of payload are kept, unaltered"
        );
        assert!(
            err_body.contains("<truncated by the request log"),
            "an over-cap body must announce the cut: {}",
            &err_body[err_body.len().saturating_sub(140)..]
        );
        assert_eq!(resp_bytes, 10_000, "exact buffered size recorded");
    }

    /// AF-57. Built from the LIVE specimen, not a convenient one: a real 503
    /// `/api/tts` row whose stored `error_body` began `1f ef bf bd` — gzip magic
    /// already mangled by `from_utf8_lossy` — with 875 U+FFFD in ~3.8KB.
    ///
    /// The pre-fix assertion is the load-bearing one. It is not enough to show
    /// the fix decodes; the point is that the OLD path destroyed the bytes
    /// irreversibly, which is why this could not be diagnosed after the fact and
    /// why no amount of care at read time would have recovered it.
    #[test]
    fn a_gzipped_error_body_is_decoded_not_stored_as_mangled_bytes() {
        use std::io::{Read, Write};
        // SIZED LIKE THE REAL ROW (2942 bytes), and that detail is load-bearing.
        // The first fixture here was the one-line JSON below on its own; deflate
        // emits a STORED block for input that small, so the text survived
        // verbatim inside the "compressed" bytes and the assertion below failed.
        // My own broken fixture was not broken — exactly the trap in ethos rule
        // 7 about verifying the specimen you built yourself. A body that really
        // compresses is what the incident had and what this needs.
        let plain_short = br#"{"error":"CDP Page.captureScreenshot timed out after 30s"}"#;
        let mut plain = Vec::new();
        plain.extend_from_slice(br#"{"error":"CDP Page.captureScreenshot timed out after 30s","#);
        plain.extend_from_slice(br#""detail":["#);
        for i in 0..60 {
            plain.extend_from_slice(
                format!(r#"{{"frame":{i},"note":"chrome cdp target detached, retrying"}},"#)
                    .as_bytes(),
            );
        }
        plain.extend_from_slice(b"null]}");
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&plain).unwrap();
        let gz = enc.finish().unwrap();
        assert_eq!(
            &gz[..2],
            b"\x1f\x8b",
            "fixture really is gzip, not a paraphrase of one"
        );
        assert!(
            gz.len() < plain.len(),
            "fixture must ACTUALLY compress, not store literally"
        );

        // THE BUG, reproduced: the old code path, verbatim.
        let old = truncate_chars(&String::from_utf8_lossy(&gz), ERROR_BODY_CHARS);
        assert!(
            old.contains('\u{FFFD}'),
            "pre-fix specimen must actually be mangled or this test proves nothing"
        );
        assert!(
            !old.contains("captureScreenshot"),
            "pre-fix specimen must NOT contain the error text — that is the whole defect"
        );
        assert!(
            flate2::read::GzDecoder::new(old.as_bytes())
                .read_to_end(&mut Vec::new())
                .is_err(),
            "the lossy conversion must be IRREVERSIBLE — if this could be re-decoded, \
             the incident would have been recoverable and the fix merely cosmetic"
        );

        // THE FIX.
        let got = decoded_error_body(&gz, "gzip");
        assert!(
            got.contains("captureScreenshot timed out"),
            "gzip body must decode: {got}"
        );
        assert!(
            !got.contains('\u{FFFD}'),
            "no replacement chars survive: {got}"
        );

        // Uncompressed still works — the guard must not have broken the 90% case.
        assert!(decoded_error_body(plain_short, "").contains("captureScreenshot"));
        assert!(decoded_error_body(plain_short, "identity").contains("captureScreenshot"));

        // Honest failure beats plausible noise: an encoding we cannot decode,
        // and a corrupt stream, both SAY so instead of storing bytes that read
        // like content.
        let br = decoded_error_body(&gz, "br");
        assert!(
            br.contains("br-encoded") && br.contains("cannot decode"),
            "{br}"
        );
        let bad = decoded_error_body(b"\x1f\x8b\x08garbage-not-a-stream", "gzip");
        assert!(
            bad.starts_with("<gzip error body could not be decoded"),
            "{bad}"
        );

        // Case-insensitive: hyper does not promise a canonical casing.
        assert!(decoded_error_body(&gz, "GZIP").contains("captureScreenshot"));

        // AF-59: an over-cap body must SAY it was cut. A bare truncation yields
        // invalid JSON that reads as a malformed response, which is how
        // AMUX-3132 got "fixed" by raising the cap 500 -> 2000 — moving the
        // threshold without changing the failure. Live specimen: 6 of 277
        // bodies in 24h sat exactly at the cap, all unparseable.
        let over = format!(r#"{{"error":"{}"}}"#, "z".repeat(ERROR_BODY_CHARS + 500));
        let cut = decoded_error_body(over.as_bytes(), "");
        assert!(
            cut.contains("<truncated by the request log"),
            "must announce the cut: {}",
            &cut[cut.len() - 120..]
        );
        assert!(
            cut.contains(&format!("kept {ERROR_BODY_CHARS} of")),
            "must name both sizes"
        );
        assert!(
            serde_json::from_str::<serde_json::Value>(&cut).is_err(),
            "still not valid JSON — the marker is honest about that, it does not repair it"
        );
        // A body UNDER the cap must be untouched: no marker, and still parseable.
        let small = decoded_error_body(br#"{"error":"nope"}"#, "");
        assert_eq!(
            small, r#"{"error":"nope"}"#,
            "under-cap bodies must not gain a marker"
        );
        assert!(serde_json::from_str::<serde_json::Value>(&small).is_ok());
    }

    #[tokio::test]
    async fn excluded_paths_never_log_and_everything_else_does() {
        let (store, _dir) = store();
        let app = test_app(RequestLogger::spawn_with(store.clone(), 14.0, 1_000_000));
        for path in [
            "/health",
            "/api/events",
            "/api/debug/boundary",
            "/app.js",
            "/",
        ] {
            let _ = hit(
                &app,
                HttpRequest::builder()
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        }
        // A logged request AFTER the excluded ones: the channel is FIFO, so
        // when this row is visible, any (wrongly) sent earlier row would be
        // too — the absence check cannot pass by racing.
        let _ = hit(
            &app,
            HttpRequest::builder()
                .uri("/api/board")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(wait_rows(&store, 1).await, 1, "exactly the /api/board row");
        let c = store.read().unwrap();
        let path: String = c
            .query_row("SELECT path FROM _amux_request_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(path, "/api/board");
    }

    #[test]
    fn routine_reads_go_early_and_everything_else_keeps_the_full_window() {
        let (store, _dir) = store();
        let now = unix_now();
        store
            .write(move |conn| {
                let put = |days: f64, method: &str, path: &str, status: i64, ms: f64, who: Option<&str>| {
                    conn.execute(
                        "INSERT INTO _amux_request_log (ts, method, path, family, status, latency_ms, amux_session, answered_by) \
                         VALUES (?1, ?2, ?3, '/x', ?4, ?5, ?6, 'native')",
                        rusqlite::params![now - days * 86400.0, method, path, status, ms, who],
                    )
                    .unwrap();
                };
                let paths = |c: &rusqlite::Connection| -> Vec<String> {
                    c.prepare("SELECT path FROM _amux_request_log ORDER BY id").unwrap()
                        .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
                };
                put(10.0, "GET", "poll", 200, 5.0, None);
                put(10.0, "GET", "unchanged", 304, 5.0, Some(""));
                put(10.0, "GET", "worker", 200, 5.0, Some("lane"));
                put(10.0, "GET", "slow", 200, 1000.0, None);
                put(10.0, "GET", "missing", 404, 5.0, None);
                put(10.0, "GET", "moved", 302, 5.0, None);
                put(10.0, "POST", "write", 200, 5.0, None);
                put(9.0, "GET", "poll-9", 200, 5.0, None);
                put(7.0, "GET", "poll-7", 200, 5.0, None);
                let sweep = |days: f64, scan: i64| sweep_routine_reads(conn, now, days, 14.0, scan).unwrap();
                assert_eq!(sweep(14.0, 7), 0, "a window as long as the log's removes nothing");
                assert_eq!(sweep(8.0, 7), 2);
                assert_eq!(paths(conn), ["worker", "slow", "missing", "moved", "write", "poll-9", "poll-7"]);
                // poll-7 is inside the window, so the step holding it waits whole.
                assert_eq!(sweep(8.0, 7), 0);
                assert!(paths(conn).contains(&"poll-9".to_string()));
                // It goes on from where it stopped rather than from the first row.
                assert_eq!(sweep(8.0, 1), 1);
                assert_eq!(paths(conn), ["worker", "slow", "missing", "moved", "write", "poll-7"]);
                // A database that started its ids over is walked from its start.
                conn.execute("UPDATE prefs SET value = '999999' WHERE key = ?1", [ROUTINE_CURSOR_KEY]).unwrap();
                conn.execute("DELETE FROM _amux_request_log", []).unwrap();
                put(10.0, "GET", "again", 200, 5.0, None);
                assert_eq!(sweep(8.0, 7), 1);
                Ok(WriteOutcome { applied: false, events: vec![] })
            })
            .unwrap();
    }

    #[tokio::test]
    async fn retention_sweep_fires_and_deletes_old_rows() {
        let (store, _dir) = store();
        // Pre-plant two ancient rows (90 days old) straight through the
        // writer — the specimen the sweep exists to delete.
        let old_ts = unix_now() - 90.0 * 86400.0;
        store
            .write_async(move |conn| {
                for i in 0..2 {
                    conn.execute(
                        "INSERT INTO _amux_request_log \
                         (ts, method, path, family, status, latency_ms, answered_by) \
                         VALUES (?1, 'GET', ?2, '/api/board', 200, 1.0, 'native')",
                        rusqlite::params![old_ts + f64::from(i), format!("/api/board/old{i}")],
                    )?;
                }
                Ok(WriteOutcome {
                    applied: false,
                    events: vec![],
                })
            })
            .await
            .unwrap();
        // sweep_every=3: the third inserted row triggers the delete.
        let app = test_app(RequestLogger::spawn_with(store.clone(), 14.0, 3));
        for _ in 0..3 {
            let _ = hit(
                &app,
                HttpRequest::builder()
                    .uri("/api/board")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        }
        for _ in 0..200 {
            let c = store.read().unwrap();
            let old_left: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM _amux_request_log WHERE ts < ?1",
                    [unix_now() - 14.0 * 86400.0],
                    |r| r.get(0),
                )
                .unwrap();
            let fresh: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM _amux_request_log WHERE ts > ?1",
                    [unix_now() - 3600.0],
                    |r| r.get(0),
                )
                .unwrap();
            if old_left == 0 && fresh == 3 {
                return; // swept the ancient rows, kept the fresh ones
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("retention sweep did not fire (old rows still present after 5s)");
    }

    #[tokio::test]
    async fn api_logs_matches_python_fixture_shape_and_worker_param_subsets() {
        let (store, _dir) = store();
        let app_state = state(store.clone());
        let logged = test_app(RequestLogger::spawn_with(store.clone(), 14.0, 1_000_000));
        // Two rows: one worker-scoped, one not.
        let _ = hit(
            &logged,
            HttpRequest::builder()
                .uri("/api/sessions/w1/peek")
                .header("x-amux-session", "caller")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let _ = hit(
            &logged,
            HttpRequest::builder()
                .uri("/api/board")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        wait_rows(&store, 2).await;

        let api: Router = Router::new()
            .nest("/api/logs", routes())
            .with_state(app_state);
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs?limit=500")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let ours: Value = serde_json::from_slice(&body).unwrap();
        let fixture: Value = serde_json::from_str(PYTHON_LOGS_FIXTURE).unwrap();
        // Top-level: python's exact keys, present with python's types.
        assert!(ours["events"].is_array());
        assert!(ours["count"].is_number());
        // Event keys: every key python's live ring event carries must be
        // present on our events (the SPA maps over exactly these).
        let py_event = fixture["events"][0].as_object().unwrap();
        let our_event = ours["events"][0].as_object().unwrap();
        for key in py_event.keys() {
            assert!(
                our_event.contains_key(key),
                "python event key {key:?} missing from ours"
            );
        }
        assert_eq!(our_event["type"], "http");
        assert_eq!(our_event["action"], "get");

        // Worker subset: same endpoint, ?worker= filter.
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs?worker=w1")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["count"], 1, "{v}");
        assert_eq!(v["total_matched"], 1);
        assert_eq!(v["events"][0]["worker"], "w1");
        assert_eq!(v["events"][0]["target"], "/api/sessions/w1/peek");

        // `category=board` SELECTS board-family rows. This assertion used to
        // demand an EMPTY array, which pinned the bug the owner reported ("these
        // tabs in the logs dont work"): the handler short-circuited every
        // non-http category to empty, and the test certified it. The seeded row
        // above is a /api/board request, so the honest expectation is that the
        // Board tab finds it.
        let (_, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs?category=board")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        let evs = v["events"].as_array().expect("events array");
        assert!(
            !evs.is_empty(),
            "the Board tab must find a /api/board request: {v}"
        );
        assert!(
            evs.iter().all(|e| e["family"] == "/api/board"),
            "the Board tab must show ONLY board-family rows: {v}"
        );
        assert_eq!(
            evs[0]["category"], "board",
            "the row's own stamp must agree with the tab"
        );

        // A category with no matching traffic is still honestly empty — the
        // half of the old assertion that was always right.
        let (_, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs?category=memory")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v["events"],
            json!([]),
            "no memory traffic seeded, so no rows"
        );

        // STATUS BAND: max_status must BOUND, not be silently dropped (AF-402).
        //
        // The sweep contract's step 4 says "keep status 401/403". A reader who
        // wrote that as `min_status=403&max_status=403` used to get every error
        // in the window back, because unknown params are dropped by design and
        // an ignored filter returns a superset that LOOKS like an answer. On
        // 2026-09-02 it returned 1448 rows, identical to `min_status=401` alone.
        //
        // The two seeded rows are both 200s, so the discrimination is asserted
        // on the direction that can be seeded here: an upper bound that EXCLUDES
        // must return nothing, and one that INCLUDES must return the rows. A
        // dropped param passes the second and fails the first, which is why both
        // are here rather than only the happy one.
        let (_, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs?max_status=199")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v["events"],
            json!([]),
            "max_status=199 must EXCLUDE the seeded 200s; an ignored param returns them: {v}"
        );
        assert_eq!(
            v["total_matched"], 0,
            "total_matched must respect the bound too: {v}"
        );

        let (_, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs?max_status=299")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            !v["events"].as_array().unwrap().is_empty(),
            "max_status=299 must INCLUDE the seeded 200s, or the bound is inverted: {v}"
        );

        // And the band closes from both ends at once, which is the shape the
        // contract actually asks for.
        let (_, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs?min_status=300&max_status=399")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v["events"],
            json!([]),
            "a 3xx band must not match seeded 200s: {v}"
        );
    }

    #[tokio::test]
    async fn api_logs_raw_merges_both_sources_and_labels_them() {
        let (store, _dir) = store();
        // A fake tracing log with an RFC3339-stamped line + a continuation.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("logs")).unwrap();
        std::fs::write(
            home.path().join("logs/server-rs.log"),
            "2026-08-09T18:00:00.000000Z  INFO amux_server: listening\n  continuation line\n",
        )
        .unwrap();
        // One request-log row, newer than the file lines.
        store
            .write_async(|conn| {
                conn.execute(
                    "INSERT INTO _amux_request_log \
                     (ts, method, path, family, status, latency_ms, client_ip, amux_session, worker, answered_by) \
                     VALUES (?1, 'GET', '/api/board', '/api/board', 200, 12.3, '127.0.0.1', 'caller', NULL, 'python-proxy')",
                    [unix_now()],
                )?;
                Ok(WriteOutcome { applied: false, events: vec![] })
            })
            .await
            .unwrap();

        let payload = raw_payload(
            &home.path().join("logs/server-rs.log"),
            300,
            &state(store.clone()),
        )
        .unwrap();
        for key in PYTHON_RAW_KEYS {
            assert!(
                payload.get(*key).is_some(),
                "python raw key {key:?} missing"
            );
        }
        let lines: Vec<String> = payload["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let sources: Vec<String> = payload["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(lines.len(), sources.len(), "sources labels every line");
        assert_eq!(payload["total"], 3, "2 file lines + 1 request-log row");
        assert!(sources.contains(&"server_log".to_string()));
        assert!(sources.contains(&"request_log".to_string()));
        // The request-log line uses python's slog format and is the NEWEST,
        // so it merges last; proxy attribution rides the line.
        let last = lines.last().unwrap();
        assert!(
            last.contains("[127.0.0.1] GET /api/board 200 12ms"),
            "{last}"
        );
        assert!(last.contains("session=caller"), "{last}");
        assert!(last.contains("via=python-proxy"), "{last}");
        assert!(
            regex::Regex::new(r"^\d{4}-\d{2}-\d{2} ")
                .unwrap()
                .is_match(last),
            "python slog date shape so SPA styling applies: {last}"
        );
        // Missing file: python's empty-shape parity, request log still served.
        let empty = raw_payload(Path::new("/nonexistent/nope.log"), 10, &state(store)).unwrap();
        assert_eq!(empty["lines"].as_array().unwrap().len(), 1);
        assert_eq!(empty["total"], 1);
    }

    // -- AMUX-2610: ROUTE_TABLE matching + the analysis endpoints -----------

    #[test]
    fn route_table_matching_and_normalization() {
        // Routed paths normalize to their table pattern.
        assert_eq!(normalize_target("/api/board/AMUX-123"), "/api/board/{id}");
        assert_eq!(
            normalize_target("/api/board/statuses"),
            "/api/board/statuses"
        );
        assert_eq!(
            normalize_target("/api/board/statuses/review"),
            "/api/board/statuses/{sid}"
        );
        assert_eq!(normalize_target("/api/sessions/w1"), "/api/sessions/{name}");
        assert_eq!(
            normalize_target("/api/sessions/w1/peek"),
            "/api/sessions/{name}/{*verb}"
        );
        // matchit semantics: the static segment outranks {action}.
        assert_eq!(
            normalize_target("/api/torrents/g1/file"),
            "/api/torrents/{gid}/file"
        );
        assert_eq!(
            normalize_target("/api/torrents/g1/pause"),
            "/api/torrents/{gid}/{action}"
        );
        // Unrouted paths: conservative collapse — words stay, ids fold.
        assert_eq!(
            normalize_target("/api/sessions-graph"),
            "/api/sessions-graph"
        );
        assert_eq!(normalize_target("/api/stripe/status"), "/api/stripe/status");
        assert_eq!(
            normalize_target("/api/sessions-graph"),
            "/api/sessions-graph"
        );
        assert_eq!(normalize_target("/api/foo/AMUX-9"), "/api/foo/{id}");

        assert_eq!(
            routed_methods_at("/api/board/statuses/review"),
            vec!["PATCH", "DELETE"]
        );
        // Re-pointed from /api/lookup, which became ROUTED in d177625. A
        // fixture that names a real unrouted path is worth keeping accurate
        // rather than deleting — this cell is the "no route at all" case, and
        // it needs a path that genuinely has none.
        assert_eq!(routed_methods_at("/api/sessions-graph"), Vec::<&str>::new());
        assert_eq!(routed_methods_at("/api/scope"), vec!["*"]);
        // No POST at /{gid}/file even though /{gid}/{action} routes POST —
        // the best (static) match wins, exactly as axum dispatches.
        assert_eq!(routed_methods_at("/api/torrents/g1/file"), vec!["GET"]);

        let near = nearest_routes("/api/sessions-graph", 3);
        assert!(near.contains(&"/api/sessions"), "{near:?}");
        assert!(near.len() <= 3);
    }

    #[test]
    fn percentile_is_nearest_rank() {
        let v: Vec<f64> = (1..=10).map(f64::from).collect();
        assert_eq!(percentile_sorted(&v, 0.50), 5.0);
        assert_eq!(percentile_sorted(&v, 0.95), 10.0);
        assert_eq!(percentile_sorted(&[42.0], 0.5), 42.0);
        assert_eq!(percentile_sorted(&[], 0.5), 0.0);
        // n=5: p50 = rank ceil(2.5)=3 -> third value.
        assert_eq!(
            percentile_sorted(&[10.0, 10.0, 10.0, 10.0, 100.0], 0.5),
            10.0
        );
        assert_eq!(
            percentile_sorted(&[10.0, 10.0, 10.0, 10.0, 100.0], 0.95),
            100.0
        );
    }

    /// Seed one request-log row with the columns the analysis endpoints read.
    #[allow(clippy::too_many_arguments)]
    async fn seed(
        store: &crate::db::Store,
        ts: f64,
        method: &str,
        path: &str,
        status: i64,
        latency_ms: f64,
        session: &str,
        answered_by: &str,
        error_body: Option<&str>,
    ) {
        let (method, path, session, answered_by) = (
            method.to_string(),
            path.to_string(),
            session.to_string(),
            answered_by.to_string(),
        );
        let error_body = error_body.map(str::to_string);
        store
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO _amux_request_log \
                     (ts, method, path, family, status, latency_ms, client_ip, \
                      amux_session, worker, answered_by, error_body) \
                     VALUES (?1,?2,?3,?4,?5,?6,'127.0.0.1',?7,NULL,?8,?9)",
                    rusqlite::params![
                        ts,
                        method,
                        path,
                        family_of(&path),
                        status,
                        latency_ms,
                        session,
                        answered_by,
                        error_body
                    ],
                )?;
                Ok(WriteOutcome {
                    applied: false,
                    events: vec![],
                })
            })
            .await
            .unwrap();
    }

    fn logs_api(store: Arc<crate::db::Store>) -> Router {
        Router::new()
            .nest("/api/logs", routes())
            .with_state(state(store))
    }

    /// AF-261 — a window bigger than the cap must be SAMPLED, not truncated.
    ///
    /// The trailing-norm call exists so step 2 of the daily sweep can ask "is
    /// today's p95 out of line". On 2026-08-27 a single day exceeded the cap for
    /// the first time, so `since_h=24` and `since_h=192` returned the SAME
    /// newest 200,000 rows: identical `actual_window_h`, and every family's ratio
    /// exactly 1.00x. The comparator was gone, and "1.00x everywhere" is the most
    /// reassuring output a dead check can produce.
    ///
    /// THE ASSERTION IS ABOUT THE WINDOW, NOT THE ROW COUNT. A test that only
    /// checked "we got <= cap rows back" passes against the truncating version
    /// too — that version returns exactly cap rows and is the bug. What
    /// discriminates is whether the OLDEST row reached is the one the caller
    /// asked for.
    #[tokio::test]
    async fn a_window_larger_than_the_cap_is_sampled_across_it_not_truncated_to_its_newest_end() {
        let (store, _dir) = store();
        let now = unix_now();
        // 60k rows spread evenly over 60 hours, with a cap of 20k for the test.
        // Truncating keeps the newest 20k => the oldest row reached is ~20h ago.
        // Sampling every 3rd row reaches the full 60h.
        // ABOVE the 200k cap on purpose. The first draft of this test seeded
        // 60k, which is UNDER it — stride stayed 1, the sampling branch never
        // ran, and it passed against code that could not sample at all. A test
        // for a cap that never reaches the cap is the purest form of the thing
        // this endpoint exists to catch.
        //
        // At 260k over 60h a truncating read covers 200/260 of the span, so it
        // reaches ~46h and fails the assertion below; a sampled read reaches all
        // 60. That gap is what makes the assertion discriminate.
        const N: i64 = 260_000;
        const SPAN_H: f64 = 60.0;
        store
            .write(move |conn| {
                let mut stmt = conn.prepare(
                    "INSERT INTO _amux_request_log \
                     (ts, method, path, family, status, latency_ms, client_ip, \
                      amux_session, worker, answered_by, error_body) \
                     VALUES (?1,'GET','/api/board','/api/board',200,?2,'127.0.0.1','lane',NULL,'native',NULL)",
                )?;
                for i in 0..N {
                    let frac = i as f64 / N as f64;
                    let ts = now - SPAN_H * 3600.0 * (1.0 - frac);
                    // Latency rises with age so a truncated read has a visibly
                    // different distribution from a sampled one.
                    stmt.execute(rusqlite::params![ts, 1.0 + (1.0 - frac) * 100.0])?;
                }
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .unwrap();

        let api = logs_api(store.clone());
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/stats?since_h=72")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();

        // The window is the whole point: it must reach back across the seeded
        // span, not stop at whatever the newest cap-worth covered.
        let aw = v["actual_window_h"].as_f64().expect("actual_window_h");
        assert!(
            aw > SPAN_H * 0.9,
            "the read must cover the window ASKED for, not its newest slice: \
             actual_window_h {aw} against a {SPAN_H}h span. This is the assertion a \
             truncating implementation fails: {v}"
        );
        // `window_rows` is the TRUE pre-sample count, so a sampled `count` can
        // never be mistaken for the volume.
        assert_eq!(
            v["window_rows"], N,
            "window_rows is the pre-sample truth: {v}"
        );
        // TRUNCATED and SAMPLED are different facts.
        assert_eq!(
            v["scan_truncated"], false,
            "a sampled read covers the window, so it is not truncated: {v}"
        );
        if v["sampled"] == true {
            assert!(v["sample_stride"].as_i64().unwrap_or(0) > 1, "{v}");
            assert!(
                v["sampling_note"]
                    .as_str()
                    .unwrap_or("")
                    .contains("SAMPLED"),
                "a sampled answer must say so in the payload a caller already reads: {v}"
            );
        }
    }

    /// AF-260 — a latency outlier you cannot attribute is half an instrument.
    ///
    /// The list shipped `worker` and nothing else. `worker` is PATH-derived, so it
    /// is NULL for every `/api/board` row and names the SUBJECT rather than the
    /// caller for `/api/sessions/{name}/*`. The sweep contract says it outright —
    /// "Attribute on `amux_session` ONLY. Never fall back to `worker`" — and this
    /// endpoint offered only the field the contract forbids.
    ///
    /// Measured on the 2026-08-27 sweep: all 20 outliers reported worker=null,
    /// among them five /api/board GETs at 24-32s inside one 90-second window. The
    /// cluster is real, and it could not be pinned on a caller.
    ///
    /// The control matters as much as the assertion: a row with NO session must
    /// still say so honestly rather than borrow the worker, because 90% of
    /// /api/sessions traffic is unattributed dashboard polling and a fallback
    /// would label all of it with whatever the path happened to contain.
    #[tokio::test]
    async fn slow_outliers_name_the_caller_not_just_the_path_derived_worker() {
        let (store, _dir) = store();
        let now = unix_now();
        // A fast baseline so p50 is small and the slow rows clear 5x.
        for i in 0..40u32 {
            seed(
                &store,
                now - 300.0 - f64::from(i),
                "GET",
                "/api/board",
                200,
                1.0,
                "",
                "native",
                None,
            )
            .await;
        }
        // Slow, WITH a session. `/api/board` is deliberately a family whose
        // `worker` is always null, which is the case that had no attribution at all.
        seed(
            &store,
            now - 60.0,
            "GET",
            "/api/board",
            200,
            9000.0,
            "mvs-infra",
            "native",
            None,
        )
        .await;
        // Slow, with NO session: the honest-absence control.
        seed(
            &store,
            now - 50.0,
            "GET",
            "/api/board",
            200,
            9500.0,
            "",
            "native",
            None,
        )
        .await;

        let api = logs_api(store.clone());
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/stats?since_h=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let outs = v["slow_outliers"].as_array().expect("slow_outliers");
        assert!(!outs.is_empty(), "the seeded slow rows must appear: {v}");

        let attributed = outs
            .iter()
            .find(|o| {
                o["latency_ms"].as_f64().unwrap_or(0.0) > 8500.0
                    && o["latency_ms"].as_f64().unwrap_or(0.0) < 9200.0
            })
            .expect("the 9000ms row");
        assert_eq!(
            attributed["amux_session"], "mvs-infra",
            "an outlier must name the CALLER; `worker` is path-derived and null here: {attributed}"
        );

        let anon = outs
            .iter()
            .find(|o| o["latency_ms"].as_f64().unwrap_or(0.0) > 9200.0)
            .expect("the 9500ms row");
        assert!(
            anon["amux_session"].is_null() || anon["amux_session"] == "",
            "an unattributed row must say so, never borrow the path-derived worker: {anon}"
        );
    }

    /// AF-253 — the CLASS guard, not another instance.
    ///
    /// @tsukimiya named the shape from outside the fleet: outputs that read the same
    /// whether things are healthy or broken. Measured across the board the same day:
    /// 16 cards, 8 lanes, every one diagnosed and fixed alone — and the FIX is already
    /// an idiom here that six independent authors reinvented (`scan_truncated`,
    /// `actual_window_h`, `truncated`, `page_span_h`, `ran`, `ignored_fields`).
    ///
    /// Their point was that nobody was treating it as a class. This is the narrow,
    /// buildable part of doing so: the three endpoints the DAILY SWEEP publishes
    /// conclusions from must each say whether their measurement was COMPLETE. A wrong
    /// zero here does not mislead one reader, it becomes a published verdict about the
    /// fleet — which is exactly what happened on 2026-08-22, when a truncated norm
    /// turned a 1.07x p95 into a 6.46x "finding" that every guard in the contract would
    /// have passed through.
    ///
    /// SCOPED ON PURPOSE. A general "every instrument declares its completeness" check
    /// needs a definition of "instrument" that decays into a hand-kept list — the thing
    /// that goes stale silently here. This list does not: it is the sweep's own entry
    /// points, maintained because the sweep breaks loudly without them. Adding a fourth
    /// sweep endpoint without a completeness field fails this test.
    #[tokio::test]
    async fn every_sweep_endpoint_says_whether_its_measurement_was_complete() {
        let (store, _dir) = store();
        let now = unix_now();
        for i in 0..3u32 {
            seed(
                &store,
                now - f64::from(i) * 60.0,
                "GET",
                "/api/board",
                500,
                1.0,
                "lane",
                "native",
                Some("{\"error\":\"x\"}"),
            )
            .await;
        }
        let api = logs_api(store.clone());
        // (path, the field that answers "was this the whole window?")
        let sweep_endpoints = [
            ("/api/logs?limit=2000", "truncated"),
            ("/api/logs/analyze?since_h=24", "scan_truncated"),
            ("/api/logs/stats?since_h=24", "scan_truncated"),
            ("/api/logs/writers?since_h=24", "scan_truncated"),
        ];
        for (uri, completeness) in sweep_endpoints {
            let (st, body) = hit(
                &api,
                HttpRequest::builder().uri(uri).body(Body::empty()).unwrap(),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{uri}");
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert!(
                !v[completeness].is_null(),
                "{uri} must publish `{completeness}` — a caller cannot otherwise tell a \
                 complete answer from a slice, and this endpoint's numbers become a \
                 published verdict about the fleet: {v}"
            );
            // The SPAN too, where the answer is a window: "complete" is meaningless if
            // the reader cannot see what was actually covered. `/api/logs` reports the
            // page it returned; the two analysis endpoints report the window they read.
            let span = if uri.starts_with("/api/logs?") {
                "page_span_h"
            } else {
                "actual_window_h"
            };
            assert!(
                v[span].as_f64().is_some(),
                "{uri} must publish `{span}` — `{completeness}: false` still leaves \
                 'over what?' unanswered: {v}"
            );
        }
    }

    /// AF-230, from the 2026-08-26 sweep's own numbers: step 5 asked for a
    /// 24h window, got 2,000 of 123,645 rows, and that page spanned 0.48
    /// HOURS. `since` was the only time bound, so with `ORDER BY ts DESC
    /// LIMIT <=2000` every call returned the same newest rows and paging
    /// backward was impossible — the step judged "is anyone working
    /// off-ledger" from 1.6% of its window and could not have known.
    ///
    /// The fixture flows through the SHIPPED handler (`logs_api` -> the same
    /// `routes()` the server mounts), not a re-implementation of the filter:
    /// the defect is in `get_logs`'s clause list, so a test that rebuilt the
    /// WHERE clause itself would pin the wrong layer and pass either way.
    ///
    /// Both assertions are load-bearing in opposite directions. `until` must
    /// EXCLUDE the newest rows — the whole point, and the half that fails on
    /// the pre-fix code, since an ignored param returns everything. And the
    /// disjoint pages must reassemble the window exactly: `until` that
    /// overlapped or dropped a row at the seam would still shrink the page
    /// and look like it worked.
    #[tokio::test]
    async fn until_makes_the_window_pageable_backward() {
        let (store, _dir) = store();
        let now = unix_now();
        // Six rows, one per hour, newest first at now-1h.
        for i in 1..=6u32 {
            seed(
                &store,
                now - (i as f64) * 3600.0,
                "GET",
                "/api/board",
                200,
                1.0,
                "lane",
                "native",
                None,
            )
            .await;
        }
        let api = logs_api(store.clone());
        let get = |uri: String| {
            let api = api.clone();
            async move {
                let (st, body) = hit(
                    &api,
                    HttpRequest::builder().uri(uri).body(Body::empty()).unwrap(),
                )
                .await;
                assert_eq!(st, StatusCode::OK);
                serde_json::from_slice::<Value>(&body).unwrap()
            }
        };

        // Control: the window unbounded above holds all six. Without this, a
        // seeding failure would make every `until` assertion below pass by
        // returning nothing (ethos rule 7: confirm the fixture is real).
        let all = get(format!("/api/logs?since={}&limit=2000", now - 7.0 * 3600.0)).await;
        assert_eq!(
            all["total_matched"], 6,
            "control: all six rows are in the window: {all}"
        );

        // `until` excludes the newest rows. THIS is the assertion that fails
        // on the pre-fix code, where an unknown param is silently dropped and
        // the answer is 6.
        let old = get(format!(
            "/api/logs?since={}&until={}&limit=2000",
            now - 7.0 * 3600.0,
            now - 3.5 * 3600.0
        ))
        .await;
        assert_eq!(
            old["total_matched"], 3,
            "until must exclude rows newer than it: {old}"
        );
        for e in old["events"].as_array().unwrap() {
            let ts = e["ts"].as_f64().unwrap();
            assert!(
                ts <= now - 3.5 * 3600.0,
                "row newer than `until` leaked through: {e}"
            );
        }

        // The truncation disclosure: a page that IS the whole window must not
        // claim otherwise, and one that is a slice must say so in the body.
        assert_eq!(
            all["truncated"], false,
            "6 of 6 rows is not a truncated page: {all}"
        );
        assert_eq!(
            all["note"], "",
            "an untruncated page carries no warning: {all}"
        );
        let capped = get(format!("/api/logs?since={}&limit=2", now - 7.0 * 3600.0)).await;
        assert_eq!(
            capped["truncated"], true,
            "2 of 6 rows IS truncated: {capped}"
        );
        assert_eq!(
            capped["total_matched"], 6,
            "total_matched stays the pre-LIMIT count"
        );
        assert!(
            capped["note"].as_str().unwrap().contains("TRUNCATED"),
            "a capped page must say so in the body, not leave it to be inferred: {capped}"
        );
        // page_span_h describes the ROWS RETURNED, which is the number the
        // sweep needed and did not have: 2 rows an hour apart span 1h even
        // though `since` asked for 7.
        assert_eq!(
            capped["page_span_h"], 1.0,
            "span is of the page, not of `since`: {capped}"
        );

        // The seam: two disjoint pages must reassemble the window exactly —
        // no row counted twice, none lost between them.
        let newer = get(format!("/api/logs?since={}&limit=2000", now - 3.5 * 3600.0)).await;
        assert_eq!(
            newer["total_matched"], 3,
            "the other half of the split: {newer}"
        );
        let mut seen: Vec<String> = old["events"]
            .as_array()
            .unwrap()
            .iter()
            .chain(newer["events"].as_array().unwrap())
            .map(|e| e["ts"].to_string())
            .collect();
        seen.sort();
        seen.dedup();
        assert_eq!(
            seen.len(),
            6,
            "the two pages must partition the window, not overlap it"
        );
    }

    /// AF-131, rebuilt from the sweep's own numbers: three /api/logs/stats
    /// calls (96h/192h/336h) each scanned exactly the 200k cap over the SAME
    /// rows, yet actual_window_h reported min(requested, data_span) — and the
    /// capped slice kept the OLDEST rows, so the "trailing norm" was days 8-5
    /// and a 6.46x p95 finding was 1.07x against an honest window. Both
    /// endpoints share the scan shape, so one over-cap store pins both: the
    /// slice must be the NEWEST rows, and the window claim must shrink to
    /// what was actually read.
    #[tokio::test]
    async fn over_cap_stats_samples_the_window_while_analyze_truncates_and_both_report_it() {
        let (store, _dir) = store();
        let now = unix_now();
        // 500 "old-era" rows around 90-83h ago, then 2100 "new-era" rows over
        // the last 70h — 2.6k total against the 2k test cap (ANALYZE_SCAN_CAP),
        // so a truthful truncation contains ZERO old-era rows.
        store
            .write(move |conn| {
                let tx_like = conn; // Store::write is already one transaction
                let mut stmt = tx_like.prepare(
                    "INSERT INTO _amux_request_log \
                     (ts, method, path, family, status, latency_ms, client_ip, \
                      amux_session, worker, answered_by, error_body) \
                     VALUES (?1,'GET',?2,?3,500,1.0,'127.0.0.1','lane',NULL,'native',NULL)",
                )?;
                for i in 0..500 {
                    let ts = now - 90.0 * 3600.0 + i as f64 * 50.0;
                    stmt.execute(rusqlite::params![ts, "/api/old-era", "old-era"])?;
                }
                for i in 0..2_100 {
                    let ts = now - 70.0 * 3600.0 + i as f64 * 100.0;
                    stmt.execute(rusqlite::params![ts, "/api/new-era", "new-era"])?;
                }
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let api = logs_api(store.clone());

        // STATS: the capped slice is the newest 200k (all new-era), and the
        // window claim shrinks to what was read.
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/stats?since_h=96")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        // STATS NOW SAMPLES THE WINDOW RATHER THAN TRUNCATING IT (AF-261), so the
        // three assertions here changed and the reasons matter.
        //
        // AF-131's bug was that the capped slice kept the OLDEST rows, making an
        // "8-day norm" really days 8-5 while actual_window_h claimed the full
        // span — two lies at once, and a 6.46x p95 "regression" that was 1.07x
        // against an honest window. Its fix was to keep the NEWEST rows instead.
        //
        // Sampling subsumes that fix rather than undoing it: covering the whole
        // window proportionally makes an oldest-first slice impossible AND makes
        // actual_window_h truthful by covering what it claims. The old assertion
        // ("old-era must be ABSENT") was a statement about the mechanism, not
        // about the property, and under the better mechanism it is wrong.
        //
        // PROPORTIONALITY IS THE STRONGER ASSERTION and it replaces it: the
        // sampled mix must match the seeded mix. That catches an oldest-first
        // slice (old-era over-represented) AND a newest-only truncation
        // (old-era absent), where the old cell caught only the first.
        assert_eq!(
            v["scan_truncated"], false,
            "a sampled read covers the window: {v}"
        );
        assert_eq!(
            v["sampled"], true,
            "2.6k rows over a 2k test cap must sample: {v}"
        );
        assert_eq!(v["window_rows"], 2_600, "the true pre-sample count: {v}");
        let fam_n = |name: &str| -> f64 {
            v["families"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["family"] == name)
                .map(|f| f["count"].as_f64().unwrap_or(0.0))
                .unwrap_or(0.0)
        };
        let (new_n, old_n) = (fam_n("new-era"), fam_n("old-era"));
        assert!(
            new_n > 0.0 && old_n > 0.0,
            "both eras must survive sampling: {v}"
        );
        // Seeded 2100 new : 500 old = 4.2. A uniform sample preserves the ratio.
        let ratio = new_n / old_n;
        assert!(
            (ratio - 4.2).abs() < 0.3,
            "the sample must be UNIFORM across the window — seeded 2100:500 = 4.2, \
             got {new_n}:{old_n} = {ratio}. A skew here means the read is biased \
             toward one end of the window, which is AF-131's bug in either direction: {v}"
        );
        let aw = v["actual_window_h"].as_f64().unwrap();
        assert!(
            aw > 85.0,
            "actual_window_h must now report the window COVERED — sampling reaches \
             the full ~90h of seeded data, where truncation reached ~46h: got {aw}"
        );

        // ANALYZE: same slice rule, same honest window, and the group's
        // last_ts must be its NEWEST hit even though the scan is now DESC.
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/analyze?since_h=96")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["scan_truncated"], true, "{v}");
        let groups = v["groups"].as_array().unwrap();
        assert!(
            groups.iter().all(|g| g["family"] != "old-era"),
            "analyze must also keep the newest under the cap: {v}"
        );
        let new_era = groups
            .iter()
            .find(|g| g["family"] == "new-era")
            .expect("new-era group");
        let last = new_era["last_ts"].as_f64().unwrap();
        // The fixture's newest new-era row is at now - (70h - 209,900s), i.e.
        // ~11.67h ago; a positional overwrite under the DESC scan would land
        // ~70h ago instead.
        let expected_newest = now - 70.0 * 3600.0 + 209_900.0;
        assert!(
            (last - expected_newest).abs() < 5.0,
            "last_ts must be the group's NEWEST hit — a positional overwrite under the \
             DESC scan reports the oldest: last_ts {last} vs expected {expected_newest}"
        );
        let aw = v["actual_window_h"].as_f64().unwrap();
        assert!(aw < 70.0, "analyze window claim must shrink too: {aw}");
    }

    /// AF-232, built from the 2026-08-26 incident's own artifact rather than
    /// a convenient one: mvs-infra sent the `code` type's four verified
    /// criteria against `investigation` cards every 30 minutes for 23.5h —
    /// 340 identical refusals, zero successes, and the group line rendered it
    /// as ordinary gate traffic (`409 PATCH /api/board/{id} n=494
    /// clients=25`).
    ///
    /// The control is the load-bearing half. A 409 group where the acks
    /// DIFFER is a fleet touching gates normally and must stay silent —
    /// without that, a verdict that fired on every 409 group would look
    /// exactly as green on the incident and be useless.
    #[tokio::test]
    async fn analyze_names_a_caller_stuck_retrying_one_refused_gate_ack() {
        let (store, _dir) = store();
        let now = unix_now();
        // The real body, keys and all (serde emits them alphabetically, which
        // is what pushed you_sent/missing past the old 500-char cap — AMUX-3132).
        let stuck = "{\"attempted_status\":\"verified\",\"blocked\":true,\
            \"error\":\"gate_checked does not match the gate\",\
            \"gate\":[\"Outcome confirmed to still hold\"],\
            \"item\":\"MI-4975\",\"item_type\":\"investigation\",\
            \"missing\":[\"Outcome confirmed to still hold\"],\"ok\":false,\
            \"you_sent\":[\"CI/CD green\",\"Deployed to prod\",\
            \"Confirmed working in prod\",\"Zero regressions\"]}";
        for i in 0..8 {
            seed(
                &store,
                now - 100.0 - f64::from(i),
                "PATCH",
                "/api/board/MI-4975",
                409,
                1.0,
                "mvs-infra",
                "native",
                Some(stuck),
            )
            .await;
        }
        // Two other lanes hitting the same gate normally — present so the
        // dominant pair is a MAJORITY of a mixed group, not the whole of a
        // pure one. A verdict that only fires on a homogeneous group would
        // miss the real incident, which was 349 of 494.
        for (i, who) in ["tailspin", "backend"].iter().enumerate() {
            seed(
                &store,
                now - 50.0 - i as f64,
                "PATCH",
                "/api/board/MI-4975",
                409,
                1.0,
                who,
                "native",
                Some(
                    "{\"attempted_status\":\"done\",\"gate\":[\"Outcome recorded\"],\
                 \"you_sent\":null}",
                ),
            )
            .await;
        }
        // CONTROL: a 409 group where every ack differs. Must NOT produce a
        // verdict. It has to live in a DIFFERENT family, and that is worth
        // saying: `/api/board/TG-1` and `/api/board/MI-4975` both normalize
        // to `/api/board/{id}`, so a board-card control lands in the SAME
        // group and merely dilutes the majority. That merge is not a quirk of
        // this test — it is precisely why the production incident hid, since
        // every card's 409s in the fleet collapse into one line.
        for (i, who) in ["a", "b", "c", "d", "e", "f"].iter().enumerate() {
            let body = format!(
                "{{\"attempted_status\":\"done\",\"gate\":[\"g\"],\
                                \"you_sent\":[\"{who}\"]}}"
            );
            seed(
                &store,
                now - 30.0 - i as f64,
                "PATCH",
                "/api/schedules/SCHED-1",
                409,
                1.0,
                who,
                "native",
                Some(&body),
            )
            .await;
        }

        let api = logs_api(store.clone());
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/analyze?since_h=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let verdicts: Vec<&str> = v["verdicts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();

        let stuck_v = verdicts
            .iter()
            .find(|s| s.contains("mvs-infra"))
            .unwrap_or_else(|| panic!("no stuck-caller verdict: {verdicts:?}"));
        // WHO, HOW MANY, and OUT OF WHAT — the three facts the group line hid.
        assert!(stuck_v.contains("8 of 10"), "{stuck_v}");
        assert!(
            stuck_v.contains("verified"),
            "the refused transition: {stuck_v}"
        );
        // The fork the body settles: wrong criteria, not a missing ack.
        assert!(stuck_v.contains("WRONG criteria"), "{stuck_v}");
        assert!(
            stuck_v.contains("contract?card="),
            "must name the resolved-gate lookup: {stuck_v}"
        );

        // The control group must be silent — a diverse 409 group is health.
        assert!(
            !verdicts.iter().any(|s| s.contains("/api/schedules")),
            "a 409 group with differing acks is normal gate traffic: {verdicts:?}"
        );

        // The structured field is present on the group either way, so a reader
        // below the verdict floor can still see the distribution.
        let grp = v["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["target"] == "/api/board/{id}" && g["status"] == 409)
            .expect("the 409 board group");
        assert_eq!(grp["top_rejected_ack"]["session"], "mvs-infra", "{grp}");
        assert_eq!(grp["top_rejected_ack"]["count"], 8, "{grp}");

        // AMUX-4591. SILENCE HAS TWO READINGS AND THE GROUP NOW SAYS WHICH.
        //
        // `verdicts` is the anomaly list and the assertion above keeps the
        // diffuse group out of it, correctly. What that left is a group with a
        // count, a client tally and nothing saying whether the count is a
        // problem. Measured 2026-09-16: the largest 409 group on this box was
        // 205 refusals over 57 distinct acknowledgements with no verdict, and a
        // sweep reading this endpoint filed it as unexplained errors.
        //
        // The two groups in this fixture are the two readings, so one cell
        // pins both and neither can pass by accident.
        let diffuse = v["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["target"] == "/api/schedules/{id}" && g["status"] == 409)
            .expect("the diffuse 409 group");
        assert_eq!(
            diffuse["refusal_shape"]["designed"],
            serde_json::json!(true),
            "six callers with six different acks is the gate working: {diffuse}"
        );
        assert_eq!(
            diffuse["refusal_shape"]["distinct_callers"],
            serde_json::json!(6),
            "{diffuse}"
        );

        // THE CONTROL, and the half the first version of this field got wrong.
        // It set `designed: true` unconditionally, so the wedged group carried
        // the verdict calling it a fault AND a field calling it by design. A
        // payload that contradicts itself is worse than one that says nothing.
        assert_eq!(
            grp["refusal_shape"]["designed"],
            serde_json::json!(false),
            "a caller wedged in a loop is NOT the designed shape: {grp}"
        );
        assert!(
            grp["refusal_shape"]["what"]
                .as_str()
                .unwrap_or_default()
                .contains("NOT the ordinary shape"),
            "and it must say so in words, not only in a bool: {grp}"
        );
    }

    #[tokio::test]
    async fn analyze_groups_annotates_and_computes_all_three_405_verdict_cells() {
        let (store, _dir) = store();
        let now = unix_now();
        // Cell 1 (the incident specimen, AMUX-2610): PATCH
        // /api/board/statuses/review 405'd on an older build; the CURRENT
        // table routes PATCH there — the verdict must say the build moved.
        seed(
            &store,
            now - 100.0,
            "PATCH",
            "/api/board/statuses/review",
            405,
            1.0,
            "lane-a",
            "native",
            None,
        )
        .await;
        seed(
            &store,
            now - 50.0,
            "PATCH",
            "/api/board/statuses/review",
            405,
            1.0,
            "lane-b",
            "native",
            None,
        )
        .await;
        // Cell 2 (the classic): PUT on a path that routes GET, POST.
        seed(
            &store,
            now - 40.0,
            "PUT",
            "/api/board",
            405,
            1.0,
            "lane-a",
            "native",
            None,
        )
        .await;
        // Cell 3 (the catch-all trap): POST on a path with NO route.
        seed(
            &store,
            now - 30.0,
            "POST",
            "/api/sessions-graph",
            405,
            1.0,
            "",
            "native",
            None,
        )
        .await;
        // 404s: one unrouted path (gets nearest_routes), one routed path
        // whose HANDLER 404'd (routed_methods shows it is a real route).
        seed(
            &store,
            now - 20.0,
            "GET",
            "/api/sessions-graph",
            404,
            1.0,
            "",
            "native",
            Some("{\"error\": \"not found\"}"),
        )
        .await;
        seed(
            &store,
            now - 19.0,
            "GET",
            "/api/sessions-graph",
            404,
            1.0,
            "",
            "native",
            Some("{\"error\": \"not found\"}"),
        )
        .await;
        seed(
            &store,
            now - 10.0,
            "GET",
            "/api/board/AMUX-9999",
            404,
            1.0,
            "lane-a",
            "native",
            Some("{\"error\":\"item not found\"}"),
        )
        .await;
        // Excluded: a success row, and an error outside the window.
        seed(
            &store,
            now - 5.0,
            "GET",
            "/api/board",
            200,
            1.0,
            "lane-a",
            "native",
            None,
        )
        .await;
        seed(
            &store,
            now - 90_000.0,
            "PATCH",
            "/api/board/statuses/review",
            405,
            1.0,
            "lane-a",
            "native",
            None,
        )
        .await;

        let api = logs_api(store.clone());
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/analyze?since_h=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["total_errors"], 7, "{v}");
        assert_eq!(v["scan_truncated"], false);

        let groups = v["groups"].as_array().unwrap();
        let find = |status: i64, method: &str, target: &str| {
            groups
                .iter()
                .find(|g| g["status"] == status && g["method"] == method && g["target"] == target)
                .unwrap_or_else(|| panic!("missing group {status} {method} {target}: {v}"))
        };

        let g = find(405, "PATCH", "/api/board/statuses/{sid}");
        assert_eq!(g["count"], 2, "window bounds the old row out");
        assert_eq!(g["distinct_clients"], 2);
        assert_eq!(g["family"], "/api/board");
        assert_eq!(g["routed_methods"], json!(["PATCH", "DELETE"]));
        assert_eq!(g["sample"]["path"], "/api/board/statuses/review");

        let g = find(404, "GET", "/api/sessions-graph");
        assert_eq!(g["count"], 2);
        assert_eq!(g["routed_methods"], json!([]));
        assert!(
            g["nearest_routes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == "/api/sessions"),
            "{g}"
        );
        assert_eq!(g["sample"]["error_body"], "{\"error\": \"not found\"}");

        let g = find(404, "GET", "/api/board/{id}");
        // Same stale expectation as in debug_routes below: DELETE really is
        // routed here (board.rs:58). The point of this assertion is that a 404
        // at a path WITH routed methods is the handler's own not-found, not an
        // unrouted path — which the DELETE makes no less true.
        assert_eq!(
            g["routed_methods"],
            json!(["GET", "PATCH", "DELETE"]),
            "a real route whose handler 404'd"
        );

        // The verdicts: one per 405 group, each landing in its honest cell.
        let verdicts: Vec<&str> = v["verdicts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();
        assert_eq!(verdicts.len(), 3, "{verdicts:?}");
        let vd = |frag: &str| {
            verdicts
                .iter()
                .find(|s| s.contains(frag))
                .unwrap_or_else(|| panic!("no verdict containing {frag:?}: {verdicts:?}"))
        };
        let cell1 = vd("PATCH /api/board/statuses/{sid}");
        assert!(
            cell1.contains("IS routed here in the CURRENT build"),
            "{cell1}"
        );
        assert!(cell1.contains("PATCH, DELETE"), "{cell1}");
        let cell2 = vd("PUT /api/board:");
        assert!(
            cell2.contains("not routed; routed there: GET, POST"),
            "{cell2}"
        );
        // Re-pointed from /api/lookup (routed in d177625) to a path that is
        // still genuinely unrouted, so this cell keeps testing what it names:
        // a 405 where NO route exists is the GET-only SPA catch-all.
        let cell3 = vd("POST /api/sessions-graph");
        assert!(cell3.contains("no route exists at this path"), "{cell3}");
        assert!(cell3.contains("GET-only"), "{cell3}");
    }

    /// A slow request near a restart is REPORTED with its age, not deleted
    /// (AMUX-3647, superseding this cell's AF-186 shape).
    ///
    /// AF-186 was right that `/api/logs/stats` was rendering an outage as six
    /// slow requests, and wrong about the mechanism, and this test encoded the
    /// wrong one: its specimen was `ts = boot + 20` with a 120s latency,
    /// described as "arrived 100s before the boot". `ts` is the request START,
    /// so that row arrived 20 seconds AFTER its boot. The old predicate excluded
    /// it through latency arithmetic and this cell certified the arithmetic.
    ///
    /// Measured before rewriting it: 0 of 97,019 live rows carrying a `boot_at`
    /// have `ts < boot_at`, and all 4 rows the arithmetic excluded in 24h were
    /// ordinary slow requests arriving 2 to 15 seconds after a boot. Two were
    /// the `GET /api/sessions-git` cache stampede (AMUX-3684), so this filter
    /// was deleting a live defect's evidence from the list a human reads.
    ///
    /// THE CLAIM NOW: near-a-restart is CONTEXT, not a reason to drop a row.
    /// Both slow rows appear, each carrying `since_boot_s`, and the reader
    /// decides. The exclusion still exists for a row that genuinely predates
    /// its own process, and still publishes its count including zero.
    #[tokio::test]
    async fn stats_reports_a_slow_row_near_a_restart_and_says_how_near() {
        let (store, _dir) = store();
        let now = unix_now();
        let boot = now - 300.0;
        // A fast baseline so p50 is small and the threshold (5x p50) is low.
        for i in 0..8 {
            seed_boot(
                &store,
                now - 200.0 + i as f64,
                "/api/board",
                5.0,
                Some(boot),
            )
            .await;
        }
        // AF-186's own specimen, read correctly: ARRIVED 20s after its process
        // booted and ran 120s. Startup contention is a plausible cause and this
        // endpoint is not the place that decides.
        seed_boot(&store, boot + 20.0, "/api/board", 120_000.0, Some(boot)).await;
        // The far-from-boot twin: equally slow, 120s into its process's life.
        seed_boot(
            &store,
            now - 10.0,
            "/api/board",
            120_000.0,
            Some(now - 130.0),
        )
        .await;

        let api = logs_api(store.clone());
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/stats?since_h=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();

        let outliers = v["slow_outliers"].as_array().unwrap();
        assert_eq!(
            outliers.len(),
            2,
            "BOTH slow rows must be reported: the one near a boot was excluded until \
             AMUX-3647, in the under-reporting direction nobody notices: {outliers:?}"
        );
        // IDENTIFY rows by an approximate ts, never a bit-compare. `assert_eq!`
        // on a serde_json f64 is an equality of BITS, and this crosses a JSON
        // encode/decode boundary: a round trip came back one ULP high on a
        // GitHub runner on 2026-08-24 (1787580761.0102837 vs ...835) and failed
        // the run, reproducing on no local run in 150. The candidates here are
        // seconds apart, so a millisecond window discriminates fine and stops
        // this asserting a property of serde_json's float parser.
        let at = |want: f64| {
            outliers
                .iter()
                .find(|o| (o["ts"].as_f64().unwrap() - want).abs() < 1e-3)
                .unwrap_or_else(|| panic!("no outlier at ts {want}: {outliers:?}"))
        };

        // THE REPLACEMENT INSTRUMENT. The exclusion used to make this judgment
        // silently and got it wrong; the number makes it the reader's.
        let near = at(boot + 20.0);
        assert!(
            (near["since_boot_s"]
                .as_f64()
                .expect("since_boot_s must be a number")
                - 20.0)
                .abs()
                < 1e-3,
            "the near-boot row must say HOW near, or hiding it and showing it are equally \
             uninformative: {near}"
        );
        let far = at(now - 10.0);
        assert!(
            (far["since_boot_s"].as_f64().unwrap() - 120.0).abs() < 1e-3,
            "and the far row must say so too, or the field only appears when it is alarming \
             and its absence becomes the signal: {far}"
        );

        // THE EXCLUSION STILL EXISTS AND STILL PUBLISHES. A row stamped before
        // its own process booted is the one thing that spans a restart. It
        // cannot happen today (0 of 97,019), which is exactly why it is seeded
        // here: an unreachable branch nobody exercises is one that rots.
        seed_boot(&store, boot - 5.0, "/api/board", 120_000.0, Some(boot)).await;
        let (_, body2) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/stats?since_h=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let v2: Value = serde_json::from_slice(&body2).unwrap();
        assert_eq!(v2["totals"]["restart_spanning_excluded"], json!(1), "{v2}");
        assert_eq!(
            v2["slow_outliers"].as_array().unwrap().len(),
            2,
            "and the pre-boot row must not reach the list: {v2}"
        );

        // AF-178: the count is published even when it is ZERO, so "the filter
        // ran and dropped nothing" is not the same silence as "no filter ran".
        // This is the assertion that keeps the now-structurally-false predicate
        // from becoming an invisible no-op.
        assert_eq!(v["totals"]["restart_spanning_excluded"], json!(0), "{v}");
        let board = v["families"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["family"] == "/api/board")
            .unwrap();
        assert_eq!(board["restart_spanning_excluded"], json!(0), "{board}");
        assert_eq!(board["count"], 10, "8 fast + both slow rows: {board}");
        assert_eq!(board["max_ms"], 120_000.0, "{board}");
    }

    /// Insert with an explicit `boot_at`, which `seed` does not carry.
    async fn seed_boot(
        store: &crate::db::Store,
        ts: f64,
        path: &str,
        latency_ms: f64,
        boot_at: Option<f64>,
    ) {
        let path = path.to_string();
        store
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO _amux_request_log \
                     (ts, method, path, family, status, latency_ms, client_ip, \
                      user_agent, amux_session, worker, answered_by, boot_at) \
                     VALUES (?1,'GET',?2,?2,200,?3,'127.0.0.1','curl','lane','','native',?4)",
                    rusqlite::params![ts, path, latency_ms, boot_at],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stats_percentiles_rates_and_outliers_per_family() {
        let (store, _dir) = store();
        let now = unix_now();
        // /api/board: latencies [10,10,10,10,100] -> p50=10, p95=100, max=100.
        // One 500 (error_rate 0.2), one proxied row, worker attribution via
        // path-independent seed (worker column stays NULL; clients differ).
        for (i, lat) in [10.0, 10.0, 10.0, 10.0].iter().enumerate() {
            seed(
                &store,
                now - 60.0 + i as f64,
                "GET",
                "/api/board",
                200,
                *lat,
                "lane-a",
                "native",
                None,
            )
            .await;
        }
        seed(
            &store,
            now - 50.0,
            "GET",
            "/api/board/AMUX-1",
            500,
            100.0,
            "lane-b",
            "python-proxy",
            Some("boom"),
        )
        .await;
        // /api/logs: single fast row.
        seed(
            &store,
            now - 40.0,
            "GET",
            "/api/logs",
            200,
            5.0,
            "lane-a",
            "native",
            None,
        )
        .await;
        // Outside window: must not skew percentiles.
        seed(
            &store,
            now - 90_000.0,
            "GET",
            "/api/board",
            200,
            9999.0,
            "lane-a",
            "native",
            None,
        )
        .await;

        let api = logs_api(store.clone());
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/stats?since_h=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(v["percentile_method"]
            .as_str()
            .unwrap()
            .contains("nearest-rank"));

        let fams = v["families"].as_array().unwrap();
        let board = fams.iter().find(|f| f["family"] == "/api/board").unwrap();
        assert_eq!(board["count"], 5);
        assert_eq!(board["p50_ms"], 10.0);
        assert_eq!(board["p95_ms"], 100.0);
        assert_eq!(board["max_ms"], 100.0);
        assert_eq!(board["error_count"], 1);
        assert_eq!(board["error_rate"], 0.2);
        assert_eq!(board["proxy_count"], 1);
        assert_eq!(board["origins"], json!({"native": 4, "python-proxy": 1}));
        assert_eq!(board["distinct_clients"], 2);
        let logs = fams.iter().find(|f| f["family"] == "/api/logs").unwrap();
        assert_eq!(logs["count"], 1);
        assert_eq!(logs["p50_ms"], 5.0);

        assert_eq!(v["totals"]["count"], 6);
        assert_eq!(v["totals"]["error_count"], 1);
        assert_eq!(v["totals"]["proxy_count"], 1);
        assert_eq!(
            v["totals"]["origins"],
            json!({"native": 5, "python-proxy": 1})
        );

        // The 100ms row is > 5x the family p50 (10ms) -> the one outlier.
        let outliers = v["slow_outliers"].as_array().unwrap();
        assert_eq!(outliers.len(), 1, "{v}");
        assert_eq!(outliers[0]["path"], "/api/board/AMUX-1");
        assert_eq!(outliers[0]["ratio"], 10.0);
        assert_eq!(outliers[0]["family_p50_ms"], 10.0);
    }

    #[tokio::test]
    async fn debug_routes_serves_the_table_with_owner_from_the_boundary_registry() {
        let v = debug_routes().await.0;
        assert_eq!(v["count"], ROUTE_TABLE.len());
        let routes = v["routes"].as_array().unwrap();
        assert_eq!(routes.len(), ROUTE_TABLE.len());
        let find = |p: &str| routes.iter().find(|r| r["path"] == p).unwrap();
        assert_eq!(find("/api/board/{id}")["owner"], "native");
        assert_eq!(find("/api/board/{id}")["family"], "/api/board");
        // DELETE is genuinely routed — board.rs:58 is
        // `get(get_item).patch(patch_item).delete(delete_item)` — so the
        // ROUTE_TABLE row is right and it was this EXPECTATION that went stale
        // when delete landed. Fixed the assertion, not the table: the table is
        // what /api/debug/routes serves, and editing it to match a stale test
        // would have made the endpoint lie about a method it really answers.
        assert_eq!(
            find("/api/board/{id}")["methods"],
            json!(["GET", "PATCH", "DELETE"])
        );
        // Owner derives from PROXIED_FAMILIES. The registry is EMPTY since
        // the /api/scope cutover (the last python-owned family went native),
        // so every row reads native today; the derivation stays registry-
        // driven so a re-proxied family would flip without touching this
        // module.
        assert!(routes.iter().all(|r| r["owner"] == "native"), "{v}");
        assert_eq!(find("/api/scope")["methods"], json!(["*"]));
    }

    /// Seed one row with an explicit `worker`, which [`seed`] always leaves NULL.
    ///
    /// Needed because the property under test is that `worker` is NOT consulted,
    /// and a fixture that cannot set it would pass against a handler that reads it.
    async fn seed_with_worker(
        store: &crate::db::Store,
        ts: f64,
        method: &str,
        path: &str,
        session: &str,
        worker: &str,
    ) {
        let (method, path, session, worker) = (
            method.to_string(),
            path.to_string(),
            session.to_string(),
            worker.to_string(),
        );
        store
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO _amux_request_log \
                     (ts, method, path, family, status, latency_ms, client_ip, \
                      amux_session, worker, answered_by) \
                     VALUES (?1,?2,?3,?4,200,1.0,'127.0.0.1',?5,?6,'native')",
                    rusqlite::params![ts, method, path, family_of(&path), session, worker],
                )?;
                Ok(WriteOutcome {
                    applied: false,
                    events: vec![],
                })
            })
            .await
            .unwrap();
    }

    /// AF-475 — step 5 grouped a 2000-row PAGE and called it the day.
    ///
    /// Measured 2026-09-04: `GET /api/logs?since=<24h>&limit=2000` returned
    /// `page_span_h: 0.85` against `total_matched: 417852`. The step decides
    /// whether a lane is working off-ledger, and it was reaching that verdict
    /// from 0.5% of its window, taken from one end.
    ///
    /// Two assertions, and the first is the one that matters. `mutating_rows`
    /// must equal the rows seeded across the FULL span — a handler that grouped
    /// the newest page would return the tail and still look well-formed, because
    /// nothing about a partial answer is malformed. The window is 20 hours here
    /// rather than a few minutes so that `actual_window_h` can disagree with a
    /// handler that quietly narrowed it.
    ///
    /// The GET rows are the AF-34 control. `amux-homepage` was flagged on 105
    /// requests of which 103 were GETs: polling and messaging, not work. If the
    /// method filter is dropped, `reader` appears in the writers list and the
    /// counts inflate, so this fixture fails in two independent places rather
    /// than one.
    #[tokio::test]
    async fn writers_counts_mutating_rows_across_the_whole_window_not_the_newest_page() {
        let (store, _dir) = store();
        let now = unix_now();
        // Six writers spread across 20 hours, oldest first. A page-shaped
        // handler sees only the last of these.
        for (i, sess) in ["oldest", "early", "mid", "late", "later", "newest"]
            .iter()
            .enumerate()
        {
            let ts = now - (20.0 - i as f64 * 4.0) * 3600.0;
            seed(
                &store,
                ts,
                "POST",
                "/api/board",
                200,
                1.0,
                sess,
                "native",
                None,
            )
            .await;
            seed(
                &store,
                ts + 1.0,
                "PATCH",
                "/api/board/X",
                200,
                1.0,
                sess,
                "native",
                None,
            )
            .await;
        }
        // A busy reader across the same span. Reading is not silent work.
        for i in 0..10u32 {
            seed(
                &store,
                now - 19.0 * 3600.0 + f64::from(i) * 60.0,
                "GET",
                "/api/board",
                200,
                1.0,
                "reader",
                "native",
                None,
            )
            .await;
        }

        let api = logs_api(store.clone());
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/writers?since_h=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(
            v["mutating_rows"], 12,
            "all 12 mutating rows across the 20h span must be counted; a page-shaped \
             answer returns the newest few and looks identical: {v}"
        );
        assert_eq!(
            v["distinct_writers"], 6,
            "every writer in the window, not the recent ones: {v}"
        );
        let names: Vec<&str> = v["writers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["amux_session"].as_str().unwrap())
            .collect();
        assert!(
            names.contains(&"oldest"),
            "the 20h-old writer must appear: {names:?}"
        );
        assert!(
            !names.contains(&"reader"),
            "GET traffic is not mutating work (AF-34: 103 of 105 flagged requests were GETs): {names:?}"
        );

        // n_considered is the whole window INCLUDING reads; mutating_rows is the
        // population the list is drawn from. An empty list over 0 mutating rows
        // in a busy window means the fleet only read, and only these two
        // together can say that.
        assert_eq!(
            v["n_considered"], 22,
            "n_considered is every row in the window: {v}"
        );
        assert_eq!(v["measured"], true, "{v}");

        let aw = v["actual_window_h"].as_f64().expect("actual_window_h");
        assert!(
            aw >= 19.9,
            "actual_window_h must cover the seeded span, got {aw}: {v}"
        );
        assert_eq!(
            v["scan_truncated"], false,
            "6 writers is under the cap: {v}"
        );

        // Per-method breakdown, so "mutations: 2" can be read as what it was.
        let oldest = v["writers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["amux_session"] == "oldest")
            .unwrap();
        assert_eq!(oldest["methods"]["POST"], 1, "{oldest}");
        assert_eq!(oldest["methods"]["PATCH"], 1, "{oldest}");
        assert_eq!(oldest["mutations"], 2, "{oldest}");
    }

    /// AF-475, the attribution half — `worker` must not be reachable from here.
    ///
    /// The sweep contract forbids the `worker` fallback by name, having watched
    /// it flag `mixpeek-security` for 5 requests the store showed it never made:
    /// `worker` is PATH-derived, so an UNATTRIBUTED report *about* lane X is
    /// tagged `worker=X` and reads as a mutation *by* X. With ~7,708
    /// unattributed reports a day (AF-67) that fallback manufactures a silent
    /// worker for every busy lane on the board.
    ///
    /// The fixture is that exact row: an unattributed POST to
    /// `/api/sessions/mixpeek-security/report`. The strongest assertion here is
    /// the last one — the name must not appear ANYWHERE in the response — because
    /// a handler could keep `writers` clean and still leak the borrowed name into
    /// a summary field, which is how it would reach a reader.
    ///
    /// And the count must be PUBLISHED, not dropped. Silently discarding
    /// unattributed rows would also pass a "no false accusation" check while
    /// making a fleet that writes 7,708 anonymous rows a day look quiet.
    #[tokio::test]
    async fn an_unattributed_write_is_its_own_number_never_the_path_derived_worker() {
        let (store, _dir) = store();
        let now = unix_now();
        for i in 0..3u32 {
            seed_with_worker(
                &store,
                now - f64::from(i) * 60.0,
                "POST",
                "/api/sessions/mixpeek-security/report",
                "",
                "mixpeek-security",
            )
            .await;
        }
        // One genuinely attributed write, so an empty list is not the reason.
        seed_with_worker(&store, now - 10.0, "POST", "/api/board", "mvs-infra", "").await;

        let api = logs_api(store.clone());
        let (st, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/writers?since_h=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(
            v["unattributed_mutations"], 3,
            "unattributed writes must be published as their own number, not dropped: {v}"
        );
        assert_eq!(
            v["mutating_rows"], 4,
            "the unattributed rows are still mutating rows: {v}"
        );
        let names: Vec<&str> = v["writers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["amux_session"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["mvs-infra"],
            "only the row that named its caller may be listed: {v}"
        );
        assert_eq!(v["distinct_writers"], 1, "{v}");
        assert!(
            !serde_json::to_string(&v)
                .unwrap()
                .contains("mixpeek-security"),
            "the path-derived worker must not reach the reader by ANY field, not just \
             `writers` — a name in a summary line accuses just as well: {v}"
        );
    }

    /// AF-475 — `scan_truncated` has to be able to be true.
    ///
    /// The aggregate reads the whole window, so the tempting thing to write is
    /// `"scan_truncated": false`. A constant cannot disagree with the run and
    /// still reads as measured (ethos rule 4), so the field is computed from the
    /// one truncation that does exist: the returned list ends at
    /// [`WRITERS_CAP`]. This test is what makes that claim checkable, and the
    /// control below is what stops it from being true-by-default.
    ///
    /// `distinct_writers` stays the FULL count while `writers` is capped, so a
    /// truncated answer still says how much it left out.
    #[tokio::test]
    async fn the_writers_list_says_when_it_stopped_listing() {
        let (store, _dir) = store();
        let now = unix_now();
        let n = WRITERS_CAP + 1;
        store
            .write_async(move |conn| {
                for i in 0..n {
                    conn.execute(
                        "INSERT INTO _amux_request_log \
                         (ts, method, path, family, status, latency_ms, client_ip, \
                          amux_session, worker, answered_by) \
                         VALUES (?1,'POST','/api/board','/api/board',200,1.0,'127.0.0.1',?2,NULL,'native')",
                        rusqlite::params![now - i as f64, format!("lane-{i:04}")],
                    )?;
                }
                Ok(WriteOutcome { applied: false, events: vec![] })
            })
            .await
            .unwrap();

        let api = logs_api(store.clone());
        let (_, body) = hit(
            &api,
            HttpRequest::builder()
                .uri("/api/logs/writers?since_h=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v["scan_truncated"], true,
            "{n} writers is over the cap, so the list is a slice and must say so: {v}"
        );
        assert_eq!(v["writers"].as_array().unwrap().len(), WRITERS_CAP, "{v}");
        assert_eq!(
            v["distinct_writers"], n as u64,
            "the FULL count survives the cap, or a truncated answer cannot say how much \
             it dropped: {v}"
        );
        assert_eq!(
            v["mutating_rows"], n as u64,
            "every write is still counted: {v}"
        );
    }

    /// Seed a row where the CALLER and the path-derived worker DISAGREE — the
    /// only shape that can tell the three attribution filters apart. `seed`
    /// writes `worker` as NULL, so it cannot express this case at all.
    async fn seed_attributed(
        store: &crate::db::Store,
        ts: f64,
        path: &str,
        amux_session: &str,
        worker: Option<&str>,
    ) {
        let (path, amux_session, worker) = (
            path.to_string(),
            amux_session.to_string(),
            worker.map(str::to_string),
        );
        store
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO _amux_request_log \
                     (ts, method, path, family, status, latency_ms, client_ip, \
                      amux_session, worker, answered_by, error_body) \
                     VALUES (?1,'POST',?2,?3,200,1.0,'127.0.0.1',?4,?5,'native',NULL)",
                    rusqlite::params![ts, path, family_of(&path), amux_session, worker],
                )?;
                Ok(WriteOutcome {
                    applied: false,
                    events: vec![],
                })
            })
            .await
            .unwrap();
    }

    /// AF-521 — `amux_session=` must select the CALLER, with no worker fallback.
    ///
    /// The sweep contract's step 5 mandates this attribution in bold and states
    /// the endpoint enforces it. `/api/logs/writers` does. THIS endpoint — the
    /// deep dive the same step routes you to for the rows — did not have the
    /// param at all, so it was dropped and the answer was the entire log.
    ///
    /// THE FIXTURE IS THE TEST. Two rows about lane `fourthcoffee` that `fourthcoffee` did
    /// not make (an unattributed report ABOUT it, tagged worker=fourthcoffee by the
    /// path) and one row it did. That is the live shape measured 2026-09-06:
    /// `session=fourthcoffee` returned 146 rows of which 137 had an empty
    /// `amux_session`. A fixture where caller and worker agree passes against
    /// every one of the three filters, including the broken one.
    #[tokio::test]
    async fn amux_session_selects_the_caller_and_never_falls_back_to_worker() {
        let (store, _dir) = store();
        let now = unix_now();
        // Two reports ABOUT fourthcoffee, made by nobody (the 7,708/day unattributed class).
        seed_attributed(
            &store,
            now - 30.0,
            "/api/sessions/fourthcoffee/report",
            "",
            Some("fourthcoffee"),
        )
        .await;
        seed_attributed(
            &store,
            now - 29.0,
            "/api/sessions/fourthcoffee/report",
            "",
            Some("fourthcoffee"),
        )
        .await;
        // One write BY fourthcoffee, against a path that names nobody.
        seed_attributed(&store, now - 28.0, "/api/board", "fourthcoffee", None).await;
        // One write by someone else entirely, so "everything" is distinguishable
        // from "the whole log happens to be fourthcoffee's".
        seed_attributed(&store, now - 27.0, "/api/board", "backend", None).await;

        let api = logs_api(store.clone());
        let get = |uri: String| {
            let api = api.clone();
            async move {
                let (st, body) = hit(
                    &api,
                    HttpRequest::builder().uri(uri).body(Body::empty()).unwrap(),
                )
                .await;
                assert_eq!(st, StatusCode::OK);
                serde_json::from_slice::<Value>(&body).unwrap()
            }
        };
        let since = now - 3600.0;

        // Control: the fixture is real and all four rows are in the window.
        // Without this a seeding failure makes every assertion below pass by
        // returning nothing (ethos rule 7).
        let all = get(format!("/api/logs?since={since}&limit=100")).await;
        assert_eq!(all["total_matched"], 4, "control: four seeded rows: {all}");

        // THE ASSERTION THAT FAILS PRE-FIX. Without the clause the param is
        // dropped and this is 4 — every row in the log, read as fourthcoffee's writes.
        let mine = get(format!(
            "/api/logs?since={since}&amux_session=fourthcoffee&limit=100"
        ))
        .await;
        assert_eq!(
            mine["total_matched"], 1,
            "amux_session must select the CALLER only: {mine}"
        );
        for e in mine["events"].as_array().unwrap() {
            assert_eq!(
                e["amux_session"], "fourthcoffee",
                "a row fourthcoffee did not make leaked through: {e}"
            );
        }

        // The other two filters are unchanged, and the numbers differ from each
        // other — which is what proves `amux_session` is a third predicate and
        // not an alias that happens to agree on this fixture.
        let by_worker = get(format!("/api/logs?since={since}&worker=fourthcoffee&limit=100")).await;
        assert_eq!(
            by_worker["total_matched"], 2,
            "worker= stays path-derived: {by_worker}"
        );
        let by_session = get(format!("/api/logs?since={since}&session=fourthcoffee&limit=100")).await;
        assert_eq!(
            by_session["total_matched"], 3,
            "session= stays the documented OR: {by_session}"
        );

        // A caller that does not exist must match NOTHING, not everything. This
        // is the direction step 5 must never fail in: a dropped filter hands
        // back the whole log under the name of a lane, and the output of that
        // step is the accusation the contract calls "the expensive kind".
        let ghost = get(format!(
            "/api/logs?since={since}&amux_session=NO_SUCH_LANE&limit=100"
        ))
        .await;
        assert_eq!(
            ghost["total_matched"], 0,
            "an unknown caller owns no rows: {ghost}"
        );
    }

    /// AF-521 — a query key this endpoint does not consume must SAY so.
    ///
    /// AF-402 settled that unknown params stay dropped rather than rejected
    /// (a blanket 400 breaks cache-busters), and this does not reopen that. It
    /// closes the other half: the drop was invisible, which is why the class has
    /// now shipped four times — AF-402 here, BACKE-3228, MF-822, AF-518. An
    /// ignored filter returns a SUPERSET that reads exactly like an answer.
    #[tokio::test]
    async fn a_dropped_query_param_is_named_in_the_body_beside_the_rows_it_did_not_filter() {
        let (store, _dir) = store();
        let now = unix_now();
        seed_attributed(&store, now - 30.0, "/api/board", "backend", None).await;
        seed_attributed(&store, now - 29.0, "/api/board", "fourthcoffee", None).await;
        let api = logs_api(store.clone());
        let get = |uri: String| {
            let api = api.clone();
            async move {
                let (st, body) = hit(
                    &api,
                    HttpRequest::builder().uri(uri).body(Body::empty()).unwrap(),
                )
                .await;
                assert_eq!(st, StatusCode::OK);
                serde_json::from_slice::<Value>(&body).unwrap()
            }
        };
        let since = now - 3600.0;

        // A typo that reads like a filter. It still returns both rows — that is
        // the AF-402 decision standing — but the body now says which key did
        // nothing, in the same payload as the rows.
        let typo = get(format!("/api/logs?since={since}&sesion=fourthcoffee&limit=100")).await;
        assert_eq!(
            typo["total_matched"], 2,
            "the drop still happens (AF-402 stands): {typo}"
        );
        assert_eq!(
            typo["ignored_params"],
            json!(["sesion"]),
            "the drop must be NAMED: {typo}"
        );

        // PRESENT AND EMPTY on a clean query, never absent. An absent key reads
        // as None to `.get()` and as "nothing was dropped" to a human, and those
        // are the same three characters as the honest answer (ethos rule 4).
        let clean = get(format!(
            "/api/logs?since={since}&amux_session=fourthcoffee&limit=100"
        ))
        .await;
        assert_eq!(
            clean["ignored_params"],
            json!([]),
            "a consumed query drops nothing: {clean}"
        );
        assert_eq!(
            clean["total_matched"], 1,
            "and the recognised filter really ran: {clean}"
        );

        // Cache-busters are not typos. Surfacing `_=<ts>` would put noise in
        // every polled response and train the reader to ignore the field.
        let busted = get(format!("/api/logs?since={since}&_=12345&cb=x&limit=100")).await;
        assert_eq!(
            busted["ignored_params"],
            json!([]),
            "cache-busters are benign: {busted}"
        );
    }

    /// `ip` is a REAL filter, in both directions.
    ///
    /// The declaration and the SQL are separate edits, and getting only one is
    /// silent in a different way each time: declared-but-unread means the
    /// caller is told the filter ran when it did not (the AF-521 shape, which
    /// returns the whole log under one address's name); read-but-undeclared
    /// means a working filter is reported as ignored. The sibling test covers
    /// read-but-undeclared by scraping the handler; this covers the other side
    /// and the actual clause.
    #[test]
    fn ip_is_both_declared_and_actually_filtered() {
        assert!(
            RECOGNISED_LOG_PARAMS.contains(&"ip"),
            "declared: without this `?ip=` reports ignored_params and the caller \
             holds a superset, not an answer"
        );
        assert!(
            ignored_log_params([String::from("ip")].iter()).is_empty(),
            "a caller passing ip must not be told it was dropped"
        );
        // The SQL half. Scraped from the shipped handler, because a declaration
        // with no clause is exactly the failure this pair exists to prevent and
        // it cannot be seen from the constant.
        let src = include_str!("request_log.rs");
        let body = src
            .split("async fn get_logs(")
            .nth(1)
            .expect("get_logs is in this file")
            .split("\n/// One DB row")
            .next()
            .expect("get_logs ends before row_to_event");
        assert!(
            body.contains(r#"q.get("ip")"#),
            "declared but never read: the filter would be silently inert"
        );
        assert!(
            body.contains(r#"clauses.push("client_ip = ?""#),
            "read but no WHERE clause, so every ip returns the whole window"
        );
        // EXACT, not prefix: a LIKE would fold 100.66.26.8 into 100.66.26.84.
        assert!(
            !body.contains(r#"clauses.push("client_ip LIKE"#),
            "an ip filter must be exact; a prefix match silently widens it"
        );

        // AND THE COLUMN MUST EXIST. This is the half the first cut lacked and
        // the reason it shipped broken: the scrape above passed on `ip = ?`,
        // which is a perfectly well-formed clause naming a column that is not
        // in the table, so every call 500'd with `no such column: ip`. A source
        // scrape can only say the clause is THERE; only the schema says it is
        // RIGHT. `ip` is the response-JSON name, `client_ip` is the column.
        let mut conn = rusqlite::Connection::open_in_memory().expect("memdb");
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        for col in ["client_ip", "amux_session", "family", "status", "ts"] {
            let n: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM _amux_request_log WHERE {col} IS NOT NULL"),
                    [],
                    |r| r.get(0),
                )
                .unwrap_or_else(|e| panic!("filter column `{col}` is not queryable: {e}"));
            let _ = n;
        }
        assert!(
            conn.query_row(
                "SELECT COUNT(*) FROM _amux_request_log WHERE ip IS NOT NULL",
                [],
                |r| r.get::<_, i64>(0)
            )
            .is_err(),
            "if a bare `ip` column ever exists, this test's whole premise is stale"
        );
    }

    /// AF-521 — every key the handler reads must be in `RECOGNISED_LOG_PARAMS`.
    ///
    /// Without this the disclosure rots in the direction that lies: add a real
    /// filter, forget the list, and the endpoint reports its own working param
    /// as ignored. The check is over the SHIPPED source of `get_logs`, so it
    /// fails on the next `q.get("...")` that is not declared.
    #[test]
    fn every_param_the_handler_consumes_is_declared_as_recognised() {
        let src = include_str!("request_log.rs");
        let body = src
            .split("async fn get_logs(")
            .nth(1)
            .expect("get_logs is in this file")
            .split("\n/// One DB row")
            .next()
            .expect("get_logs ends before row_to_event");
        let mut consumed: Vec<&str> = Vec::new();
        for part in body.split("q.get(\"").skip(1) {
            consumed.push(part.split('"').next().unwrap());
        }
        assert!(
            consumed.len() >= 10,
            "the scrape found only {} keys — get_logs was reshaped and this check is \
             pinning nothing: {consumed:?}",
            consumed.len()
        );
        for k in &consumed {
            assert!(
                RECOGNISED_LOG_PARAMS.contains(k),
                "get_logs reads `{k}` but it is not in RECOGNISED_LOG_PARAMS, so a caller \
                 using the working filter is told it was ignored"
            );
        }
    }
}

#[cfg(test)]
mod category_tests {
    use super::category_of;

    /// The owner, 2026-08-10: "these tabs in the logs dont work". Five of the six
    /// Logs tabs matched ZERO events because every row was stamped "http". The
    /// tab labels are the contract — each one a user can click must be
    /// reachable by some real family.
    #[test]
    fn every_clickable_tab_is_reachable_from_some_family() {
        for (family, want) in [
            ("/api/board", "board"),
            ("/api/schedules", "board"),
            ("/api/sessions", "session"),
            ("/api/workers", "session"),
            ("/api/memory", "memory"),
            ("/api/scope", "memory"),
            ("/api/fs", "files"),
            ("/api/upload", "files"),
        ] {
            assert_eq!(category_of(family), want, "family {family}");
        }
    }

    /// An unmapped family stays "http" rather than inventing a bucket. The All
    /// tab shows it either way, so a wrong guess would only mislabel it.
    /// The two definitions must agree: every family a tab SELECTS must also be
    /// STAMPED with that tab's category. If they drift, a row shows up under a
    /// tab while its own category field says something else.
    #[test]
    fn the_selector_and_the_stamp_cannot_disagree() {
        for cat in ["board", "session", "memory", "files"] {
            let fams = super::families_for_category(cat);
            assert!(
                !fams.is_empty(),
                "tab {cat} selects no families — it would be dead"
            );
            for f in fams {
                assert_eq!(
                    category_of(f),
                    cat,
                    "{f} is selected by {cat} but stamped differently"
                );
            }
        }
        // http is the COMPLEMENT, so it names no families by design.
        assert!(super::families_for_category("http").is_empty());
    }

    #[test]
    fn an_unmapped_family_is_honestly_http() {
        assert_eq!(category_of("/api/usage"), "http");
        assert_eq!(category_of("/health"), "http");
        assert_eq!(category_of(""), "http");
    }
}

#[cfg(test)]
mod caller_attribution_tests {
    use super::caller_from_headers;
    use axum::http::HeaderMap;

    fn h(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            let name = axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap();
            m.insert(name, v.parse().unwrap());
        }
        m
    }

    /// The specimen: `amux send` stamps the origin on `x-amux-worker` and sends
    /// no `x-amux-session`. This is the row that logged as anonymous — 27 of 29
    /// cross-group refusals on 2026-08-25.
    #[test]
    fn a_worker_header_alone_identifies_the_caller() {
        assert_eq!(
            caller_from_headers(&h(&[("x-amux-worker", "backend")])),
            "backend"
        );
    }

    /// CONTROL: the old behaviour must still work. A client sending only
    /// `x-amux-session` is the common case and must not regress.
    #[test]
    fn a_session_header_alone_still_identifies_the_caller() {
        assert_eq!(
            caller_from_headers(&h(&[("x-amux-session", "amux")])),
            "amux"
        );
    }

    /// Order matters and matches `hdr_worker`: worker wins when both are present.
    #[test]
    fn the_worker_header_wins_when_both_are_sent() {
        let m = h(&[("x-amux-worker", "sender"), ("x-amux-session", "other")]);
        assert_eq!(caller_from_headers(&m), "sender");
    }

    /// CONTROL: an EMPTY worker header must fall through, not shadow the session
    /// one with "". Without this, a client sending `x-amux-worker: ""` would log
    /// as anonymous while identifying itself perfectly well on the other header.
    #[test]
    fn an_empty_worker_header_falls_through_rather_than_shadowing() {
        let m = h(&[("x-amux-worker", "   "), ("x-amux-session", "amux")]);
        assert_eq!(caller_from_headers(&m), "amux");
    }

    /// CONTROL: no headers at all is still anonymous. A resolver that invented a
    /// caller would be worse than the bug.

    #[test]
    fn no_identity_headers_stays_anonymous() {
        assert_eq!(caller_from_headers(&HeaderMap::new()), "");
    }
}

#[cfg(test)]
mod caller_infer_tests {
    use super::*;

    #[test]
    fn only_unnamed_local_board_requests_are_looked_up() {
        let lo: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let far: std::net::IpAddr = "10.0.0.5".parse().unwrap();
        assert!(should_infer_caller("", false, lo, "/api/board"));
        assert!(should_infer_caller("", false, "::1".parse().unwrap(), "/api/board"));
        assert!(!should_infer_caller("w1", false, lo, "/api/board"), "the caller named itself");
        assert!(!should_infer_caller("", true, lo, "/api/board"), "a dashboard tab");
        assert!(!should_infer_caller("", false, far, "/api/board"), "another machine");
        assert!(!should_infer_caller("", false, lo, "/api/computer"), "outside the board");
    }

    #[test]
    fn lsof_pids_skip_the_server_itself() {
        assert_eq!(pids_from_lsof("p100\nf7\np200\nf9\n", 100), vec![200]);
        assert_eq!(pids_from_lsof("", 1), Vec::<u32>::new());
    }

    #[test]
    fn the_session_is_read_from_either_environment_shape() {
        assert_eq!(session_from_env("A=1\0AMUX_SESSION=w1\0B=2\0").as_deref(), Some("w1"));
        // macOS `ps -E`: the command line comes first and may mention it.
        let ps = "curl -H X AMUX_SESSION=fake TERM=x AMUX_SESSION=real-w HOME=/h\n";
        assert_eq!(session_from_env(ps).as_deref(), Some("real-w"));
        assert_eq!(session_from_env("A=1 AMUX_SESSION= B=2"), None);
    }

    /// The real lookup: a child process with AMUX_SESSION set holds a
    /// connection, and the server side names it from the peer port.
    #[test]
    fn a_local_client_process_is_named_from_its_socket() {
        // The lookup runs with the server's launchd PATH, which has no
        // /usr/sbin: it must not depend on PATH (it read `unavailable` in
        // production). PATH belongs to the whole process, and emptying it here
        // made `git` unfindable for whatever test ran beside this one
        // (2026-12-24), so the test runs itself again with a PATH of its own.
        const PY: &str = "AMUX_TEST_SOCKET_CALLER_PY";
        let Ok(python) = std::env::var(PY) else {
            let py = std::process::Command::new("python3")
                .args(["-c", "import sys; print(sys.executable)"])
                .output()
                .expect("python3 runs");
            let name = concat!(module_path!(), "::a_local_client_process_is_named_from_its_socket");
            let name = name.split_once("::").expect("the crate's name comes first").1;
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("PATH", "/nonexistent")
                .env(PY, String::from_utf8_lossy(&py.stdout).trim())
                .output()
                .unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
            return;
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut child = std::process::Command::new(python)
            .args(["-c", &format!(
                "import socket,time; s=socket.create_connection(('127.0.0.1',{port})); time.sleep(30)")])
            .env("AMUX_SESSION", "af1790-worker")
            .spawn()
            .expect("python3 runs");
        let (_conn, peer) = listener.accept().unwrap();
        let got = infer_local_caller(peer.port());
        let _ = child.kill();
        let _ = child.wait();
        if got.verdict == "unavailable" {
            // No lsof on this host: the lookup says so rather than guessing.
            assert!(!["/usr/sbin/lsof", "/usr/bin/lsof"].iter().any(|p| std::path::Path::new(p).exists()), "{got:?}");
            return;
        }
        assert_eq!(got.verdict, "resolved", "{got:?}");
        assert_eq!(got.worker.as_deref(), Some("af1790-worker"));
        assert_eq!(got.pid, Some(child.id()));
        assert!(got.lineage.as_deref().is_some_and(|l| l.to_lowercase().starts_with("python")), "{got:?}");
    }

    #[test]
    fn an_interpreter_is_named_with_its_script() {
        assert_eq!(short_command("/bin/bash /Users/x/Dev/amux/scripts/amuxhelper-poll.sh"), "bash amuxhelper-poll.sh");
        assert_eq!(short_command("bash -c echo hi"), "bash echo");
        assert_eq!(short_command("/usr/bin/curl -sk https://localhost:8824/api/board"), "curl");
        assert_eq!(short_command("-zsh"), "zsh");
        assert_eq!(short_command("/opt/homebrew/bin/python3 -u /tmp/probe.py x"), "python3 probe.py");
        assert_eq!(short_command(""), "");
    }

    /// A script that runs its client with a scrubbed environment: the client
    /// has no AMUX_SESSION, its parent shell does. The lookup names the
    /// parent's worker and records the chain; with no worker anywhere up the
    /// chain it still records the chain.
    #[test]
    fn a_client_without_a_session_is_named_from_its_parent_and_its_lineage_kept() {
        // The parent must be a process whose environment `ps -E` can read on
        // macOS (not an Apple binary such as /bin/sh), as a worker's agent is.
        let mut child = std::process::Command::new("python3")
            .args(["-c", "import os,subprocess; e=dict(os.environ); e.pop('AMUX_SESSION',None); subprocess.run(['/bin/sleep','30'],env=e)"])
            .env("AMUX_SESSION", "af1790-parent")
            .spawn()
            .expect("python3 runs");
        let sh = child.id();
        // The sleep is sh's child; wait for it to exist.
        let mut sleeper = None;
        for _ in 0..100 {
            let out = std::process::Command::new("/usr/bin/pgrep").args(["-P", &sh.to_string()]).output();
            if let Some(p) = out.ok().and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u32>().ok()) {
                sleeper = Some(p);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let sleeper = sleeper.expect("sleep started");
        let got = caller_of_pid(sleeper);
        let lone = {
            let mut c = std::process::Command::new("/bin/sleep").arg("30").env_remove("AMUX_SESSION").spawn().unwrap();
            let r = caller_of_pid(c.id());
            let _ = c.kill();
            let _ = c.wait();
            r
        };
        let _ = std::process::Command::new("/bin/kill").arg(sleeper.to_string()).status();
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(got.verdict, "resolved_parent", "{got:?}");
        assert_eq!(got.worker.as_deref(), Some("af1790-parent"));
        assert!(got.lineage.as_deref().is_some_and(|l| l.starts_with("sleep<")), "{got:?}");
        // A lone sleep under this test process: no worker unless the test
        // itself runs inside one, and the chain is kept either way.
        assert!(lone.lineage.as_deref().is_some_and(|l| l.starts_with("sleep")), "{lone:?}");
    }
}
