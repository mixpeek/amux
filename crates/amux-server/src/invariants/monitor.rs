//! The periodic driver (AMUX-2622).
//!
//! Binds the pure checks in [`super::checks`] to real system state and records
//! the results. The checks stay pure and table-driven precisely so their
//! negative controls can inject failures without a live fleet; this module is
//! the only place that touches the world.

use super::{checks, store, Confidence, InvariantResult, Status};
use crate::api::AppState;
use serde_json::json;
use std::collections::BTreeSet;

/// Tick interval. 30s is chosen against the spec's SLOs (§31: backend/DB worker
/// drift < 10s, stuck command < 30s) for the checks that are cheap; anything
/// needing faster detection belongs on a post-mutation hook, not here. A poll
/// interval is a ceiling on detection latency, never a substitute for a
/// postcondition at the mutation site.
/// pub so lib.rs registers the cadence this loop actually sleeps with
/// `runtime_jobs::registry`, instead of a second copy of the number.
pub const TICK_SECS: u64 = 30;

/// Run every registered invariant once against live state.
///
/// Returns the results rather than only persisting them so the HTTP handler can
/// serve a FRESH evaluation on demand — a health endpoint that can only replay
/// the last poll cannot answer "is it broken right now".
/// Where `evaluate_all`'s wall time goes, per section, from its last run.
///
/// AMUX-3836. `/api/health/invariants` was filed as a latency outlier at 26.4s
/// and the card's stock verdict said to look at the individual request. It was
/// wrong in the direction that wastes the most time: measured three times at a
/// QUIETER host load than the sample, the endpoint costs 6.5-9.4s every time.
/// The 26s was that baseline under a load spike, so the endpoint sits one spike
/// from the 10s threshold permanently, and `/api/board` answering in 0.3s in
/// the same breath rules out "the server is slow".
///
/// What no instrument could say is WHICH of the 17 sections spends it, which is
/// the only question worth asking next. `/api/debug/invariants` is 16ms because
/// it replays stored results, so it could not answer either. This records it.
static SECTION_MS: std::sync::OnceLock<std::sync::Mutex<Option<SectionTiming>>> =
    std::sync::OnceLock::new();

/// One `evaluate_all` run's cost, broken down.
#[derive(Debug, Clone, Default)]
pub struct SectionTiming {
    /// Unix seconds when the run finished, so a stale breakdown is visible as
    /// stale rather than being read as current.
    pub at: f64,
    pub total_ms: f64,
    /// `(section label, ms, results added)`, in evaluation order.
    pub sections: Vec<(&'static str, f64, usize)>,
}

/// Accumulates section costs during a run. Not a general timer: it exists so
/// each `mark` can attribute the elapsed time to the checks that appeared in
/// `out` since the previous mark, which makes the label and the count agree by
/// construction instead of by a comment.
struct SectionTimer {
    started: std::time::Instant,
    last: std::time::Instant,
    prev_len: usize,
    sections: Vec<(&'static str, f64, usize)>,
}

impl SectionTimer {
    fn new() -> Self {
        let now = std::time::Instant::now();
        Self {
            started: now,
            last: now,
            prev_len: 0,
            sections: Vec::new(),
        }
    }

    fn mark(&mut self, out: &[InvariantResult], label: &'static str) {
        let now = std::time::Instant::now();
        self.sections.push((
            label,
            now.duration_since(self.last).as_secs_f64() * 1000.0,
            out.len().saturating_sub(self.prev_len),
        ));
        self.last = now;
        self.prev_len = out.len();
    }

    /// Split from `finish` so the accounting is testable without writing the
    /// process-global slot, which a test cannot assert on without racing every
    /// other test that evaluates.
    fn into_timing(self) -> SectionTiming {
        SectionTiming {
            at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64(),
            total_ms: self.started.elapsed().as_secs_f64() * 1000.0,
            sections: self.sections,
        }
    }

    fn finish(self) {
        let t = self.into_timing();
        if let Ok(mut g) = SECTION_MS.get_or_init(Default::default).lock() {
            *g = Some(t);
        }
    }
}

/// The last run's breakdown, or `None` if `evaluate_all` has not run in this
/// process yet. `None` is deliberately distinct from an empty section list: a
/// breakdown that has never been measured must not be served as one that
/// measured nothing (ethos rule 4).
pub fn last_section_timing() -> Option<SectionTiming> {
    SECTION_MS
        .get_or_init(Default::default)
        .lock()
        .ok()
        .and_then(|g| g.clone())
}

/// Fold two recency readings into the NEWEST (AMUX-4753).
///
/// SQL groups by raw path and Rust folds those into a route shape, so one shape
/// accumulates a `MAX(ts)` from each of its paths. Newest has to win: taking the
/// oldest, or letting the last row seen overwrite, reports a shape as stale
/// while one of its paths was called a minute ago — and stale is exactly what a
/// reader now uses to decide whether a finding is live.
///
/// Extracted rather than inlined because it was not testable inlined. Written
/// inline first, it survived a mutation from `max` to `min` with the whole suite
/// green, which is a rule nothing tested.
fn newest(current: Option<f64>, incoming: Option<f64>) -> Option<f64> {
    match (current, incoming) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, b) => b,
    }
}

/// Section 1a's per-route totals over the request log's recent window, kept
/// between passes. Hog RCA 20261029-134000: regrouping the whole 14-day log
/// every pass (6.8M rows, 29,951 method+path groups) took 16.6 s of a 24 s
/// pass, every 30 s, with the server at 836% CPU. 5671d2e96 rebuilt it every 10
/// minutes instead, and that single query grew to 116-118 s once the server was
/// busy: one read that long also stops SQLite checkpointing its WAL.
///
/// Now it is a sliding window. Each pass folds in the rows added since the last
/// one (by `id`, which only grows) and takes out the rows that aged out of the
/// window (a `ts` slice, from the index). The window ends a day short of the
/// log's retention, so a row leaves it before retention deletes it and its
/// subtraction always finds it. A full build runs every ROUTE_REBUILD_SECS as
/// a resync, in id ranges of ROUTE_BUILD_CHUNK rows, so no single read holds
/// the log for long.
///
/// The window is saved to `route-window.json` and a restart picks it up and
/// slides it forward. The builder restarts the server on every deploy, and a
/// full build reads the whole 2.3 GB table: 36.9 s on a652320f7 (32.5 s of it
/// SQL, the same 36.6 s from a plain sqlite3 client at load 31), 20 times in
/// five hours. Totals are kept per raw path and folded into route shapes when
/// read, so a saved window stays right when a deploy changes the route table.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
struct RouteAcc {
    ok: i64,
    n: i64,
    redirect: i64,
    client_err: i64,
    server_err: i64,
    unavailable: i64,
    /// Newest `ts` in the group, so a finding can say how old it is (AMUX-4753).
    last_seen: Option<f64>,
}
struct RouteWindow {
    built_at: f64,
    /// The window's start the totals are taken from.
    lo: f64,
    last_id: i64,
    /// Totals per (method, raw path).
    groups: std::collections::HashMap<(String, String), RouteAcc>,
    /// When the window was last written to its file.
    saved_at: f64,
    /// Raw path -> route shape, so each distinct path is normalized once.
    /// normalize_target_verb scores a path against all ~1,250 routes; the
    /// chunked boot build sees each raw path once per chunk, ~263k lookups for
    /// ~30k distinct paths, and that took 106.8 s of a 33-chunk build on
    /// 3027f2512 while each chunk's SQL took 0.18 s in the sqlite3 shell.
    shapes: std::collections::HashMap<String, String>,
    /// Time spent in normalize_target_verb and how many paths it ran on, so a
    /// slow build says whether the time went to SQL or to route matching
    /// (the memo above did not move a 34-chunk boot build: 84.8 s on f7ff7741b).
    normalize_ms: f64,
    normalized: usize,
    /// How many times the memo was full and pruned to the window's paths.
    pruned: usize,
}
/// Past this many remembered paths the memo starts over, so an unbounded set
/// of distinct paths cannot grow it forever.
const ROUTE_SHAPES_MAX: usize = 200_000;
const ROUTE_REBUILD_SECS: f64 = 6.0 * 3600.0;
const ROUTE_BUILD_CHUNK: i64 = 200_000;
/// How often a sliding window is written back to its file between rebuilds.
const ROUTE_SAVE_SECS: f64 = 600.0;
/// Bump when the saved layout changes; an older file is rebuilt instead.
const ROUTE_SAVE_VERSION: u32 = 1;
static ROUTE_WINDOW: std::sync::Mutex<Option<RouteWindow>> = std::sync::Mutex::new(None);

/// One day short of how long the request log keeps routine reads (at most 14
/// days): past that a route's failures are still there and its successes are not.
fn route_window_secs() -> f64 {
    use crate::api::request_log::{retain_days_config, routine_days_config};
    (retain_days_config().min(routine_days_config()).min(14.0) - 1.0).max(1.0) * 86400.0
}

/// Fold `(method, raw path)` aggregates for the rows `where_sql` selects into
/// `w`, added (`sign` 1) or taken out (-1). TWO-STAGE AGGREGATION,
/// deliberately: the grouping key is `normalize_target_verb`, a Rust function,
/// so SQL collapses to (method, raw path) and `route_rows` folds those into
/// shapes. 503 is summed apart from the rest of the 5xx band (AMUX-4545)
/// and 3xx counts as the route answering (AMUX-4753).
fn route_fold(
    conn: &rusqlite::Connection,
    where_sql: &str,
    params: &[&dyn rusqlite::ToSql],
    w: &mut RouteWindow,
    sign: i64,
) -> rusqlite::Result<()> {
    let sql = format!(
        "SELECT method, path, \
                SUM(CASE WHEN status >= 200 AND status < 300 THEN 1 ELSE 0 END), \
                COUNT(*), \
                SUM(CASE WHEN status >= 400 AND status < 500 THEN 1 ELSE 0 END), \
                SUM(CASE WHEN status >= 500 THEN 1 ELSE 0 END), \
                SUM(CASE WHEN status = 503 THEN 1 ELSE 0 END), \
                SUM(CASE WHEN status >= 300 AND status < 400 THEN 1 ELSE 0 END), \
                MAX(ts), MAX(id) \
         FROM _amux_request_log WHERE {where_sql} GROUP BY method, path"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            [r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?, r.get::<_, i64>(7)?],
            r.get::<_, Option<f64>>(8)?,
            r.get::<_, i64>(9)?,
        ))
    })?;
    for row in rows {
        let (method, path, [ok, n, c4, c5, c503, c3], last, max_id) = row?;
        let e = w.groups.entry((method, path)).or_default();
        e.ok += sign * ok;
        e.n += sign * n;
        e.redirect += sign * c3;
        e.client_err += sign * c4;
        e.server_err += sign * c5;
        e.unavailable += sign * c503;
        if sign > 0 {
            e.last_seen = newest(e.last_seen, last);
            w.last_id = w.last_id.max(max_id);
        }
    }
    if sign < 0 {
        w.groups.retain(|_, a| a.n > 0);
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedRouteWindow {
    version: u32,
    built_at: f64,
    lo: f64,
    last_id: i64,
    groups: Vec<(String, String, RouteAcc)>,
}

fn route_window_save(w: &RouteWindow, file: &std::path::Path) -> Result<(), String> {
    let saved = SavedRouteWindow {
        version: ROUTE_SAVE_VERSION,
        built_at: w.built_at,
        lo: w.lo,
        last_id: w.last_id,
        groups: w.groups.iter().map(|((m, p), a)| (m.clone(), p.clone(), a.clone())).collect(),
    };
    let bytes = serde_json::to_vec(&saved).map_err(|e| e.to_string())?;
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, file).map_err(|e| format!("{}: {e}", file.display()))
}

/// The saved window, if it is current enough to slide forward: written by a
/// build less than ROUTE_REBUILD_SECS ago, in this layout, and not ahead of the
/// log (a replaced database starts its ids over).
fn route_window_load(file: &std::path::Path, conn: &rusqlite::Connection, now: f64) -> Result<RouteWindow, String> {
    let bytes = std::fs::read(file).map_err(|e| e.to_string())?;
    let saved: SavedRouteWindow = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if saved.version != ROUTE_SAVE_VERSION {
        return Err(format!("layout {} is not {ROUTE_SAVE_VERSION}", saved.version));
    }
    let age = now - saved.built_at;
    if !(0.0..ROUTE_REBUILD_SECS).contains(&age) {
        return Err(format!("built {age:.0} s ago"));
    }
    let max_id: Option<i64> = conn
        .query_row("SELECT MAX(id) FROM _amux_request_log", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if saved.last_id > max_id.unwrap_or(0) {
        return Err(format!("saved through id {} but the log ends at {:?}", saved.last_id, max_id));
    }
    Ok(RouteWindow {
        built_at: saved.built_at,
        lo: saved.lo,
        last_id: saved.last_id,
        groups: saved.groups.into_iter().map(|(m, p, a)| ((m, p), a)).collect(),
        saved_at: now,
        shapes: Default::default(),
        normalize_ms: 0.0,
        normalized: 0,
        pruned: 0,
    })
}

/// Section 1a's route rows for the `window_secs` before `now`, from `cache`:
/// built in id chunks when missing or older than ROUTE_REBUILD_SECS, otherwise
/// slid forward (new rows in, aged rows out). A failed build keeps the
/// previous window. With `file`, an empty cache is first loaded from it, and
/// the window is written back after a build and every ROUTE_SAVE_SECS.
fn route_window(
    cache: &mut Option<RouteWindow>,
    conn: &rusqlite::Connection,
    now: f64,
    window_secs: f64,
    file: Option<&std::path::Path>,
) -> Vec<checks::RouteOutcomeRow> {
    let lo = now - window_secs;
    if let (None, Some(file)) = (cache.as_ref(), file) {
        if file.exists() {
            match route_window_load(file, conn, now) {
                Ok(w) => {
                    tracing::info!(age_s = (now - w.built_at) as u64, last_id = w.last_id, measured = true, n_considered = w.groups.len(),
                        verdict = "route_window_loaded", "section 1a picked up its saved route window");
                    *cache = Some(w);
                }
                Err(why) => tracing::info!(why = %why, measured = true, n_considered = 0,
                    verdict = "route_window_load_rejected", "section 1a rebuilds its route window instead of loading the saved one"),
            }
        }
    }
    let rebuild = cache.as_ref().is_none_or(|w| now - w.built_at >= ROUTE_REBUILD_SECS);
    if rebuild {
        let started = std::time::Instant::now();
        let shapes = cache.as_mut().map(|w| std::mem::take(&mut w.shapes)).unwrap_or_default();
        let mut w = RouteWindow { built_at: now, lo, last_id: 0, groups: Default::default(), saved_at: 0.0, shapes, normalize_ms: 0.0, normalized: 0, pruned: 0 };
        let built = (|| -> rusqlite::Result<i64> {
            let (first, last): (Option<i64>, Option<i64>) = conn.query_row(
                "SELECT MIN(id), MAX(id) FROM _amux_request_log WHERE ts >= ?1",
                [lo],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let (Some(first), Some(last)) = (first, last) else { return Ok(0) };
            let mut chunks = 0;
            let mut from = first;
            while from <= last {
                let to = from + ROUTE_BUILD_CHUNK;
                route_fold(conn, "id >= ?1 AND id < ?2 AND ts >= ?3", &[&from, &to, &lo], &mut w, 1)?;
                from = to;
                chunks += 1;
            }
            w.last_id = w.last_id.max(last);
            Ok(chunks)
        })();
        match built {
            Ok(chunks) => {
                let ms = started.elapsed().as_millis() as u64;
                if ms > 5000 {
                    tracing::warn!(ms, chunks, groups = w.groups.len(), measured = true, n_considered = w.groups.len(),
                        verdict = "route_window_rebuild_slow", "section 1a rebuilt its route window slowly");
                } else {
                    tracing::info!(ms, chunks, groups = w.groups.len(), measured = true, n_considered = w.groups.len(),
                        verdict = "route_window_rebuilt", "section 1a rebuilt its route window");
                }
                *cache = Some(w);
            }
            Err(e) => tracing::warn!(error = %e, measured = false, n_considered = 0,
                verdict = "route_window_rebuild_failed", "section 1a could not read the request log; keeping the previous window"),
        }
    } else if let Some(w) = cache.as_mut() {
        let since_id = w.last_id;
        if let Err(e) = route_fold(conn, "id > ?1", &[&since_id], w, 1) {
            tracing::warn!(error = %e, measured = false, n_considered = 0,
                verdict = "route_window_update_failed", "section 1a could not read new request-log rows");
        }
        if lo > w.lo {
            let (old_lo, last) = (w.lo, w.last_id);
            match route_fold(conn, "ts >= ?1 AND ts < ?2 AND id <= ?3", &[&old_lo, &lo, &last], w, -1) {
                Ok(()) => w.lo = lo,
                Err(e) => tracing::warn!(error = %e, measured = false, n_considered = 0,
                    verdict = "route_window_age_out_failed", "section 1a could not take aged rows out of its window"),
            }
        }
    }
    let Some(w) = cache.as_mut() else { return Vec::new() };
    if let Some(file) = file {
        if now - w.saved_at >= ROUTE_SAVE_SECS {
            w.saved_at = now;
            if let Err(e) = route_window_save(w, file) {
                tracing::warn!(error = %e, measured = false, n_considered = 0,
                    verdict = "route_window_save_failed", "section 1a could not save its route window; a restart will rebuild it");
            }
        }
    }
    route_rows(w)
}

/// The window's raw-path totals folded into route shapes, normalizing each
/// distinct path once per process (the memo in `shapes`).
fn route_rows(w: &mut RouteWindow) -> Vec<checks::RouteOutcomeRow> {
    route_rows_capped(w, ROUTE_SHAPES_MAX)
}

/// `route_rows` with the memo's cap as a parameter, so a test can reach it.
///
/// THE CAP NEVER GOES BELOW THE WINDOW'S OWN PATHS, and a full memo drops only
/// paths that left the window. It used to clear outright at 200,000: the Mac's
/// window held 328,579 distinct paths (2026-11-27), so every pass cleared the
/// memo and re-scored about 330,000 paths against ~1,250 routes, and the server
/// sat at 100-480% CPU between deploys (hog RCA 20261127-190030). The memo is
/// still bounded, by the window, which ages out on its own.
fn route_rows_capped(w: &mut RouteWindow, cap: usize) -> Vec<checks::RouteOutcomeRow> {
    let cap = cap.max(w.groups.len());
    let mut by_shape: std::collections::HashMap<(String, String), RouteAcc> = Default::default();
    for ((method, path), a) in &w.groups {
        let shape = match w.shapes.get(path) {
            Some(shape) => shape.clone(),
            None => {
                if w.shapes.len() >= cap {
                    let before = w.shapes.len();
                    let live: std::collections::HashSet<&str> = w.groups.keys().map(|(_, p)| p.as_str()).collect();
                    w.shapes.retain(|p, _| live.contains(p.as_str()));
                    w.pruned += 1;
                    tracing::info!(before, after = w.shapes.len(), cap, measured = true, n_considered = before,
                        verdict = "route_shapes_pruned", "section 1a's route-shape memo was full; dropped the paths that left the window");
                }
                let t = std::time::Instant::now();
                let shape = crate::api::request_log::normalize_target_verb(path);
                w.normalize_ms += t.elapsed().as_secs_f64() * 1000.0;
                w.normalized += 1;
                w.shapes.insert(path.clone(), shape.clone());
                shape
            }
        };
        let e = by_shape.entry((method.clone(), shape)).or_default();
        e.ok += a.ok;
        e.n += a.n;
        e.redirect += a.redirect;
        e.client_err += a.client_err;
        e.server_err += a.server_err;
        e.unavailable += a.unavailable;
        e.last_seen = newest(e.last_seen, a.last_seen);
    }
    by_shape
        .into_iter()
        .map(|((method, shape), a)| checks::RouteOutcomeRow {
            method,
            shape,
            n: a.n,
            ok: a.ok,
            redirect: a.redirect,
            client_err: a.client_err,
            server_err: a.server_err,
            unavailable: a.unavailable,
            last_seen: a.last_seen,
        })
        .collect()
}

pub async fn evaluate_all(state: &AppState) -> Vec<InvariantResult> {
    let mut out = Vec::new();
    let mut tm = SectionTimer::new();

    // -- 1. route contract: do shipped clients call routes that exist?
    let mounted: Vec<(&str, &[&str])> = crate::api::request_log::ROUTE_TABLE
        .iter()
        .map(|e| (e.path, e.methods))
        .collect();
    let callers = extract_caller_paths();
    out.extend(checks::route_callers_have_routes(&mounted, &callers));

    tm.mark(&out, "1. route contract");

    // -- 1b. (macOS) does every fresh test binary put a panel on the owner's
    // screen? (GitHub #548)
    if cfg!(target_os = "macos") {
        out.extend(checks::worker_launcher_is_developer_tool(worker_launcher_developer_tool().await));
        tm.mark(&out, "1b. developer tools exemption");
    }

    // -- 1a. do the routes that EXIST actually answer? (AF-453)
    //
    // Section 1 checks existence and passes `GET /api/workers/{id}` cleanly
    // while it returns 2xx for 0 of 15 calls. These are two different questions
    // and only one of them had a check.
    //
    // TWO-STAGE AGGREGATION, deliberately. The grouping key is
    // `normalize_target_verb`, a Rust function, so SQL cannot GROUP BY it. SQL
    // collapses to (method, RAW path) first, which is bounded by distinct paths
    // rather than by the 1.6M-row window, and Rust folds those into shapes.
    // Grouping in SQL by `family` instead would be cheaper and would report the
    // fleet clean: `/api/workers` is 4,016/4,394 healthy at family level because
    // `/api/workers/{id}/<verb>` drowns `/api/workers/{id}`.
    // Held for a while after a restart (startup stagger): the window's first
    // build scores every route shape, part of the boot warm-up. Unknown while
    // held, never a pass.
    let held = crate::runtime_jobs::boot_hold(crate::runtime_jobs::BOOT_ROUTE_WINDOW);
    match state.store.read() {
        _ if held.is_some() => out.push(InvariantResult::unknown(
            "route.mounted_routes_answer",
            format!("held {}s after the restart (startup stagger)", held.map(|d| d.as_secs()).unwrap_or(0)),
        )),
        Err(_) => out.push(InvariantResult::unknown(
            "route.mounted_routes_answer",
            "store unreadable",
        )),
        Ok(conn) => {
            let groups = {
                let mut cache = ROUTE_WINDOW.lock().unwrap_or_else(|p| p.into_inner());
                let file = crate::config::ServerConfig::from_process_env().amux_home.join("route-window.json");
                route_window(&mut cache, &conn, crate::config::now_f64(), route_window_secs(), Some(&file))
            };
            out.extend(checks::mounted_routes_answer(&groups, &mounted));
        }
    }
    tm.mark(&out, "1a. mounted routes answer");
    // -- 1b. no two lanes share a Claude conversation (AMUX-1730 / AMUX-2819).
    //
    // Reads the session meta files, which are the same store the resume path
    // reads `cc_conversation_id` from — so this cannot disagree with the thing
    // it describes.
    {
        let sessions_dir = crate::config::ServerConfig::from_process_env()
            .amux_home
            .join("sessions");
        let mut pairs: Vec<(String, String)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&sessions_dir) {
            for e in rd.flatten() {
                let p = e.path();
                let Some(fname) = p.file_name().and_then(|f| f.to_str()) else {
                    continue;
                };
                let Some(name) = fname.strip_suffix(".meta.json") else {
                    continue;
                };
                let Ok(text) = std::fs::read_to_string(&p) else {
                    continue;
                };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                if let Some(c) = v.get("cc_conversation_id").and_then(|c| c.as_str()) {
                    if !c.trim().is_empty() {
                        pairs.push((name.to_string(), c.trim().to_string()));
                    }
                }
            }
        }
        out.extend(checks::conversations_are_not_shared(&pairs));
    }

    tm.mark(&out, "1b. no two lanes share a Claude conversation");
    // -- 2. config provenance: did server.env reach the process?
    //
    // Reads the FILE and compares against the live process env. Deliberately
    // not against `ServerConfig.env`, which is the merged in-memory view and
    // would agree with itself by construction: the incident was that
    // `std::env::var()` call sites saw nothing while the config struct looked
    // correct, so the config struct is exactly the wrong oracle here.
    let env_path = crate::config::ServerConfig::from_process_env()
        .amux_home
        .join("server.env");
    match std::fs::read_to_string(&env_path) {
        Ok(text) => out.extend(checks::config_env_reaches_process(&text, &|k| {
            std::env::var(k).ok()
        })),
        Err(e) => out.push(InvariantResult::unknown(
            "config.env_reaches_process",
            format!("server.env unreadable: {e}"),
        )),
    }

    // AF-504: a stale index.lock is nobody's card, so a 20-minute stall went
    // unreported while every lane routed around it. This is the fleet-visible
    // half; AF-503 shipped the half that reaches the blocked lane.
    out.extend(
        git_index_lock_check(std::path::Path::new(
            &std::env::var("AMUX_REPO_ROOT").unwrap_or_else(|_| "/Users/owner/Dev/amux".into()),
        ))
        .await,
    );

    tm.mark(&out, "2. config provenance");
    // -- 3. queue liveness: is anything queued in front of an IDLE target?
    out.extend(steering_queue_check(state).await);

    tm.mark(&out, "3. queue liveness");
    // -- 4. status truth: does the card agree with the pane?
    out.extend(status_pane_check(state));

    tm.mark(&out, "4. status truth");
    // -- 5. is the report control plane up? (2026-08-13 fleet-wide outage)
    out.extend(self_reports_check(state));

    tm.mark(&out, "5. is the report control plane up?");
    // -- 5b. do the `ts` columns hold what their readers assume? (AF-184)
    out.extend(timestamp_units_check(state));
    out.extend(arrival_follows_boot_check(state));

    tm.mark(&out, "5b. do the `ts` columns hold what their readers assu");
    // -- 5c. every registered, non-archived lane actually has a live tmux
    // session (AMUX-48) — the log-signal half of INIT-1 that was never
    // shipped. Catches a session dying any way OTHER than the deploy-restart
    // path INIT-1's KillMode=process already covers (an OOM kill of the
    // pane, a manual kill, a crash).
    out.extend(registered_lanes_running_check(state).await);
    out.push(crate::backend::tmux_health::observe().await.invariant());

    tm.mark(&out, "5c. every registered, non-archived lane actually has");
    // -- 5d. did any pane's WHOLE systemd scope just get OOM-killed, not just
    // a process inside it? (AMUX-70) — the log signal for the incident that
    // filed this: a local cargo run OOM-killed took the whole interactive
    // session down with it.
    out.extend(pane_scope_oom_kill_check().await);

    tm.mark(&out, "5d. did any pane's WHOLE systemd scope just get OOM-");
    // -- 6. shared-checkout git guard: does the RUNNING hook match its committed
    // source? (AMUX-3033). AF-132: the committed side is read from HEAD at CHECK
    // time — these scripts deploy on COMMIT (install), not on binary rebuild, so
    // a sha baked at build time goes stale on every script-only commit and the
    // check then fires on the healthy state. The include_str! remains ONLY as
    // the no-repo fallback (cloud image), where the message hedges instead of
    // asserting a hand-edit.
    {
        const BAKED_GUARD: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/git-hooks/git-shared-guard.py"
        ));
        let repo = crate::api::self_update::repo_dir();
        // ORIGIN/MAIN FIRST, THEN HEAD (AF-1107): the source install.sh's
        // install_hook_from_head reads, in the same order. A shared checkout's
        // HEAD lags origin by hundreds of commits, so a hook installed from
        // origin/main read as "DRIFTED from HEAD" while it was exactly the
        // committed bytes (fa9954062dd9 installed == origin/main, HEAD
        // d0a5a83631d8, 2026-10-31).
        let read_head = |rel: &str| -> Option<String> {
            let dir = repo.as_ref()?;
            ["origin/main", "HEAD"].iter().find_map(|r| {
                let out = std::process::Command::new("git")
                    .args(["-C", &dir.to_string_lossy(), "show", &format!("{r}:{rel}")])
                    .output()
                    .ok()?;
                out.status
                    .success()
                    .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
            })
        };
        // Only a worktree copy that differs from this checkout's own HEAD is an
        // edit. A shared checkout lags origin by hundreds of commits, so its
        // clean file equals an install from that lagging HEAD, and the check
        // told the lane to commit it, which would revert origin (AF-1160).
        let read_worktree = |rel: &str| -> Option<String> {
            let dir = repo.as_ref()?;
            let on_disk = std::fs::read_to_string(dir.join(rel)).ok()?;
            let local_head = std::process::Command::new("git")
                .args(["-C", &dir.to_string_lossy(), "show", &format!("HEAD:{rel}")])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
            checks::uncommitted_edit(on_disk, local_head.as_deref())
        };
        let amux_home = crate::config::ServerConfig::from_process_env().amux_home;
        let runtime = std::fs::read_to_string(amux_home.join("hooks/git-shared-guard.py"))
            .map_err(|e| e.to_string());
        let head = read_head(checks::GIT_SHARED_GUARD.committed_path);
        let wt = read_worktree(checks::GIT_SHARED_GUARD.committed_path);
        out.extend(checks::installed_script_matches_committed(
            &checks::GIT_SHARED_GUARD,
            BAKED_GUARD,
            head.as_deref(),
            wt.as_deref(),
            runtime,
        ));

        // -- 6a. the REPORT hook, same rule, same function (AMUX-2936). It is
        // the D1 control plane and auto-compact's only token source, and it
        // spent months as an unversioned runtime file whose own header warned
        // about the forking that then happened anyway — a warning nobody reads
        // before editing is not a control.
        const BAKED_REPORT_HOOK: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/hooks/hook-report.sh"
        ));
        let runtime =
            std::fs::read_to_string(amux_home.join("hook-report.sh")).map_err(|e| e.to_string());
        let head = read_head(checks::REPORT_HOOK.committed_path);
        let wt = read_worktree(checks::REPORT_HOOK.committed_path);
        out.extend(checks::installed_script_matches_committed(
            &checks::REPORT_HOOK,
            BAKED_REPORT_HOOK,
            head.as_deref(),
            wt.as_deref(),
            runtime,
        ));

        // -- 6a'. the shared checkout is not bare (AF-1116).
        if let Some(dir) = repo.as_ref() {
            let cfg = dir.join(".git").join("config");
            out.push(checks::shared_config_is_not_bare(&cfg.to_string_lossy(), std::fs::read_to_string(&cfg).ok().as_deref()));
        }

        // -- 6b. the DEPLOY path is still ticking (AMUX-4809). launchd stopped
        // firing com.amux.server-rs-builder for 59 consecutive cycles and
        // NOTHING SAID SO: the log stopped, /health's `commit` quietly stopped
        // moving, and a human found it an hour later while wondering whether a
        // fix was live. Every lane's commits stopped deploying for that hour.
        //
        // The log's mtime is the signal because it is what the builder touches
        // every cycle, and it is observable without asking launchd anything.
        // That matters: `launchctl list` and `launchctl print` returned nothing
        // for this label AND for com.amux.server-rs while the latter was
        // definitely running, so a probe built on them cannot produce a
        // positive and is not evidence either way.
        //
        // A stat failure becomes Unknown inside the check, never a pass.
        let builder_log_age_s = std::fs::metadata(amux_home.join("logs/rust-auto-build.log"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs_f64());
        out.extend(checks::builder_has_ticked_recently(
            builder_log_age_s,
            checks::BUILDER_INTERVAL_S,
            checks::BUILDER_MAX_INTERVALS,
        ));
        // RECOVER, NOT ONLY REPORT (second outage 2026-09-26 22:35 to 00:30,
        // launchd's run count frozen at 4235 while the job read "pended
        // nondemand spawn = interval"; a manual `launchctl kickstart` started
        // it at once). The repo's harness rule treats a needed manual restart
        // as an amux defect, so the same threshold that fails the invariant
        // now asks launchd to start the job, bounded and logged.
        builder_kickstart_if_stalled(builder_log_age_s).await;
        // The SECOND question, which the one above structurally cannot answer:
        // is anything actually landing? (AMUX-4957)
        out.extend(served_commit_check().await);

        // The helper-model read router is the third consumer of the same
        // installed-script rule. Keeping it here means an uncommitted runtime
        // edit cannot silently change fleet-wide context routing.
        const BAKED_LARGE_READ_GUARD: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/hooks/large-read-guard.py"
        ));
        let runtime = std::fs::read_to_string(amux_home.join("hooks/large-read-guard.py"))
            .map_err(|e| e.to_string());
        let head = read_head(checks::LARGE_READ_GUARD.committed_path);
        let wt = read_worktree(checks::LARGE_READ_GUARD.committed_path);
        out.extend(checks::installed_script_matches_committed(
            &checks::LARGE_READ_GUARD,
            BAKED_LARGE_READ_GUARD,
            head.as_deref(),
            wt.as_deref(),
            runtime,
        ));
        // The boundary guard, same rule (Mac disk RCA 20261026-235522: an
        // installed-behind guard left the disk budget unmeasured for days).
        let runtime = std::fs::read_to_string(amux_home.join("hooks/boundary-guard.py"))
            .map_err(|e| e.to_string());
        let head = read_head(checks::BOUNDARY_GUARD.committed_path);
        let wt = read_worktree(checks::BOUNDARY_GUARD.committed_path);
        out.extend(checks::installed_script_matches_committed(
            &checks::BOUNDARY_GUARD,
            crate::api::boundaries::DEFAULT_GUARD,
            head.as_deref(),
            wt.as_deref(),
            runtime,
        ));
        // The gate that guard's tenant refusal names by path: missing is a fail.
        const BAKED_TENANT_GATE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/tenant-gate.sh"
        ));
        let gate_path = amux_home.join("hooks/tenant-gate.sh");
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&gate_path).ok().map(|m| m.permissions().mode() & 0o111 != 0)
        };
        let head = read_head(checks::TENANT_GATE.committed_path);
        let wt = read_worktree(checks::TENANT_GATE.committed_path);
        out.extend(checks::tenant_gate_installed(
            BAKED_TENANT_GATE,
            head.as_deref(),
            wt.as_deref(),
            std::fs::read_to_string(&gate_path),
            executable,
        ));

        // -- the repo's pre-push hook, same rule (AF-1129). No repo, or a linked
        // worktree whose .git is a file, reads as unreadable: Unknown, not a pass.
        const BAKED_PRE_PUSH: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/git-hooks/pre-push"
        ));
        let runtime = repo
            .as_ref()
            .ok_or_else(|| "no repo".to_string())
            .and_then(|d| std::fs::read_to_string(d.join(checks::PRE_PUSH_HOOK.runtime_path)).map_err(|e| e.to_string()));
        let head = read_head(checks::PRE_PUSH_HOOK.committed_path);
        let wt = read_worktree(checks::PRE_PUSH_HOOK.committed_path);
        out.extend(checks::installed_script_matches_committed(
            &checks::PRE_PUSH_HOOK,
            BAKED_PRE_PUSH,
            head.as_deref(),
            wt.as_deref(),
            runtime,
        ));
    }

    tm.mark(&out, "6. shared-checkout git guard");
    // -- 6b. and is anything WIRED to that script? The sha check above would
    // have passed green through the entire AMUX-2936 regression, because the
    // file it compares was correct the whole time and settings.json simply
    // pointed elsewhere. This is the leg that fails on the actual incident.
    out.extend(report_hooks_check());
    out.extend(large_read_hooks_check());

    tm.mark(&out, "6b. and is anything WIRED to that script? The sha ch");
    // -- 6c. are session reports ATTRIBUTED? (AF-67). The largest signal in the
    // request log had no automated consumer: autofix reads only status>=500 and
    // a report is a 200, so 7,708 unattributed reports/day were visible to
    // nobody until a human-named trigger happened to say "unattributed-http".
    out.extend(reports_attributed_check(state));
    out.extend(super::checks::controls_do_not_stick(
        crate::api::ui_stuck_snapshot().as_ref(),
        crate::config::now_f64() as u64,
        86_400,
    ));

    tm.mark(&out, "6c. are session reports ATTRIBUTED?");
    // -- 6c2. does the CURRENT staged-guard reach every checkout? (AF-410,
    // restored under AF-943 after 9c17d990 silently dropped it in a wholesale
    // merge-resolution rewrite of this file. See checks.rs for the incident.)
    out.extend(guard_reach_check(state));

    tm.mark(&out, "6c2. does the staged-guard reach every checkout?");
    // -- 6d. are auto-filed cards DISPATCHABLE? (AF-137: 215 session=NULL
    // reports invisible to auto-pickup's session-keyed predicate, both
    // halves reporting success for 11 days).
    out.extend(autofix_dispatchable_check(state));
    out.extend(todo_reachable_check(state).await);
    out.extend(argv_secret_check().await);
    out.extend(repeat_offer_check(state));
    out.extend(archived_terminal_check(state));
    out.extend(card_type_vocabulary_check(state));
    out.extend(board_list_read_check_paced(state));
    out.extend(task_graph_check(state));

    tm.mark(&out, "6d. are auto-filed cards DISPATCHABLE?");
    // -- 6f. does the frustrations LEDGER agree with the board? (AF-191).
    // `grep '^STATUS: open' frustrations.md` is that file's own documented
    // primary grep and it reported 78 while 52 of those entries had a card
    // already done or verified. The ledger and the cards were two stores of one
    // fact with nothing between them.
    out.extend(frustration_ledger_check(state));
    out.extend(schedule_kind_check(state));
    out.extend(schedule_target_check(state));
    out.extend(schedule_shell_owner_check(state));
    // AF-582: the announcement for an interrupted schedule fire already
    // existed (scheduler.rs's own AF-515 warn on startup) and reached
    // nobody — it fired 20 times through gtm-ticker's incident window and
    // the only consumer was the log file. This is the same fact surfaced
    // through a channel lanes already read (GET /api/health/invariants),
    // read-only and additive.
    out.extend(unrecorded_schedule_outcomes_check(state));
    // The run-row checks above need the scheduler to have fired. This one reads
    // the ABSENCE of fires: an enabled schedule silent past 3/2 of its cadence
    // (the stall watchdog SCHED-812 is the specimen that asked for it).
    out.extend(enabled_schedule_firing_check(state));

    tm.mark(&out, "6f. does the frustrations LEDGER agree with the boar");
    // -- 6e. is the invariant system's OWN evaluation log bounded? (AMUX-3489:
    // 8M rows / ~2GB from a flat 7-day retention on ~13 green rows/sec — the
    // watcher was the one thing no watcher covered).
    out.extend(result_log_bounded_check(state));

    tm.mark(&out, "6e. is the invariant system's OWN evaluation log bou");
    // -- 7. capture pipeline: does a DELIVERED user prompt reach the board?
    // (AMUX-3148). The mint's own comment names "the cmd_history.card_id NULL
    // rate" as its detector but nothing read it; this closes that loop.
    out.extend(capture_pipeline_check(state));

    tm.mark(&out, "7. capture pipeline");
    // -- 7b. did decomposition produce cards a stranger can execute and close?
    // The endpoint validates the write; this independent read catches any
    // second producer, legacy partial row, or later destructive edit.
    out.extend(decomposition_detail_check(state));

    tm.mark(&out, "7b. decomposition detail");
    // -- 8. provider launch agrees with its adapter (RR-0043 / AMUX-3153): does
    // the server launch each provider with the same binary its adapter — and its
    // capability report — describes? The launcher and the adapter are two
    // independent command constructions (the D6 seam), and nothing looked
    // between them until ollama shipped a bare `ollama run` under an adapter
    // advertising hooks=true. This joins them so the next divergence
    // self-announces instead of a lying capability report.
    out.extend(provider_launch_check());

    tm.mark(&out, "8. provider launch agrees with its adapter");
    // -- 10. host memory + kernel-panic tripwire (AMUX-3397): the 08-19
    // memory-exhaustion panic killed all 45 lanes and left no trace in any
    // amux instrument. The pressure check publishes the kernel's own verdict;
    // the panic check makes the artifact self-announce for a week instead of
    // waiting for a human to read /Library/Logs/DiagnosticReports.
    out.extend(host_memory_check());
    out.extend(kernel_panic_check());
    // AF-1683 (#505): a single non-worker process (fseventsd, 74 GB) held the
    // swap for four days with no instrument naming it. The host guard keeps
    // footprint streaks; this publishes the ones past the window.
    out.extend(checks::host_no_process_hoards_memory(
        crate::runtime_jobs::host_guard::current().as_ref().and_then(|p| p.memory.as_ref()),
    ));

    // AF-1826: a launchd job running a script from a checkout behind main.
    out.extend(checks::host_launchd_jobs_run_main(launchd_programs().as_deref()));

    tm.mark(&out, "10. host memory + kernel-panic tripwire");
    // -- 9. fire-alarm reachability: can the owner-alert channel reach a human?
    // (AMUX-3203). Both channels read healthy-enabled while neither had a
    // destination (0 push subs, empty phone), so five serious pages (a prod-down
    // and two security holes) dropped silently while 171 cards waited on the
    // owner. The per-send WARN only fires on a dropped page; this makes a
    // disconnected alarm a CONTINUOUS health failure instead.
    out.extend(alert_channel_check(state));

    tm.mark(&out, "9. fire-alarm reachability");

    // -- N. Nonterminal cards record what moves them, per status (AMUX-4540).
    match state.store.read() {
        Err(_) => {
            out.push(InvariantResult::unknown(
                "board.nonterminal_has_disposition",
                "store unreadable",
            ));
        }
        Ok(conn) => {
            let rows: Vec<checks::DispositionRow> = conn
                .prepare(
                    "SELECT id, status, next_action, session, COALESCE(type,'code'), \
                            COALESCE(NULLIF(TRIM(ask_question),''), NULLIF(TRIM(decision_question),'')), \
                            reviewer, \
                            COALESCE(NULLIF(TRIM(blocked_on),''), NULLIF(TRIM(waiting_on),'')), \
                            COALESCE(TRIM(depends_on),'') NOT IN ('', '[]'), \
                            callback_session \
                     FROM issues WHERE deleted IS NULL AND COALESCE(archived,0) = 0",
                )
                .and_then(|mut stmt| {
                    stmt.query_map([], |r| {
                        Ok(checks::DispositionRow {
                            id: r.get(0)?,
                            status: r.get(1)?,
                            next_action: r.get(2)?,
                            session: r.get(3)?,
                            item_type: r.get(4)?,
                            ask: r.get(5)?,
                            reviewer: r.get(6)?,
                            waiting_on: r.get(7)?,
                            has_dependency: r.get(8)?,
                            callback_session: r.get(9)?,
                        })
                    })
                    .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
                })
                .unwrap_or_default();
            out.extend(checks::nonterminal_has_disposition(&rows));
        }
    }
    tm.mark(&out, "N. nonterminal disposition");

    // -- 12. does an f64 read back from JSON as the f64 that was written? (AF-595)
    out.extend(checks::f64_survives_json_roundtrip(&f64_roundtrip_probes()));
    tm.mark(&out, "12. f64 JSON round trip");

    // -- 13. does every kept version still have its content? (universal versioning)
    let read = tokio::task::spawn_blocking(|| crate::api::versions::missing_blobs().map_err(|e| e.to_string()))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    out.extend(checks::versions_rows_have_blobs(read));
    tm.mark(&out, "13. version blobs present");

    tm.finish();
    out
}

/// Probe values for [`checks::f64_survives_json_roundtrip`] (AF-595): the two
/// epoch f64s CI actually failed on, plus two built from THIS process's clock
/// so the check measures the running server rather than two constants a future
/// parser could happen to get right.
///
/// The round trip is done HERE and the comparison in `checks`, so the
/// comparator stays pure and its negative control can inject the drift.
fn f64_roundtrip_probes() -> Vec<(f64, f64)> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    [
        1788887412.4197621_f64,
        1788859526.4033027_f64,
        now,
        now - 10.0,
    ]
    .into_iter()
    .map(|wrote| {
        // A round trip that ERRORS is a failed round trip, not a skip:
        // NAN compares unequal, so it reaches the check as a drift.
        let read = serde_json::to_string(&wrote)
            .ok()
            .and_then(|t| serde_json::from_str::<f64>(&t).ok())
            .unwrap_or(f64::NAN);
        (wrote, read)
    })
    .collect()
}

#[cfg(test)]
mod boot_arrival_window_tests {
    use super::BootArrivalWindow;

    fn log() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE _amux_request_log (ts REAL, boot_at REAL);").unwrap();
        c
    }

    #[test]
    fn later_passes_read_only_new_rows_and_old_rows_age_out() {
        let c = log();
        let mut w = BootArrivalWindow::default();
        c.execute_batch("INSERT INTO _amux_request_log VALUES (100, 50), (110, 120), (120, NULL);")
            .unwrap();
        assert_eq!(w.advance(&c, 130.0, 100.0, 1000).unwrap(), Some((2, 1)));
        let seen = w.last_rowid;
        c.execute_batch("INSERT INTO _amux_request_log VALUES (200, 50);").unwrap();
        // A row the window already counted is never read again: rewriting
        // one behind the rowid mark changes nothing.
        c.execute_batch("UPDATE _amux_request_log SET boot_at = 999 WHERE rowid = 1;").unwrap();
        assert_eq!(w.advance(&c, 205.0, 100.0, 1000).unwrap(), Some((3, 1)));
        assert!(w.last_rowid > seen);
        // At now=299 the first bucket (newest ts 120) is older than 199 and
        // leaves; the bucket holding ts 200 is still inside.
        assert_eq!(w.advance(&c, 299.0, 100.0, 1000).unwrap(), Some((1, 0)));
        assert_eq!(w.advance(&c, 301.0, 100.0, 1000).unwrap(), Some((0, 0)));
    }

    /// The first pass after a boot reads at most `chunk` rows, reports
    /// unmeasured until it has caught up, and then reports the same counts a
    /// single full scan would, starting at the window's first row.
    #[test]
    fn seeding_is_bounded_per_pass_and_ends_with_the_full_count() {
        let c = log();
        // Rows before the window (ts 10) must never be read or counted.
        c.execute_batch("INSERT INTO _amux_request_log VALUES (10, 50), (10, 50);").unwrap();
        for i in 0..10 {
            let boot = if i % 2 == 0 { "50" } else { "NULL" };
            c.execute_batch(&format!("INSERT INTO _amux_request_log VALUES ({}, {boot});", 100 + i))
                .unwrap();
        }
        let mut w = BootArrivalWindow::default();
        let mut passes = 0;
        let got = loop {
            passes += 1;
            assert!(passes < 20, "seeding never caught up");
            let before = w.last_rowid;
            match w.advance(&c, 150.0, 100.0, 3).unwrap() {
                Some(r) => break r,
                None => {
                    let read = w.last_rowid.unwrap() - before.unwrap_or(2);
                    assert!(read <= 3, "a seeding pass read {read} rows, past its chunk");
                }
            }
        };
        assert_eq!(got, (5, 0), "five rows in the window carry a boot_at");
        assert_eq!(w.seeded_rows, 10, "only the window's rows were read");
        assert!(passes >= 4, "10 rows at 3 per pass take at least 4 passes, took {passes}");
    }
}

#[cfg(test)]
mod f64_roundtrip_wiring_tests {
    /// AF-595's check is REGISTERED, not merely written. Deleting its call
    /// site in `evaluate_all` reddens nothing else: the section/mark counter
    /// in `section_timing_tests` stays balanced because the section comment
    /// goes with it, and `checks`'s own unit tests keep passing on a function
    /// nobody calls. An unregistered invariant is silence that reads as health.
    #[test]
    fn the_route_window_normalizes_each_raw_path_once() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _amux_request_log (id INTEGER PRIMARY KEY, ts REAL NOT NULL, method TEXT, path TEXT, status INTEGER);",
        )
        .unwrap();
        let now = 2_000_000_000.0;
        for path in ["/api/board/AMUX-1", "/api/board/AMUX-2", "/api/board/AMUX-1"] {
            conn.execute(
                "INSERT INTO _amux_request_log (ts, method, path, status) VALUES (?1, 'GET', ?2, 200)",
                rusqlite::params![now - 10.0, path],
            )
            .unwrap();
        }
        let mut cache = None;
        super::route_window(&mut cache, &conn, now, 1000.0, None);
        let w = cache.as_ref().unwrap();
        // Two distinct raw paths, each remembered with the shape it folds into.
        assert_eq!(w.shapes.len(), 2, "{:?}", w.shapes);
        assert_eq!(w.normalized, 2, "each distinct path is normalized once, and counted");
        let want = crate::api::request_log::normalize_target_verb("/api/board/AMUX-1");
        assert_eq!(w.shapes.get("/api/board/AMUX-1"), Some(&want));
        // A rebuild keeps what it learned.
        super::route_window(&mut cache, &conn, now + super::ROUTE_REBUILD_SECS + 1.0, 1000.0 + super::ROUTE_REBUILD_SECS, None);
        assert_eq!(cache.as_ref().unwrap().shapes.len(), 2);
    }

    #[test]
    fn a_window_with_more_paths_than_the_memo_cap_does_not_renormalize_every_pass() {
        // Hog RCA 20261127-190030: 328,579 distinct paths against a 200,000
        // cap cleared the memo on every pass. Here the cap is 1 and the window
        // holds 3 paths: the first pass scores each once, the second none.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _amux_request_log (id INTEGER PRIMARY KEY, ts REAL NOT NULL, method TEXT, path TEXT, status INTEGER);",
        )
        .unwrap();
        let now = 2_000_000_000.0;
        for path in ["/api/board/AMUX-1", "/api/board/AMUX-2", "/api/board/AMUX-3"] {
            conn.execute(
                "INSERT INTO _amux_request_log (ts, method, path, status) VALUES (?1, 'GET', ?2, 200)",
                rusqlite::params![now - 10.0, path],
            )
            .unwrap();
        }
        let mut cache = None;
        super::route_window(&mut cache, &conn, now, 1000.0, None);
        let w = cache.as_mut().unwrap();
        w.shapes.clear();
        w.normalized = 0;
        let first = super::route_rows_capped(w, 1);
        assert_eq!(w.normalized, 3, "the first pass scores each path once");
        let second = super::route_rows_capped(w, 1);
        assert_eq!(w.normalized, 3, "a second pass over the same window scores none again");
        assert_eq!(w.pruned, 0, "a cap below the window's own paths is raised to them, so nothing is pruned");
        assert_eq!(first.len(), second.len());
        // A path that left the window is what a full memo drops.
        w.shapes.insert("/gone".into(), "/gone".into());
        w.groups.retain(|(_, p), _| p != "/api/board/AMUX-3");
        w.groups.insert(("GET".into(), "/api/board/AMUX-4".into()), Default::default());
        super::route_rows_capped(w, 1);
        assert!(!w.shapes.contains_key("/gone"), "a stale path is pruned: {:?}", w.shapes.keys());
        assert!(w.shapes.contains_key("/api/board/AMUX-4"));
        assert_eq!(w.normalized, 4, "only the new path was scored");
        assert_eq!(w.pruned, 1, "one prune made room");
    }

    #[test]
    fn a_restart_picks_up_the_saved_route_window_instead_of_rebuilding() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _amux_request_log (id INTEGER PRIMARY KEY, ts REAL NOT NULL, method TEXT, path TEXT, status INTEGER);",
        )
        .unwrap();
        let add = |ts: f64, status: i64| {
            conn.execute(
                "INSERT INTO _amux_request_log (ts, method, path, status) VALUES (?1, 'GET', '/api/board', ?2)",
                rusqlite::params![ts, status],
            )
            .unwrap();
        };
        let now = 2_000_000_000.0;
        add(now - 100.0, 200);
        add(now - 90.0, 500);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("route-window.json");
        let total = |rows: &[super::checks::RouteOutcomeRow]| rows.iter().map(|r| (r.n, r.server_err)).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let mut cache = None;
        assert_eq!(total(&super::route_window(&mut cache, &conn, now, 1000.0, Some(&file))), (2, 1));
        assert!(file.exists(), "a build writes the window to its file");
        // A restart: nothing in memory. A row the build counted is gone from the
        // log, so a rebuild would read (1, 1); the loaded window still has it,
        // and the row added since is folded in.
        conn.execute("DELETE FROM _amux_request_log WHERE ts = ?1", [now - 100.0]).unwrap();
        add(now + 5.0, 503);
        let mut restarted = None;
        assert_eq!(total(&super::route_window(&mut restarted, &conn, now + 30.0, 1000.0, Some(&file))), (3, 2), "the restart rebuilt instead of loading");
        // A window saved longer ago than the resync interval is rebuilt.
        let mut stale = None;
        let later = now + super::ROUTE_REBUILD_SECS + 1.0;
        assert_eq!(total(&super::route_window(&mut stale, &conn, later, 1000.0 + super::ROUTE_REBUILD_SECS, Some(&file))), (2, 2));
        // So is one saved ahead of the log, as after the database is replaced:
        // a rebuild reads (1, 1) once another row is gone; a load would keep (2, 2).
        conn.execute("DELETE FROM _amux_request_log WHERE ts = ?1", [now - 90.0]).unwrap();
        std::fs::write(&file, std::fs::read_to_string(&file).unwrap().replace("\"last_id\":", "\"last_id\":9")).unwrap();
        let mut replaced = None;
        assert_eq!(total(&super::route_window(&mut replaced, &conn, later + 30.0, 1000.0 + super::ROUTE_REBUILD_SECS, Some(&file))), (1, 1), "a window saved ahead of the log was loaded");
    }

    #[test]
    fn rows_that_age_out_of_the_route_window_leave_it_without_a_rebuild() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _amux_request_log (id INTEGER PRIMARY KEY, ts REAL NOT NULL, method TEXT, path TEXT, status INTEGER);",
        )
        .unwrap();
        let now = 2_000_000_000.0;
        for (ts, status) in [(now - 900.0, 500), (now - 100.0, 200)] {
            conn.execute(
                "INSERT INTO _amux_request_log (ts, method, path, status) VALUES (?1, 'GET', '/api/board', ?2)",
                rusqlite::params![ts, status],
            )
            .unwrap();
        }
        let total = |rows: &[super::checks::RouteOutcomeRow]| rows.iter().map(|r| (r.n, r.server_err)).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let mut cache = None;
        assert_eq!(total(&super::route_window(&mut cache, &conn, now, 1000.0, None)), (2, 1));
        // 200 s later the 900 s-old 500 is past a 1000 s window: it leaves on
        // this pass, with no rebuild.
        assert_eq!(total(&super::route_window(&mut cache, &conn, now + 200.0, 1000.0, None)), (1, 0), "an aged-out row stayed in the window");
        // Later still the other row leaves too, and its group is dropped.
        assert!(super::route_window(&mut cache, &conn, now + 1000.0, 1000.0, None).is_empty());
    }

    #[test]
    fn the_route_window_folds_new_rows_between_rebuilds_instead_of_rescanning() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _amux_request_log (id INTEGER PRIMARY KEY, ts REAL NOT NULL, method TEXT, path TEXT, status INTEGER);",
        )
        .unwrap();
        let add = |ts: f64, status: i64| {
            conn.execute(
                "INSERT INTO _amux_request_log (ts, method, path, status) VALUES (?1, 'GET', '/api/board', ?2)",
                rusqlite::params![ts, status],
            )
            .unwrap();
        };
        let now = 2_000_000_000.0;
        add(now - 100.0, 200);
        add(now - 90.0, 500);
        let total = |rows: &[super::checks::RouteOutcomeRow]| rows.iter().map(|r| (r.n, r.server_err)).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let mut cache = None;
        assert_eq!(total(&super::route_window(&mut cache, &conn, now, 14.0 * 86400.0, None)), (2, 1));
        // A new failure shows on the next pass.
        add(now + 10.0, 503);
        assert_eq!(total(&super::route_window(&mut cache, &conn, now + 30.0, 14.0 * 86400.0, None)), (3, 2));
        // Between rebuilds the old rows are not read again: deleting one changes
        // nothing until the window is rebuilt.
        conn.execute("DELETE FROM _amux_request_log WHERE ts = ?1", [now - 100.0]).unwrap();
        assert_eq!(total(&super::route_window(&mut cache, &conn, now + 60.0, 14.0 * 86400.0, None)), (3, 2), "a pass between rebuilds rescanned the window");
        assert_eq!(total(&super::route_window(&mut cache, &conn, now + super::ROUTE_REBUILD_SECS + 1.0, 14.0 * 86400.0, None)), (2, 2), "the rebuild drops what left the log");
    }

    #[test]
    fn the_f64_roundtrip_check_is_actually_called_by_evaluate_all() {
        let src = include_str!("monitor.rs");
        let body = src
            .split_once("pub async fn evaluate_all(")
            .expect("evaluate_all exists")
            .1;
        let body = body.split_once("\n}\n").expect("its closing brace").0;
        assert!(
            body.contains("checks::f64_survives_json_roundtrip("),
            "serde.f64_survives_json_roundtrip is defined but not evaluated, so a \
             dropped float_roundtrip feature would announce nothing at runtime"
        );
    }
}

fn decomposition_detail_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "board.decomposed_tasks_have_comprehensive_details";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    let mut stmt = match conn.prepare(
        "SELECT i.id,i.title,i.desc,i.status,i.session,i.creator,COALESCE(i.type,'code'),i.epic, \
                i.depends_on,i.next_action,i.acceptance_criteria, \
                (SELECT GROUP_CONCAT(t.tag) FROM issue_tags t WHERE t.issue_id=i.id), \
                i.evidence,i.closed_at,COALESCE(i.created,0), \
                (SELECT COUNT(*) FROM _amux_task_artifacts a WHERE a.task_id=i.id) \
         FROM issues i WHERE i.source='decomposition' AND i.deleted IS NULL \
              AND COALESCE(i.archived,0)=0 ORDER BY i.created,i.id",
    ) {
        Ok(stmt) => stmt,
        Err(e) => {
            return vec![InvariantResult::unknown(
                ID,
                format!("query prepare failed: {e}"),
            )]
        }
    };
    let rows = match stmt
        .query_map([], |r| {
            let tags_raw: Option<String> = r.get(11)?;
            Ok(checks::DecompositionDetailRow {
                id: r.get(0)?,
                title: r.get(1)?,
                desc: r.get(2)?,
                status: r.get(3)?,
                session: r.get(4)?,
                creator: r.get(5)?,
                item_type: r.get(6)?,
                epic: r.get(7)?,
                depends_on: r.get(8)?,
                next_action: r.get(9)?,
                acceptance_criteria: r.get(10)?,
                tags: tags_raw
                    .unwrap_or_default()
                    .split(',')
                    .filter(|tag| !tag.is_empty())
                    .map(str::to_string)
                    .collect(),
                evidence: r.get(12)?,
                closed_at: r.get(13)?,
                created: r.get(14)?,
                artifact_count: r.get(15)?,
            })
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
    {
        Ok(rows) => rows,
        Err(e) => return vec![InvariantResult::unknown(ID, format!("query failed: {e}"))],
    };
    checks::decomposed_tasks_have_comprehensive_details(&rows)
}

/// AMUX-3203. Reads the SAME config keys and `push_subscriptions` table
/// `api::alerts` reads when it sends, so the check cannot disagree with the
/// sender. The verdict is reachability (config + subscription count); the recent
/// drop tally is corroborating evidence, computed from the `owner_alerts` ledger
/// whose `ts` is in SECONDS (unlike cmd_history's ms — the ethos rule 7 landmine).
fn alert_channel_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "alert.channel_can_deliver";
    let home = crate::config::amux_home();
    let ev = |k: &str| crate::api::settings::effective_env(&home, k);
    let push_enabled = ev("AMUX_URGENT_PUSH").unwrap_or_else(|| "1".into()) != "0";
    let sms_enabled = ev("AMUX_URGENT_SMS").unwrap_or_else(|| "1".into()) != "0";
    let phone_configured = !ev("AMUX_OWNER_PHONE").unwrap_or_default().trim().is_empty();
    let email_enabled = ev("AMUX_URGENT_EMAIL").unwrap_or_else(|| "1".into()) != "0";
    // Reachable only if a connected Gmail account has a plausibly-LIVE token. "An
    // account exists" is NOT enough: the alarm reached nobody during a cloud outage
    // because the selected account's refresh_token was dead (invalid_grant) while
    // it still had a token FILE (amux-cloud, 2026-08-16). Proxy for liveness: the
    // freshest token file was rewritten within EMAIL_TOKEN_STALE_S. An active
    // account refreshes its token ~hourly; the incident's dead account was a month
    // stale. It is a proxy, not a live refresh, but the sender now tries EVERY
    // account newest-first, so actual delivery is more robust than this check.
    const EMAIL_TOKEN_STALE_S: u64 = 14 * 24 * 3600;
    let email_reachable =
        crate::integrations::email::newest_token_age_secs_in(&home, std::time::SystemTime::now())
            .map(|age| age < EMAIL_TOKEN_STALE_S)
            .unwrap_or(false);

    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    let push_sub_count: usize = conn
        .query_row("SELECT COUNT(*) FROM push_subscriptions", [], |r| {
            r.get::<_, i64>(0)
        })
        .map(|n| n.max(0) as usize)
        .unwrap_or(0);
    // owner_alerts written in the last 24h, and how many reached zero channels. A
    // deduped/muted row is a suppression, not a delivery attempt (channels "{}"),
    // so exclude it; a delivered row carries a success token in its channels JSON
    // ("imessage"/"twilio"/"sent").
    let (recent_alerts, recent_zero_delivery) = {
        let mut total = 0usize;
        let mut dropped = 0usize;
        if let Ok(mut stmt) = conn.prepare(
            "SELECT channels, deduped FROM owner_alerts WHERE ts > (strftime('%s','now') - 86400)",
        ) {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            {
                for (channels, deduped) in rows.flatten() {
                    if deduped != 0 {
                        continue;
                    }
                    total += 1;
                    let delivered = channels.contains("imessage")
                        || channels.contains("twilio")
                        || channels.contains("\"sent\"");
                    if !delivered {
                        dropped += 1;
                    }
                }
            }
        }
        (total, dropped)
    };
    drop(conn);

    checks::alert_channel_can_deliver(&checks::AlertChannelState {
        push_enabled,
        push_sub_count,
        sms_enabled,
        phone_configured,
        email_enabled,
        email_reachable,
        recent_alerts,
        recent_zero_delivery,
    })
}

/// AMUX-3153 / RR-0043: for each provider, compare the binary the SERVER launch
/// builder invokes (`session_verbs::launch_base_binary`, the launcher's OWN
/// source) against the binary and hooks its registered ADAPTER advertises.
/// Reading the launcher's own function is the point — the check cannot disagree
/// with what the launcher runs. Pure over the static registry + launch table, so
/// its negative control drives it with plain rows and needs no live fleet.
/// AF-216: read enabled schedules and hand (title, kind) to the pure check.
///
/// `deleted` and `enabled` are filtered HERE rather than in the check, because a
/// disabled or deleted schedule costs nothing per fire — it does not fire. The
/// claim under test is about what a LIVE schedule spends.
/// AMUX-4784: enabled schedules pointed at a lane that refuses them.
///
/// The deliverability question is NOT answered here. It delegates to
/// `session_verbs::schedule_target_refusal`, which is the same function
/// `deliver_automated` refuses with, so this check cannot drift from the
/// mechanism it describes. Re-deriving the rules locally is exactly the defect
/// one layer up: a view that does not share the predicate of the thing it
/// reports on.
fn schedule_target_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "schedule.target_can_receive";
    let Ok(conn) = state.store.read() else {
        // Cannot read: Unknown, never Pass.
        return vec![InvariantResult::new(ID, Status::Unknown)];
    };
    // `consecutive_refusals` counts back only to the last run that was NOT
    // refused, so a schedule that recovered does not carry its old refusals
    // forever. It is evidence of how long this has been going on; it is not
    // part of the predicate, which is purely the target's state right now.
    let rows: Vec<(String, String, String, String, i64)> = conn
        .prepare(
            "SELECT s.id, COALESCE(s.title,''), COALESCE(s.session,''), COALESCE(s.kind,'tmux'), \
                    (SELECT COUNT(*) FROM schedule_runs r \
                       WHERE r.schedule_id = s.id \
                         AND COALESCE(r.delivery,'') = 'refused' \
                         AND r.ran_at > COALESCE((SELECT MAX(r2.ran_at) FROM schedule_runs r2 \
                                                    WHERE r2.schedule_id = s.id \
                                                      AND COALESCE(r2.delivery,'') <> 'refused'), 0)) \
             FROM schedules s WHERE s.enabled=1 AND COALESCE(s.deleted,0)=0",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .map(|it| it.flatten().collect::<Vec<_>>())
        })
        .unwrap_or_default();

    let mut total_enabled = 0i64;
    let mut bad = Vec::new();
    for (id, title, target, kind, refusals) in rows {
        // `shell` runs a command with no lane to deliver into, so it has no
        // target that could refuse. Named in the evidence, not silently dropped.
        if kind == "shell" {
            continue;
        }
        total_enabled += 1;
        if let Some(refusal) = crate::api::session_verbs::schedule_target_refusal(&target) {
            bad.push(checks::UndeliverableSchedule {
                schedule_id: id,
                title,
                target,
                cause: refusal.cause().to_string(),
                refusals,
                terminal: refusal.is_terminal(),
            });
        }
    }
    checks::schedule_targets_can_receive(&bad, total_enabled)
}

/// `schedule.shell_owner_can_read`: shell schedules whose owner can never
/// read their results (archived or unregistered), with their 24h failures.
/// Same refusal predicate as delivery (`schedule_target_refusal`), terminal
/// causes only: a paused owner still reads its runs when it resumes.
fn schedule_shell_owner_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "schedule.shell_owner_can_read";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::new(ID, Status::Unknown)];
    };
    let since = chrono::Utc::now().timestamp() - 86_400;
    let rows: Vec<(String, String, String, i64, i64)> = conn
        .prepare(
            "SELECT s.id, COALESCE(s.title,''), COALESCE(s.session,''), \
                    (SELECT COUNT(*) FROM schedule_runs r WHERE r.schedule_id=s.id AND r.ran_at>?1 AND r.status IN ('error','refused')), \
                    (SELECT COUNT(*) FROM schedule_runs r WHERE r.schedule_id=s.id AND r.ran_at>?1) \
             FROM schedules s WHERE s.enabled=1 AND COALESCE(s.deleted,0)=0 AND COALESCE(s.kind,'tmux')='shell'",
        )
        .and_then(|mut st| {
            st.query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                .map(|it| it.flatten().collect::<Vec<_>>())
        })
        .unwrap_or_default();
    let total = rows.len() as i64;
    let mut unowned = 0i64;
    let mut bad = Vec::new();
    for (id, title, owner, failed, runs) in rows {
        if owner.is_empty() {
            unowned += 1;
            continue;
        }
        if let Some(refusal) = crate::api::session_verbs::schedule_target_refusal(&owner) {
            if refusal.is_terminal() {
                bad.push(checks::OrphanedShellSchedule {
                    schedule_id: id, title, owner, cause: refusal.cause().to_string(), failed_24h: failed, runs_24h: runs,
                });
            }
        }
    }
    checks::shell_schedule_owners_can_read(&bad, total, unowned)
}

fn schedule_kind_check(state: &AppState) -> Vec<InvariantResult> {
    let Ok(conn) = state.store.read() else {
        // Cannot read: Unknown, never Pass. A store we could not open is not a
        // store with nothing wrong in it.
        return vec![InvariantResult::new(
            "schedules.cost_title_matches_kind",
            Status::Unknown,
        )];
    };
    let rows: Vec<checks::ScheduleKindRow> = conn
        .prepare(
            "SELECT id, COALESCE(title,''), COALESCE(kind,'tmux'), COALESCE(session,''), \
                    COALESCE(command,'') \
             FROM schedules WHERE enabled=1 AND COALESCE(deleted,0)=0",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok(checks::ScheduleKindRow {
                    id: r.get::<_, String>(0)?,
                    title: r.get::<_, String>(1)?,
                    kind: r.get::<_, String>(2)?,
                    session: r.get::<_, String>(3)?,
                    command: r.get::<_, String>(4)?,
                })
            })
            .map(|it| it.flatten().collect::<Vec<_>>())
        })
        .unwrap_or_default();
    if rows.is_empty() {
        // No enabled schedules at all is not evidence that none are mislabelled.
        return vec![InvariantResult::new(
            "schedules.cost_title_matches_kind",
            Status::Unknown,
        )];
    }
    checks::schedule_cost_titles_match_kind(&rows)
}

/// AF-582: a schedule fire whose delivery outcome was never recorded
/// (`delivery='unknown'`, stamped by fail_orphaned_cron_runs when the server
/// restarted mid-fire, AF-515) already gets a `tracing::warn!` on startup --
/// but a log line is a channel to whoever already suspects something and
/// knows to grep, not to the fleet. Measured live during gtm-ticker's
/// restart-burst incident: that warn fired 20 times through the exact
/// window two lanes lost time misreading `status='error'` as a genuine job
/// failure, and nothing besides the log file ever consumed it.
///
/// Read-only and additive, per the diagnostic contract: counts
/// `schedule_runs` with `delivery='unknown'` in a recent window, so the
/// same fact reaches every lane that already reads
/// `GET /api/health/invariants` instead of only whoever thinks to grep
/// server-rs.log.
/// A schedule's period in seconds, taken from the SAME parser the scheduler
/// fires on so this cannot drift from the cadence the fleet actually runs.
///
/// Derived from consecutive fire times rather than a per-shape table, which
/// keeps cron working without a second implementation of `*/4`. The widest of
/// several gaps wins: a weekday schedule's Friday-to-Monday gap is three days
/// while its other gaps are one, and taking a narrow gap there would call a
/// perfectly healthy Saturday overdue.
fn cadence_seconds(expr: &str) -> Option<i64> {
    cadence_seconds_at(expr, chrono::Local::now())
}

/// `cadence_seconds` from a given moment. The widest of the next eight gaps
/// is wall-clock, so a daily schedule measured across the end of daylight
/// saving reads 25 h (90000 s): true, harmless for an overdue bound, and the
/// reason the tests pin a clock (AF-1007: they failed every year in the week
/// before the first Sunday of November).
fn cadence_seconds_at(expr: &str, now: chrono::DateTime<chrono::Local>) -> Option<i64> {
    use crate::runtime_jobs::scheduler::ScheduleExpr;
    let parsed = ScheduleExpr::parse(expr).ok()?;
    let mut at = now;
    let mut widest = 0i64;
    for _ in 0..8 {
        let Some(next) = parsed.next_run_after(at) else {
            break;
        };
        widest = widest.max((next - at).num_seconds());
        at = next;
    }
    (widest > 0).then_some(widest)
}

/// The query the invariant actually runs, as a `const` so a test can drive the
/// SHIPPED SQL against a temp database rather than a restatement of it. The
/// recovery predicate below is the whole subject of AMUX-5032 and it is not
/// reachable from `unrecorded_schedule_outcomes_are_visible`, which takes rows
/// already built.
pub(crate) const UNRECORDED_SCHEDULE_OUTCOMES_SQL: &str =
    "SELECT r.schedule_id, COUNT(*), COALESCE(s.title,''), COALESCE(s.session,''), \
            MAX(r.ran_at) AS newest_unknown, \
            (SELECT MIN(n.ran_at) FROM schedule_runs n \
               WHERE n.schedule_id = r.schedule_id \
                 AND n.ran_at > MAX(r.ran_at) \
                 AND (n.status IN ('ok','delivered','queued','refused') \
                      OR (n.delivery IS NOT NULL AND n.delivery <> 'unknown'))) \
              AS recovered_at, \
            s.schedule_expr, \
            (s.id IS NOT NULL AND COALESCE(s.enabled,0)=1 AND s.deleted IS NULL) AS can_fire \
     FROM schedule_runs r LEFT JOIN schedules s ON s.id = r.schedule_id \
     WHERE r.delivery='unknown' AND r.ran_at > ?1 \
     GROUP BY r.schedule_id";

fn unrecorded_schedule_outcomes_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "scheduler.unrecorded_delivery_outcomes";
    let window_h: i64 = std::env::var("AMUX_UNRECORDED_SCHEDULE_WINDOW_H")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24);
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "could not read the store")];
    };
    let now = crate::config::now_f64();
    let cutoff = chrono::Utc::now().timestamp() - window_h * 3600;
    // AF-582 follow-up (gtm-ticker): a count with no names sends a reader
    // back to /api/schedules/runs to re-derive exactly this join. LEFT JOIN
    // because a schedule can be deleted after firing; a row must still be
    // reported, just without a title/session to show for it.
    //
    // RECOVERY RIDES ALONG (AMUX-4546). An unknown costs whatever the
    // schedule's own cadence is, and the flat count cannot express that: on
    // 2026-09-16 the same "1" stood for a 15-minute blip on an every-15m tick
    // and a 22-hour gap on a daily one. `last_success_after` is the newest
    // successful run of the SAME schedule after its most recent unknown, so
    // NULL means the schedule has not succeeded since and the tick is still
    // outstanding right now.
    //
    // SUCCESS IS THREE STATUSES, NOT ONE. Shell runs record 'ok'; tmux
    // deliveries record 'delivered' or 'queued'. Filtering on 'ok' alone finds
    // only shell recoveries and reports every healthy tmux schedule as never
    // having recovered — it invented a stalled SCHED-455 while that schedule
    // was firing every 20 minutes exactly as configured.
    //
    // AND SO DOES A RECORDED FAILURE, by the same definition (AMUX-5032). The
    // status list is a list of SUCCESSES plus one refusal, and a schedule that
    // legitimately fails every fire never enters it, so a restart-orphaned
    // `unknown` on that schedule can never be cleared by anything.
    //
    // That is not hypothetical and it is not rare. SCHED-410 sat red for 13
    // days across 7 episodes for exactly this reason: its script raised on
    // every fire, so it recorded `status=error, delivery='shell'` forever and
    // never an `ok`, and the orphan row from a restart had nothing to clear it.
    // The invariant only went green at 20:03:40 on 2026-09-23, 22 seconds after
    // the script was fixed and the schedule finally recorded an `ok`.
    //
    // SCHED-483 is the same shape and is working AS DESIGNED: a daily GCP
    // estate drift check that exits non-zero when it finds drift. It can go
    // months without an `ok` while being perfectly healthy.
    //
    // `delivery` is the honest discriminator and it separates cleanly.
    // Measured over the whole table: every one of the 123 `delivery='unknown'`
    // rows is `status=error`, while genuine recorded failures carry
    // `delivery='shell'` (179) or `'failed'` (12). So "a later row with a real
    // delivery value" means an outcome was written down, which is what this
    // invariant asks, and an orphan cannot recover another orphan.
    //
    // ORed rather than replacing the status list, so every recovery that
    // counted before still counts: NULL-delivery `ok` rows (12910 of them,
    // written before the column existed) are unaffected.
    // AND A REFUSAL COUNTS, because what this invariant measures is whether an
    // outcome got RECORDED, not whether the work succeeded (AMUX-4805). A
    // 'refused' row says the scheduler fired, reached a decision and wrote it
    // down, with `last_refusal_reason` naming the cause; nothing about that tick
    // is in doubt. Leaving it out meant a schedule whose TARGET is paused could
    // never clear, because a paused target yields refusals forever and never a
    // success: SCHED-183 read as 11.7 days outstanding while firing daily on
    // time, and the actionable fact ("gtm-engine is paused") was already on
    // every one of those rows. Measured over the full history, including it
    // drops the fires from 15 to 11 and every one it removes is that shape.
    let rows: Vec<checks::UnrecordedScheduleOutcome> = conn
        .prepare(
            UNRECORDED_SCHEDULE_OUTCOMES_SQL,
        )
        .and_then(|mut st| {
            st.query_map([cutoff], |r| {
                let newest_unknown: f64 = r.get(4)?;
                let recovered_at: Option<f64> = r.get(5)?;
                let expr: Option<String> = r.get(6)?;
                Ok(checks::UnrecordedScheduleOutcome {
                    schedule_id: r.get(0)?,
                    count: r.get(1)?,
                    title: r.get(2)?,
                    session: r.get(3)?,
                    // Seconds from the newest unknown to the schedule's next
                    // success, or to NOW when there has not been one: a tick
                    // outstanding for 22h and one that recovered in 15m are
                    // different facts and must not render as the same number.
                    outstanding_s: (recovered_at.unwrap_or(now) - newest_unknown).max(0.0) as i64,
                    recovered: recovered_at.is_some(),
                    // The schedule's OWN deadline, from the same parser the
                    // scheduler fires on, so the check cannot drift from the
                    // cadence the fleet actually runs (AMUX-4805).
                    cadence_s: expr.as_deref().and_then(cadence_seconds),
                    can_fire: r.get::<_, i64>(7)? == 1,
                })
            })
            .map(|it| it.flatten().collect::<Vec<_>>())
        })
        .unwrap_or_default();
    checks::unrecorded_schedule_outcomes_are_visible(window_h, &rows)
}

/// The query `schedule.enabled_is_firing` runs, as a `const` so a test drives
/// the SHIPPED SQL. `deleted IS NULL AND enabled = 1` is the scheduler's own
/// due predicate (scheduler.rs `due_schedules`), so this check judges exactly
/// the rows the scheduler would fire. Column 8 is the newest re-enable,
/// expression change or PATCH from `schedule_audit`: a schedule switched back
/// on today has not been silent since its last fire a month ago. Every PATCH
/// recomputes `next_run` from the moment of the edit (api/schedules.rs), so a
/// brief edit restarts the clock too (AF-1062: SCHED-880, every 120m, last ran
/// 00:29Z, its command PATCHed at 01:37:57Z moved next_run to 03:37, and this
/// check called it silent at 03:34). Only `api-patch` rows count: the run
/// path's own `pass_state` writes are not edits.
pub(crate) const ENABLED_SCHEDULE_CLOCK_SQL: &str =
    "SELECT s.id, COALESCE(s.title,''), COALESCE(s.schedule_expr,''), \
            COALESCE(s.sched_type,'recurring'), s.last_run, s.created, \
            COALESCE(s.next_run,''), s.not_before, \
            (SELECT MAX(a.ts) FROM schedule_audit a WHERE a.schedule_id = s.id \
               AND ((a.field = 'enabled' AND a.new_value = '1') OR a.field = 'schedule_expr' \
                    OR a.source = 'api-patch')) \
     FROM schedules s WHERE s.deleted IS NULL AND s.enabled = 1";

/// `last_run` is declared TEXT and has held unix ints, floats and digit
/// strings over its life (scheduler.rs notes the affinity); read any of them.
fn epoch_of(v: rusqlite::types::Value) -> Option<i64> {
    use rusqlite::types::Value;
    match v {
        Value::Integer(i) => Some(i),
        Value::Real(f) => Some(f as i64),
        Value::Text(t) => t.trim().parse::<f64>().ok().map(|f| f as i64),
        _ => None,
    }
    .filter(|t| *t > 0)
}

/// `(cadence_s, first_due_s)` for a schedule silent since `since_ts`: the first
/// fire it owed after that instant, and the gap from that fire to the next.
/// Stepped by `ScheduleExpr::next_run_after`, the function the scheduler fires
/// on, so this cannot disagree with when the schedule was actually due.
/// `(None, None)` when the expression does not parse or has no future fire.
fn owed_fire(expr: &str, since_ts: i64) -> (Option<i64>, Option<i64>) {
    use crate::runtime_jobs::scheduler::ScheduleExpr;
    use chrono::TimeZone;
    let Ok(parsed) = ScheduleExpr::parse(expr) else {
        return (None, None);
    };
    let Some(since) = chrono::Local.timestamp_opt(since_ts, 0).single() else {
        return (None, None);
    };
    let Some(due) = parsed.next_run_after(since) else {
        return (None, None);
    };
    let Some(after) = parsed.next_run_after(due) else {
        return (None, None);
    };
    let cadence = (after - due).num_seconds();
    if cadence <= 0 {
        return (None, None);
    }
    (Some(cadence), Some((due - since).num_seconds().max(0)))
}

/// Build the rows for [`checks::enabled_schedules_are_firing`] from the store.
/// Separate from the check wrapper so a test can drive it against a temp db.
pub(crate) fn enabled_schedule_clocks(
    conn: &rusqlite::Connection,
    now_ts: i64,
    now_local: chrono::DateTime<chrono::Local>,
    uptime_s: i64,
) -> rusqlite::Result<(Vec<checks::EnabledScheduleClock>, checks::ScheduleFiringScope)> {
    type Raw = (
        String,
        String,
        String,
        String,
        rusqlite::types::Value,
        rusqlite::types::Value,
        String,
        Option<String>,
        Option<i64>,
    );
    let raw: Vec<Raw> = conn
        .prepare(ENABLED_SCHEDULE_CLOCK_SQL)?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut scope = checks::ScheduleFiringScope {
        total_enabled: raw.len() as i64,
        uptime_s,
        ..Default::default()
    };
    let mut rows = Vec::new();
    for (id, title, expr, sched_type, last_run, created, next_run, not_before, touched) in raw {
        if sched_type == "once" {
            scope.one_shot += 1;
            continue;
        }
        // Fires only on events (schedule_trigger.rs): no clock to be late on.
        if sched_type == "event" && expr.trim().is_empty() {
            scope.event_only += 1;
            continue;
        }
        let not_before = not_before
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(crate::runtime_jobs::scheduler::parse_minute);
        if not_before.is_some_and(|nb| nb > now_local) {
            scope.not_started += 1;
            continue;
        }
        let last = epoch_of(last_run);
        let since = [
            last,
            epoch_of(created),
            touched,
            not_before.map(|nb| nb.timestamp()),
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(now_ts);
        // The fire the schedule owed after the silence began, and the gap to
        // the one after that, stepped by the scheduler's own `next_run_after`.
        let (cadence_s, first_due_s) = owed_fire(&expr, since);
        rows.push(checks::EnabledScheduleClock {
            schedule_id: id,
            title,
            cadence_s,
            first_due_s,
            expr,
            silent_s: (now_ts - since).max(0),
            never_ran: last.is_none(),
            next_run,
        });
    }
    Ok((rows, scope))
}

/// `schedule.enabled_is_firing`: has every enabled schedule fired within 3/2
/// of its own cadence? The run-row checks above cannot see a scheduler that
/// stopped, because a stopped scheduler writes no rows.
///
/// LOG SIGNAL: the monitor's own WARN ("invariant incidents opened") carries a
/// count and no id, so this check WARNs by name whenever the SET of silent
/// schedules changes, and INFOs when it clears. On the transition, not every
/// pass, so it cannot wallpaper the log.
fn enabled_schedule_firing_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "schedule.enabled_is_firing";
    static LAST_SILENT: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    // The host guard holds due schedules while the machine is critical, and the
    // rows stay due. That is an answer about the host, not a silent schedule; a
    // schedule that stays silent fails once the guard lets go.
    if crate::runtime_jobs::host_guard::deferred_within("schedules", 300) {
        return vec![InvariantResult::unknown(
            ID,
            "the host guard held schedules in the last 5 minutes",
        )];
    }
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "could not read the store")];
    };
    let uptime_s = state.started.elapsed().as_secs() as i64;
    let built = enabled_schedule_clocks(
        &conn,
        chrono::Utc::now().timestamp(),
        chrono::Local::now(),
        uptime_s,
    );
    drop(conn);
    let (rows, scope) = match built {
        Ok(v) => v,
        // A failed query is not a fleet with nothing silent in it.
        Err(e) => {
            return vec![InvariantResult::unknown(
                ID,
                format!("schedule clock query failed: {e}"),
            )]
        }
    };
    let out = checks::enabled_schedules_are_firing(&rows, scope);
    let ids: Vec<String> = out
        .first()
        .and_then(|r| r.evidence["silent_schedules"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r["schedule_id"].as_str().map(str::to_string))
        .collect();
    let now_set = ids.join(",");
    if let Ok(mut last) = LAST_SILENT.lock() {
        if *last != now_set {
            if ids.is_empty() {
                tracing::info!(target: "amux::invariants", invariant = ID,
                    verdict = "schedules_firing_again", previously = %last,
                    measured = true, n_considered = rows.len(),
                    "every enabled schedule is firing within 3/2 of its cadence again");
            } else {
                tracing::warn!(target: "amux::invariants", invariant = ID,
                    verdict = "schedule_silent", silent = %now_set,
                    measured = true, n_considered = rows.len(),
                    "enabled schedule(s) stopped firing: {}",
                    out.first().map(|r| r.observed.as_str()).unwrap_or(""));
            }
            *last = now_set;
        }
    }
    out
}

fn provider_launch_check() -> Vec<InvariantResult> {
    use crate::provider::PromptMode;
    let reg = crate::provider::default_registry();
    let rows: Vec<checks::ProviderLaunch> = crate::api::session_verbs::SESSION_PROVIDERS
        .iter()
        .map(|p| {
            let launch_binary = crate::api::session_verbs::launch_base_binary(p).to_string();
            let (adapter_binary, adapter_hooked) = match reg.resolve(p) {
                Some(a) => (
                    a.build_command(PromptMode::Interactive).into_iter().next(),
                    a.capabilities().hooks,
                ),
                None => (None, false),
            };
            checks::ProviderLaunch {
                provider: (*p).to_string(),
                launch_binary,
                adapter_binary,
                adapter_hooked,
            }
        })
        .collect();
    checks::launch_matches_adapter(&rows)
}

// Use the same isolation boundary as command intake. Raw owner transport is
// deliberately cardless, including workers with boards from before isolation.
/// Should this prompt row count toward `pipeline.user_prompts_card`? The mint's
/// text predicate, minus the prompts the capture path DECIDED not to card
/// (AMUX-6542). With "decompose onto board" off for a lane, session_verbs
/// keeps the message uncarded on purpose and stamps intake_result.state =
/// "board_capture_off"; the check read those as "board leg silently dropped"
/// and failed 151 times on mixpeek-seo, whose every owner prompt is kept that
/// way. Reading the recorded verdict is the fix the comment below asks for.
fn counts_toward_capture(session: &str, text: &str, intake_state: &str) -> bool {
    !matches!(intake_state, "board_capture_off" | INTAKE_DECIDED_NO_TASK)
        && measures_board_capture(session, text)
}

/// Intake read the prompt and found no task in it: a question, information or
/// policy. Committed with no task ids is its answer, not a dropped card
/// (AF-1150: four questions to mvs-infra failed the check as "silently dropped").
const INTAKE_DECIDED_NO_TASK: &str = "decided_no_task";

const INTAKE_STATE_SQL: &str = "CASE WHEN NOT json_valid(intake_result) THEN '' \
     WHEN json_extract(intake_result, '$.state') = 'committed' \
      AND COALESCE(json_array_length(intake_result, '$.task_ids'), 0) = 0 \
     THEN 'decided_no_task' \
     ELSE COALESCE(json_extract(intake_result, '$.state'), '') END";

fn measures_board_capture(session: &str, text: &str) -> bool {
    !session.is_empty()
        // Same gate the send path uses to queue capture at all
        // (session_verbs `capture_pending`): a worker with every board switch
        // off gets no capture and no intake verdict on the row (AMUX-6541).
        && !crate::api::board_lifecycle::board_unused(session)
        && amux_core::board::title_from_prompt(text).is_some()
        && !amux_core::board::is_informational_query(text)
}

/// AMUX-3148: read recent user prompts from `cmd_history`, compute per-session
/// capture stats over the SAME `title_from_prompt` predicate the mint uses, and
/// hand them to the pure check. Running the identical function is the point —
/// the invariant's "cardable" count is exactly what the mint would have carded,
/// so the two cannot drift into a view that disagrees with the mechanism.
fn capture_pipeline_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "pipeline.user_prompts_card";
    let env_i = |k: &str, d: i64| -> i64 {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    // WINDOW_H is now a CEILING, not the window itself: the real horizon is this
    // BUILD's uptime (capture_lookback_s), so residue a prior — buggy — build left
    // cannot fire the check for the code running now. The 24h fixed window fired
    // on six healthy lanes whose only uncarded prompts predated the capture fix
    // (2026-08-15). Default dropped 24h -> 6h so a long-lived build still reflects
    // RECENT health.
    let ceiling_h = env_i("AMUX_CAPTURE_INVARIANT_WINDOW_H", 6);
    let min_cardable = env_i("AMUX_CAPTURE_INVARIANT_MIN", 3);
    let uptime_s = state.started.elapsed().as_secs() as i64;
    let lookback_s = checks::capture_lookback_s(uptime_s, ceiling_h * 3600);
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    let rows: Vec<(String, String, bool, i64, String)> = {
        let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT session, text, card_id IS NOT NULL, ts, {INTAKE_STATE_SQL} \
               FROM cmd_history \
             WHERE type = 'user' AND ts > (strftime('%s','now') - ?1) * 1000",
        )) else {
            return vec![InvariantResult::unknown(ID, "cmd_history query failed")];
        };
        stmt.query_map(rusqlite::params![lookback_s], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0, r.get(3)?, r.get(4)?))
        })
        .map(|it| it.flatten().collect())
        .unwrap_or_default()
    };
    // Group per session over AS MUCH of the mint's predicate as this table can
    // express, which is not all of it (AMUX-3826). A prompt whose text yields no
    // title is not something the mint would card, so it is excluded from BOTH
    // numerator and denominator — the denominator is "prompts that SHOULD card".
    //
    // WHAT THIS CANNOT SEE, said plainly because the comment used to claim
    // parity it did not have: the mint also requires `guard.is_empty()` and
    // `sender.is_empty()`, and `cmd_history` HAS NEITHER COLUMN — they live on
    // the steering_queue row. So this loop cannot reconstruct two of the mint's
    // three conditions even in principle.
    //
    // MEASURED RATHER THAN ASSUMED (2026-08-28): over 7 days, 475 `type='user'`
    // rows, of which 0 were auto-pickups, board-drive nudges, board notes or
    // peer relays. Guarded and sender-carrying messages are typed `session` or
    // `schedule`, never `user`, so the `type='user'` filter above is an
    // empirical proxy for the two conditions this table cannot hold, and the
    // divergence is currently zero rather than merely believed small.
    //
    // WHAT WOULD MAKE IT LIVE: `ctype` is a CALLER-PASSED parameter
    // (session_verbs.rs:3533), not a value derived in one place. A future caller
    // that records a guarded send as `user` would break the proxy silently, and
    // this check would start counting prompts the mint correctly declines. The
    // real fix if that happens is for the mint to RECORD ITS VERDICT — the
    // `submit_verdict` column is the precedent — so this view reads the
    // mechanism's own answer instead of reconstructing it.
    struct Acc {
        cardable: i64,
        carded: i64,
        distinct: std::collections::BTreeSet<String>,
        min_ts: i64,
        max_ts: i64,
    }
    let mut map: std::collections::HashMap<String, Acc> = std::collections::HashMap::new();
    for (session, text, carded, ts, intake_state) in rows {
        if !counts_toward_capture(&session, &text, &intake_state) {
            continue;
        }
        let e = map.entry(session).or_insert(Acc {
            cardable: 0,
            carded: 0,
            distinct: Default::default(),
            min_ts: ts,
            max_ts: ts,
        });
        e.cardable += 1;
        e.distinct.insert(text);
        if carded {
            e.carded += 1;
        }
        e.min_ts = e.min_ts.min(ts);
        e.max_ts = e.max_ts.max(ts);
    }
    let stats: Vec<checks::SessionPromptStats> = map
        .into_iter()
        .map(|(session, a)| checks::SessionPromptStats {
            session,
            cardable: a.cardable,
            carded: a.carded,
            distinct_cardable: a.distinct.len() as i64,
            span_s: (a.max_ts - a.min_ts) / 1000,
        })
        .collect();
    checks::user_prompts_produce_cards(&stats, min_cardable)
}

/// The derived card status against the physical pane, per lane (AMUX-2646).
///
/// Reads BOTH sides through `FleetSignals` — the same struct, the same
/// capture, the same detectors the derivation itself uses. Re-deriving either
/// side here would produce a check that can disagree with the mechanism it
/// audits, which is the failure this whole module exists to catch.
///
/// Cost is bounded by `capture_panes`, which probes only lanes that painted
/// inside the contradiction window: 4 of 63 on the fleet this was measured on.
/// Gather what [`checks::timestamp_units_are_what_readers_assume`] needs (AF-184).
///
/// Two halves, and the second is the one that keeps working as the schema grows:
/// the MAX of every DECLARED timestamp column, and the names of any
/// timestamp-shaped column the schema has that the declaration does not.
///
/// The undeclared half is why this reads the live schema instead of a fixed
/// list. Five tables here name a column `ts` and use two different units; a
/// sixth added tomorrow would inherit the trap silently, and the only thing that
/// makes an author state the unit is a check that goes red until they do.
/// Fill `found` with every (table, column) whose name looks like a wall-clock
/// stamp AND whose declared type is numeric.
///
/// The runtime invariant and the compile-time test both call this, so the two
/// cannot disagree about what "timestamp-shaped" means.
fn scan_timestamp_shaped(conn: &rusqlite::Connection, found: &mut Vec<(String, String)>) {
    // Table names first, so the statement is dropped before the per-table
    // PRAGMA borrows `conn` again.
    let tables: Vec<String> = match conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")
    {
        Ok(mut stmt) => match stmt.query_map([], |r| r.get::<_, String>(0)) {
            Ok(rows) => rows.flatten().collect(),
            Err(_) => return,
        },
        Err(_) => return,
    };
    for t in tables {
        let cols: Vec<(String, String)> = match conn.prepare(&format!("PRAGMA table_info(\"{t}\")"))
        {
            Ok(mut cs) => {
                match cs.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?))) {
                    Ok(rows) => rows.flatten().collect(),
                    Err(_) => continue,
                }
            }
            Err(_) => continue,
        };
        for (c, ty) in cols {
            // NAME *AND* TYPE. The first draft keyed on `ts` alone, which
            // exempted THREE of the five millisecond columns in this schema -- a
            // check written to catch the unit trap could not see most of it. That
            // is the rule-1 exemption shape, where the narrowing does not make it
            // cheap, it makes it invisible.
            //
            // Type filters out ISO-8601 text columns, which are out of scope
            // because a string says its own unit -- the exact property the
            // numeric ones lack. DECLARED type, not a sampled value, so an empty
            // table stays in scope.
            let name_matches = c == "ts"
                || c.ends_with("_ts")
                || c.ends_with("_at")
                || c.ends_with("_until")
                || c == "time"
                || c == "timestamp";
            let up = ty.to_ascii_uppercase();
            let numeric = ["INT", "REAL", "NUM", "FLOA", "DOUB"]
                .iter()
                .any(|k| up.contains(k));
            if name_matches && numeric {
                found.push((t.clone(), c));
            }
        }
    }
}

/// Timestamp-shaped columns in this schema with no declared unit.
///
/// EXTRACTED so a TEST can run the shipped predicate rather than a paraphrase of
/// it (AMUX-3952). Adding a timestamp column is a two-part change -- the
/// migration and the `TIMESTAMP_COLUMNS` entry -- and until this was callable,
/// the only thing that noticed a missing second part was the runtime invariant.
/// It works: it caught `issues.entered_state_at` four evaluations after deploy
/// and filed a card. But that costs a deploy, a detector cycle and a lane's turn
/// to learn something the schema already knew at compile time.
///
/// One predicate, two consumers, which is this repo's standing rule after
/// AMUX-3814 (a parallel re-derivation reddened an invariant for 8 days).
/// Returns `(undeclared, n_scanned)`.
///
/// `n_scanned` IS PART OF THE ANSWER, not decoration. An empty `undeclared` is
/// the pass condition and is also what a broken scan returns, so a caller that
/// reads only the list cannot tell "everything is declared" from "nothing was
/// looked at" -- the AF-320 shape this repo publishes `measured`/`n_considered`
/// for on every diagnostic endpoint.
///
/// Added because a mutant proved the point: disabling the scan's match left the
/// first version of the test green.
pub fn undeclared_timestamp_columns(conn: &rusqlite::Connection) -> (Vec<String>, usize) {
    let mut found: Vec<(String, String)> = Vec::new();
    scan_timestamp_shaped(conn, &mut found);
    let n_scanned = found.len();
    if found.is_empty() {
        return (Vec::new(), 0);
    }
    let declared: std::collections::HashSet<String> = checks::TIMESTAMP_COLUMNS
        .iter()
        .map(|(t, c, _)| format!("{t}.{c}"))
        .collect();
    let mut out: Vec<String> = found
        .iter()
        .map(|(t, c)| format!("{t}.{c}"))
        .filter(|n| !declared.contains(n))
        .collect();
    out.sort();
    (out, n_scanned)
}

/// Newest-N max for one declared timestamp column, with an unset 0 skipped.
///
/// Extracted so a test can call the SQL rather than a paraphrase of it: the
/// defect this fixes lived in the query string, and a test asserting on
/// hand-built `observed` tuples would have stayed green through it.
///
/// `NULLIF(col, 0)`: A ZERO IS AN UNSET SENTINEL, NOT A TIMESTAMP. Without it
/// this check cannot PASS in the healthy state for any column that uses 0 for
/// "not applicable". Measured on this box (AMUX-4673):
/// `cmd_history.intake_called_at` and `.intake_retry_at` were the only 2
/// failures out of 72 entities, and all 500 rows in the sample were 0 because
/// that IS the correct value there. `board_lifecycle` writes it deliberately:
/// on a successful intake it does `SET ... intake_retry_at=0`, meaning no retry
/// is pending. So the check reported a permanent FAIL over a table behaving
/// exactly as designed, and the detector kept filing cards about it.
///
/// Nothing is hidden by skipping zeros. This check exists to catch a
/// SECONDS-vs-MILLISECONDS mixup, a factor of 1000, and 0 is the single value
/// that carries no unit information at all: 0 seconds and 0 milliseconds are
/// the same instant. An all-zero sample cannot tell you the unit, so the
/// truthful answer is "no value to check against", which this check already
/// has both wording and a code path for. This turns a false FAIL into a real
/// UNKNOWN.
fn sampled_timestamp_max(
    conn: &rusqlite::Connection,
    table: &str,
    col: &str,
    sample: usize,
) -> Option<f64> {
    // rowid order, not `col` order: ordering by the column being probed would
    // need the index this exists to avoid needing.
    let bounded = format!(
        "SELECT MAX(NULLIF(\"{col}\", 0)) FROM \
         (SELECT \"{col}\" FROM \"{table}\" ORDER BY rowid DESC LIMIT {sample})"
    );
    // FALL BACK RATHER THAN REPORT A NULL. A WITHOUT ROWID table has no rowid to
    // order by and the bounded form errors; `.ok()` on it alone would turn that
    // into "this column is empty", which the check reports as unknown and a
    // reader reads as a schema fact. Two such tables exist in this database
    // today (the FTS shadow tables), and the next declared column could live in
    // one.
    match conn.query_row(&bounded, [], |r| r.get(0)) {
        Ok(v) => v,
        Err(_) => conn
            .query_row(
                &format!("SELECT MAX(NULLIF(\"{col}\", 0)) FROM \"{table}\""),
                [],
                |r| r.get(0),
            )
            .ok()
            .flatten(),
    }
}

fn timestamp_units_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "schema.timestamp_units_declared";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    // Every column whose name looks like a wall-clock stamp, across every table.
    let mut found: Vec<(String, String)> = Vec::new();
    scan_timestamp_shaped(&conn, &mut found);
    if found.is_empty() {
        // The schema read failed or matched nothing. Not a pass: an empty result
        // from a query that should always find `_amux_request_log.ts` means the
        // instrument is broken, not that the schema is clean.
        return vec![InvariantResult::unknown(
            ID,
            "no timestamp-shaped columns found — the schema read failed, this is not a clean bill",
        )];
    }
    let declared: std::collections::HashSet<String> = checks::TIMESTAMP_COLUMNS
        .iter()
        .map(|(t, c, _)| format!("{t}.{c}"))
        .collect();
    let mut undeclared: Vec<String> = found
        .iter()
        .map(|(t, c)| format!("{t}.{c}"))
        .filter(|n| !declared.contains(n))
        .collect();
    undeclared.sort();
    // BOUNDED, and this is the whole cost of /api/health/invariants (AMUX-3836).
    // The unbounded `SELECT MAX("c") FROM "t"` is O(1) on an indexed column and
    // a FULL SCAN on any other. `_amux_request_log.boot_at` is the second kind:
    // 1.2M rows, no index, MEASURED at 8.3s in a single query, which was 88% of
    // the endpoint's entire 8.3s and the reason it files as a latency outlier on
    // every load spike.
    //
    // Indexing `boot_at` would be the wrong fix — a write-side cost on the
    // hottest table in the database to serve a diagnostic. This check needs an
    // ORDER OF MAGNITUDE, not a true maximum: it is deciding seconds versus
    // milliseconds, a factor of 1000. The newest rows answer that. Same query,
    // bounded to the newest rows: 0.129s, identical value.
    //
    // 500, not 5000 (AMUX-3836, second pass, after amux-cloud could not
    // reproduce the first pass's headline number). MEASURED on the live schema:
    // every one of the 47 declared columns returns the IDENTICAL value at 500 as
    // at 5000, so the reduction is free in correctness and reads 10x fewer rows.
    // No millisecond figure is claimed for it: this host runs the fleet and
    // compiles continuously, and repeated timings of the same query ranged 0.84s
    // to 6.48s at 5000 and 0.18s to 2.51s at 500. A single sample here is not a
    // measurement, which is the mistake that put a wrong number on the card.
    const SAMPLE: usize = 500;
    let mut observed: Vec<(String, Option<f64>)> = Vec::new();
    for (t, c, _) in checks::TIMESTAMP_COLUMNS {
        observed.push((
            format!("{t}.{c}"),
            sampled_timestamp_max(&conn, t, c, SAMPLE),
        ));
    }
    let now = crate::runtime_jobs::registry::unix_now();
    checks::timestamp_units_are_what_readers_assume(&observed, &undeclared, now, SAMPLE)
}

/// Probe this checkout's `.git/index.lock` for [`checks::git_index_lock_is_not_stale`]
/// (AF-504).
///
/// The lsof protocol here is a deliberate mirror of `_lock_holder` in
/// `scripts/git-hooks/git-shared-guard.py`, including the POSITIVE CONTROL: if
/// lsof cannot see THIS process it cannot see anything, so its silence about the
/// lock means nothing. `lsof <file> 2>/dev/null || echo no holder` printing the
/// reassuring branch on a box with no lsof is the specimen that produced the
/// protocol, and a monitor is the worst place to repeat it — a green invariant
/// over an unrunnable probe is read by everyone and questioned by nobody.
///
/// AMUX_LSOF overrides the binary so the absent-tool arm is reachable in a test.
async fn git_index_lock_check(repo: &std::path::Path) -> Vec<InvariantResult> {
    use checks::LockHolder;
    let git_dir = repo.join(".git");
    let lock = git_dir.join("index.lock");
    let Ok(meta) = std::fs::metadata(&lock) else {
        return checks::git_index_lock_is_not_stale(false, 0, 0, LockHolder::Unheld, 0);
    };
    let age_s = meta
        .modified()
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let holder = lsof_holder(&lock).await;
    checks::git_index_lock_is_not_stale(true, age_s, meta.len(), holder, LOCK_STALE_AFTER_S)
}

/// Older than this with no holder is stale rather than contention. Fifteen
/// minutes because the reported stall ran ~20 and ordinary contention on this
/// checkout clears in seconds.
const LOCK_STALE_AFTER_S: i64 = 900;

async fn lsof_holder(path: &std::path::Path) -> checks::LockHolder {
    use checks::LockHolder;
    let exe = std::env::var("AMUX_LSOF")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ["/usr/sbin/lsof", "/usr/bin/lsof", "/bin/lsof"]
                .iter()
                .find(|c| std::path::Path::new(c).exists())
                .map(|c| (*c).to_string())
        });
    let Some(exe) = exe else {
        return LockHolder::Unmeasured("lsof not found; holder unknown, NOT unheld".into());
    };
    let run = |args: Vec<String>| {
        let exe = exe.clone();
        async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::process::Command::new(&exe)
                    .args(&args)
                    .kill_on_drop(true)
                    .output(),
            )
            .await
        }
    };
    // POSITIVE CONTROL FIRST. Without it, "lsof said nothing" and "lsof cannot
    // run here" are the same observation.
    match run(vec!["-p".into(), std::process::id().to_string()]).await {
        Ok(Ok(o)) if !String::from_utf8_lossy(&o.stdout).trim().is_empty() => {}
        Ok(Ok(_)) => {
            return LockHolder::Unmeasured(
                "lsof produced nothing for this very process, so a negative on the lock means \
                 nothing"
                    .into(),
            )
        }
        Ok(Err(e)) => return LockHolder::Unmeasured(format!("holder probe failed: {e}")),
        Err(_) => return LockHolder::Unmeasured("holder probe timed out".into()),
    }
    match run(vec!["--".into(), path.display().to_string()]).await {
        Ok(Ok(o)) => {
            let out = String::from_utf8_lossy(&o.stdout);
            match out.lines().skip(1).find(|l| !l.trim().is_empty()) {
                Some(first) => LockHolder::Held(first.chars().take(120).collect()),
                None => LockHolder::Unheld,
            }
        }
        Ok(Err(e)) => LockHolder::Unmeasured(format!("holder probe failed: {e}")),
        Err(_) => LockHolder::Unmeasured("holder probe timed out".into()),
    }
}

/// Gather what [`checks::request_arrival_follows_boot`] needs (AMUX-3647).
///
/// Both numbers come from one pass. Counting the rows that CARRY a boot_at
/// beside the violations is what lets the check distinguish "the invariant
/// holds" from "the column stopped being written", which are the two states a
/// bare violation count cannot tell apart.
///
/// The pass is incremental (2026-11-26 cpu RCA). `boot_at` is not in the `ts`
/// index, so the 24h query read the table page of every row: 1.2M rows, about
/// 10s of pread, every TICK_SECS. That was the largest single consumer in a
/// 2.3-core server on a 28-core Mac at 136% load. Now the first pass per
/// process scans the window once and every later pass reads only the rows with
/// a rowid above the last one seen, keeping 30s buckets that age out of the
/// window. A bucket leaves when its newest row is older than 24h, so the window
/// is 24h plus at most one tick.
fn arrival_follows_boot_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "reqlog.arrival_follows_boot";
    const WINDOW_H: f64 = 24.0;
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    let now = crate::runtime_jobs::registry::unix_now();
    static WINDOWS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, BootArrivalWindow>>,
    > = std::sync::OnceLock::new();
    let key = conn.path().unwrap_or("").to_string();
    let mut windows = WINDOWS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let window = windows.entry(key).or_default();
    match window.advance(&conn, now, WINDOW_H * 3600.0, BOOT_WINDOW_CHUNK) {
        Ok(Some((with_boot, before))) => {
            checks::request_arrival_follows_boot(with_boot, before, WINDOW_H)
        }
        Ok(None) => vec![InvariantResult::unknown(
            ID,
            format!(
                "seeding the 24h request window: {} rows read so far",
                window.seeded_rows
            ),
        )],
        Err(e) => vec![InvariantResult::unknown(
            ID,
            format!("request log unreadable: {e}"),
        )],
    }
}

/// Rows one pass of [`BootArrivalWindow::advance`] reads at most. The first
/// pass after a boot used to read the whole 24h window at once (~750k rows,
/// 70s to 325s on the live Mac, 2026-11-26), holding the monitor tick and
/// showing it hung after every deploy. A bounded pass keeps each tick short;
/// the window catches up over the following ticks. Sized from the live run
/// of the first version (20k rows a pass): 736,735 rows read in 12.7s of
/// query time, about 17ms per 1,000 rows, but the monitor ticks every ~107s
/// under load, so seeding took 67 minutes and the invariant read unmeasured
/// for most of an hour after each deploy. 100k rows is ~2s a pass and ~8
/// passes for a 24h window.
const BOOT_WINDOW_CHUNK: i64 = 100_000;

/// Rolling 24h counts for [`arrival_follows_boot_check`], fed by rowid.
#[derive(Default)]
struct BootArrivalWindow {
    /// Highest rowid already counted; `None` until the window's first row is found.
    last_rowid: Option<i64>,
    /// True once a pass has read up to the table's newest row.
    caught_up: bool,
    /// Rows read while seeding, and how long seeding took in total.
    seeded_rows: i64,
    seed_ms: u128,
    /// (newest ts in the bucket, rows with a boot_at, rows with ts < boot_at)
    buckets: std::collections::VecDeque<(f64, i64, i64)>,
}

impl BootArrivalWindow {
    /// Reads at most `chunk` rows past the last one counted. Returns `None`
    /// while the window is still being seeded, so the invariant reads
    /// unmeasured rather than a partial count.
    fn advance(
        &mut self,
        conn: &rusqlite::Connection,
        now: f64,
        window_s: f64,
        chunk: i64,
    ) -> rusqlite::Result<Option<(i64, i64)>> {
        let cutoff = now - window_s;
        let t0 = std::time::Instant::now();
        let start = match self.last_rowid {
            Some(r) => r,
            // The ts index finds the window's first row in milliseconds; a
            // MIN(rowid) over the same predicate walks the table instead.
            None => conn
                .query_row(
                    "SELECT rowid FROM _amux_request_log WHERE ts >= ?1 ORDER BY ts LIMIT 1",
                    [cutoff],
                    |r| r.get::<_, i64>(0),
                )
                .map(|r| r - 1)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => conn.query_row(
                        "SELECT COALESCE(MAX(rowid), 0) FROM _amux_request_log",
                        [],
                        |r| r.get::<_, i64>(0),
                    ),
                    e => Err(e),
                })?,
        };
        let table_max: i64 = conn.query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM _amux_request_log",
            [],
            |r| r.get(0),
        )?;
        let hi = start.saturating_add(chunk.max(1)).min(table_max.max(start));
        let (max_ts, with_boot, before): (Option<f64>, i64, i64) = conn.query_row(
            "SELECT MAX(ts), COUNT(boot_at), \
             COALESCE(SUM(boot_at IS NOT NULL AND ts < boot_at), 0) \
             FROM _amux_request_log WHERE rowid > ?1 AND rowid <= ?2 AND ts >= ?3",
            rusqlite::params![start, hi, cutoff],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        self.last_rowid = Some(hi);
        if let Some(ts) = max_ts {
            self.buckets.push_back((ts, with_boot, before));
        }
        while self.buckets.front().is_some_and(|b| b.0 < cutoff) {
            self.buckets.pop_front();
        }
        let ms = t0.elapsed().as_millis();
        if !self.caught_up {
            self.seeded_rows += hi - start;
            self.seed_ms += ms;
            if hi >= table_max {
                self.caught_up = true;
                tracing::info!(
                    verdict = "reqlog_boot_window_seeded",
                    ms = self.seed_ms as u64,
                    rows = self.seeded_rows,
                    measured = true,
                    n_considered = self.seeded_rows,
                    "reqlog.arrival_follows_boot: 24h request window seeded in bounded passes"
                );
            }
        }
        if ms > 5000 {
            tracing::info!(
                verdict = "reqlog_boot_window_slow",
                ms = ms as u64,
                rows = hi - start,
                "reqlog.arrival_follows_boot: one bounded pass was slow"
            );
        }
        if !self.caught_up {
            return Ok(None);
        }
        Ok(Some(
            self.buckets
                .iter()
                .fold((0, 0), |(w, b), x| (w + x.1, b + x.2)),
        ))
    }
}

fn status_pane_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "status.agrees_with_pane";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    let mut signals = crate::api::sessions_legacy::FleetSignals::load(&conn);
    if signals.running.is_empty() {
        // No tmux fleet is a real state (a fresh box), but it is also exactly
        // what a failed `tmux list-sessions` looks like — and that has shipped
        // here before, serving running=0 for 116 live cards. Do not call it a
        // pass.
        return vec![InvariantResult::unknown(
            ID,
            "no running tmux sessions visible",
        )];
    }
    signals.capture_panes();
    let lanes: Vec<checks::LaneTruth> = signals
        .probed_lanes()
        .into_iter()
        .map(|(name, pane_says_working)| {
            let rep = signals.reports.get(&name).cloned().unwrap_or(json!({}));
            let (status, status_explain) = signals.derive_status_explain(&name, true);
            checks::LaneTruth {
                status,
                status_explain,
                pane_says_working,
                report_state: rep["state"].as_str().unwrap_or("").into(),
                report_age_s: signals.now - rep["ts"].as_f64().unwrap_or(signals.now),
                report_source: rep["source"].as_str().unwrap_or("").into(),
                report_origin: rep["origin"].as_str().unwrap_or("").into(),
                name,
            }
        })
        .collect();
    // Both checks read the SAME `lanes` (one capture, one derivation) so they
    // cannot disagree with each other or with the mechanism they audit. The
    // first flags a working pane read idle; the second (AMUX-3047) flags the
    // inverse sharp case — `active` derived over a FRESH idle self-report and a
    // quiet pane, i.e. the harness's own report being overridden.
    let mut results = checks::status_agrees_with_pane(&lanes);
    results.extend(checks::status_contradicts_fresh_idle_report(&lanes));
    results
}

/// AMUX-48: every registered, non-archived lane has a live tmux session.
///
/// `all_lane_names()` and `is_running()` are the SAME enumeration and the
/// SAME probe `amux start-all`, the sessions list, and the ghost-rescue
/// sweep already trust — reused here rather than a bespoke `has-session`
/// call, so this check cannot disagree with the rest of the system about
/// what "registered" or "running" means.
async fn registered_lanes_running_check(state: &AppState) -> Vec<InvariantResult> {
    let names = crate::api::session_verbs::all_lane_names();
    // WHAT EACH LANE IS SITTING ON (AMUX-4949). One grouped query for the whole
    // fleet, not one per lane: the verdict needs to distinguish a dead
    // registration holding nothing from one holding a card claimed as `doing`,
    // and re-deriving that by hand was the whole cost of triaging this check.
    let held: Option<std::collections::HashMap<String, checks::HeldWork>> =
        state.store.read().ok().and_then(|conn| {
            conn.prepare(
                "SELECT COALESCE(session,''), \
                        SUM(CASE WHEN status='doing' THEN 1 ELSE 0 END), COUNT(*) \
                 FROM issues \
                 WHERE deleted IS NULL AND COALESCE(archived,0)=0 \
                   AND status NOT IN ('done','verified','discarded') \
                 GROUP BY 1",
            )
            .and_then(|mut st| {
                st.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        checks::HeldWork {
                            doing: r.get::<_, i64>(1)?,
                            open: r.get::<_, i64>(2)?,
                        },
                    ))
                })
                .map(|it| it.flatten().collect())
            })
            .ok()
        });
    let mut lanes = Vec::with_capacity(names.len());
    for name in names {
        let is_running = crate::api::session_verbs::is_running(&name).await;
        let held = held.as_ref().map(|m| {
            m.get(&name)
                .copied()
                .unwrap_or(checks::HeldWork { open: 0, doing: 0 })
        });
        let registered_age_s = std::fs::metadata(crate::api::session_verbs::env_path(&name))
            .and_then(|m| m.created())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs() as i64);
        lanes.push(checks::LaneRunState {
            name,
            is_running,
            held,
            registered_age_s,
        });
    }
    checks::registered_lanes_are_running(&lanes)
}

/// AMUX-70: has any interactive pane's WHOLE systemd scope been OOM-killed
/// recently (not merely a process inside it)? Shells out to `journalctl
/// --user` for the raw lines and hands them to the pure checker
/// (`checks::no_pane_scope_oom_kills`) — this function owns the ONE bit of
/// IO, the check owns the logic, matching this file's own separation.
///
/// systemd-journal-less environments (macOS dev boxes, some CI) are a real,
/// expected absence, not a failure — `Unknown` says so honestly rather than
/// a false-clean `Pass`, per this repo's rule 4 (a probe that never ran must
/// say so, not read as a quiet window).
async fn pane_scope_oom_kill_check() -> Vec<InvariantResult> {
    const ID: &str = "session.pane_scope_not_oom_killed";
    let window_h: u64 = std::env::var("AMUX_PANE_OOM_WINDOW_H")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(6);
    // mixpeek-meta-worker, 2026-11-28: every 30 s pass read the whole window,
    // about 90,000 lines on mixpeek-dev (journalctl at 99.5% of a core for 5 s,
    // then the server splitting all of it) to find about 14 tmux-spawn lines.
    // The first pass in a process reads the window once; every later pass reads
    // only what came after the last cursor and keeps the matching lines.
    let cursor = slot(&PANE_OOM).cursor.clone();
    let since = format!("-{window_h}h");
    let mut args = vec!["--user", "-q", "--no-pager", "-o", "short-unix", "--show-cursor"];
    let after;
    match &cursor {
        Some(c) => {
            after = format!("--after-cursor={c}");
            args.push(&after);
        }
        None => args.extend(["--since", since.as_str()]),
    }
    let t0 = std::time::Instant::now();
    let output = tokio::process::Command::new("journalctl").args(&args).output().await;
    match output {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
            let mut st = slot(&PANE_OOM);
            let (read, kept) = pane_oom_fold(&mut st, &text, now, window_h as f64 * 3600.0);
            let ms = t0.elapsed().as_millis() as u64;
            if cursor.is_none() || ms > 1000 {
                tracing::info!(target: "amux::invariants", lines = read, kept, elapsed_ms = ms, incremental = cursor.is_some(),
                    measured = true, n_considered = read, verdict = "pane_oom_journal_read", "read the user journal for pane-scope OOM kills");
            }
            let lines: Vec<String> = st.hits.iter().map(|(_, l)| l.clone()).collect();
            checks::no_pane_scope_oom_kills(&lines)
        }
        Ok(out) => {
            // A cursor the journal no longer has (rotated away) starts over.
            slot(&PANE_OOM).cursor = None;
            vec![InvariantResult::unknown(
                ID,
                format!(
                    "journalctl exited {} — cannot confirm no pane was OOM-killed",
                    out.status
                ),
            )]
        }
        Err(e) => vec![InvariantResult::unknown(
            ID,
            format!("journalctl unavailable ({e}) — this host may not run systemd --user"),
        )],
    }
}

/// What the pane-scope OOM check carries between passes: the journal cursor it
/// read up to, and the tmux-spawn lines inside the window with their time.
#[derive(Default)]
struct PaneOomJournal {
    cursor: Option<String>,
    hits: Vec<(f64, String)>,
}

static PANE_OOM: std::sync::Mutex<PaneOomJournal> = std::sync::Mutex::new(PaneOomJournal { cursor: None, hits: Vec::new() });

fn slot<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Folds one `journalctl -o short-unix --show-cursor` read into `st`: keeps the
/// lines that name a tmux-spawn scope, takes the new cursor, and drops kept
/// lines older than the window. Returns (lines read, lines kept).
fn pane_oom_fold(st: &mut PaneOomJournal, text: &str, now: f64, window_s: f64) -> (usize, usize) {
    let mut read = 0;
    for line in text.lines() {
        if let Some(c) = line.strip_prefix("-- cursor: ") {
            st.cursor = Some(c.trim().to_string());
            continue;
        }
        read += 1;
        if line.contains("tmux-spawn-") {
            let ts = line.split_whitespace().next().and_then(|t| t.parse::<f64>().ok()).unwrap_or(now);
            st.hits.push((ts, line.to_string()));
        }
    }
    st.hits.retain(|(ts, _)| now - ts <= window_s);
    (read, st.hits.len())
}

/// Is the report control plane UP — are self-reports landing at all?
///
/// Reads the SAME `FleetSignals.reports` blob the status derivation reads, so
/// this cannot disagree with the mechanism it audits about what "reported"
/// means. The discriminator is the FLEET MINIMUM report age, not any per-lane
/// age: one idle lane going quiet for hours is normal, the youngest report
/// across the whole fleet being hours old is the control plane down (the
/// 2026-08-13 outage, where baked-in report hooks POSTed to the dead 8822).
fn self_reports_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "session.self_reports_landing";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    let signals = crate::api::sessions_legacy::FleetSignals::load(&conn);
    if signals.running.is_empty() {
        // Same reasoning as status_pane_check: no fleet is a real state but also
        // what a failed `tmux list-sessions` looks like. Not a pass.
        return vec![InvariantResult::unknown(
            ID,
            "no running tmux sessions visible",
        )];
    }
    // NAMESPACE: `signals.running` holds the tmux session names, which are the
    // `amux-<n>` form; `signals.reports` is keyed by the BARE `AMUX_SESSION`
    // name (`<n>`) the report POST carries. `probed_lanes()` bridges the two
    // with `format!("amux-{n}")` — do the same here, or every lookup misses and
    // the check reports "0 of N reporting" against a blob that is actually full
    // (caught immediately on first deploy, 2026-08-13). `agent_running` also
    // drops shell-only panes, which are not lanes and never report.
    let lanes: Vec<checks::LaneReport> = signals
        .running
        .iter()
        .filter_map(|t| t.strip_prefix("amux-"))
        .filter(|n| signals.agent_running(&format!("amux-{n}")))
        .map(|n| {
            let age = signals
                .reports
                .get(n)
                .and_then(|r| r["ts"].as_f64())
                .map(|ts| signals.now - ts);
            // AMUX-4917: what the last report SAID, not just when it landed.
            // Read from the same row `age` comes from, so the two cannot
            // describe different reports.
            let last_state = signals
                .reports
                .get(n)
                .and_then(|r| r["state"].as_str())
                .unwrap_or("")
                .to_string();
            checks::LaneReport {
                name: n.to_string(),
                report_age_s: age,
                last_state,
            }
        })
        .collect();
    // Policy in config, not baked in (ethos D4). Defaults: a fleet of >=10 lanes
    // with NObody reporting in an hour is unambiguously broken — a healthy fleet
    // transitions within minutes, and the incident's freshest was 2h.
    let min_lanes = std::env::var("AMUX_REPORT_MIN_LANES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let max_freshest_s = std::env::var("AMUX_REPORT_FRESHEST_MAX_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3600.0);
    checks::self_reports_landing(&lanes, min_lanes, max_freshest_s)
}

/// Read the report hooks OUT of `~/.claude/settings.json` (AMUX-2936).
///
/// Selection predicate: a command that mentions the report SCRIPT or the report
/// ENDPOINT. Both halves matter — matching only `hook-report.sh` would filter
/// every fork out of the denominator, leaving a check that can only ever pass,
/// and the fork this card exists for is exactly a command that hits the endpoint
/// without going through the script.
fn report_hooks_check() -> Vec<InvariantResult> {
    const ID: &str = "hooks.report_hooks_wired";
    let path = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join(".claude/settings.json");
    let parsed = std::fs::read_to_string(&path)
        .map_err(|e| format!("{} unreadable: {e}", path.display()))
        .and_then(|text| {
            serde_json::from_str::<serde_json::Value>(&text)
                .map_err(|e| format!("{} is not valid JSON: {e}", path.display()))
        })
        .map(|v| extract_report_hooks(&v));
    if let Err(ref why) = parsed {
        tracing::debug!(target: "invariants", "{ID}: {why}");
    }
    checks::report_hooks_wired(parsed)
}

fn large_read_hooks_check() -> Vec<InvariantResult> {
    const ID: &str = "hooks.large_read_guard_wired";
    let path = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join(".claude/settings.json");
    let parsed = std::fs::read_to_string(&path)
        .map_err(|e| format!("{} unreadable: {e}", path.display()))
        .and_then(|text| {
            serde_json::from_str::<serde_json::Value>(&text)
                .map_err(|e| format!("{} is not valid JSON: {e}", path.display()))
        })
        .map(|value| extract_large_read_hooks(&value));
    if let Err(ref why) = parsed {
        tracing::debug!(target: "invariants", "{ID}: {why}");
    }
    checks::large_read_hooks_wired(parsed)
}

fn extract_large_read_hooks(v: &serde_json::Value) -> Vec<checks::ReportHookEntry> {
    let mut entries = Vec::new();
    for (event, groups) in v["hooks"].as_object().into_iter().flatten() {
        for group in groups.as_array().into_iter().flatten() {
            for hook in group["hooks"].as_array().into_iter().flatten() {
                let command = hook["command"].as_str().unwrap_or_default().to_string();
                if !command.contains("large-read-guard.py") {
                    continue;
                }
                entries.push(checks::ReportHookEntry {
                    event: event.clone(),
                    command,
                    matcher: group["matcher"].as_str().map(String::from),
                });
            }
        }
    }
    entries
}

/// PURE so it can be driven by the incident's own settings.json shape.
///
/// Split out deliberately: an extractor that silently selects nothing makes the
/// whole check Unknown forever, which reads as "not applicable here" rather than
/// "broken" — the silent-probe failure, and the one shape a live green run
/// cannot distinguish. Tested below against both the correct wiring and the
/// forked wiring, so a selection bug fails a test instead of muting an invariant.
fn extract_report_hooks(v: &serde_json::Value) -> Vec<checks::ReportHookEntry> {
    let mut entries = Vec::new();
    for (event, groups) in v["hooks"].as_object().into_iter().flatten() {
        for g in groups.as_array().into_iter().flatten() {
            for h in g["hooks"].as_array().into_iter().flatten() {
                let command = h["command"].as_str().unwrap_or_default().to_string();
                if !(command.contains("hook-report.sh")
                    || command.contains("amux-report.sh")
                    || command.contains("/report"))
                {
                    continue;
                }
                entries.push(checks::ReportHookEntry {
                    event: event.clone(),
                    command,
                    matcher: g["matcher"].as_str().map(String::from),
                });
            }
        }
    }
    entries
}

#[cfg(test)]
mod report_hook_wiring_tests {
    use super::*;
    use crate::invariants::Status;

    /// The settings.json shapes verbatim: the one running now (correct), and the
    /// AMUX-2936 fork it replaced. Both must be SELECTED — the fork especially,
    /// since filtering it out is what would leave a check that cannot fail.
    /// AF-555. `non_terminal_statuses()` replaced a hand-written literal with a
    /// derivation over `TaskStatus::ALL`. A refactor that silently CHANGES the
    /// set would alter what `board.archived_cards_are_terminal` measures while
    /// staying green, so the old literal is pinned here as the control.
    ///
    /// Compared as SETS and by COUNT: a set comparison alone cannot see a
    /// duplicate, and a count alone cannot see a substitution.
    #[test]
    fn the_derived_live_status_set_still_equals_the_literal_it_replaced() {
        use std::collections::BTreeSet;
        // The exact literal from AF-544, before the derivation.
        const WAS: [&str; 6] = ["todo", "doing", "review", "backlog", "needsyou", "blocked"];
        let now = non_terminal_statuses();
        assert_eq!(
            now.iter().copied().collect::<BTreeSet<_>>(),
            WAS.iter().copied().collect::<BTreeSet<_>>(),
            "the derivation must measure the same statuses the literal did"
        );
        assert_eq!(now.len(), WAS.len(), "and hold no duplicates");
        // And it must be DERIVED, not a second literal: every entry has to
        // round-trip through the enum that now owns the fact.
        for st in &now {
            let parsed = crate::db::board_store::parse_status(st)
                .unwrap_or_else(|| panic!("{st} must parse"));
            assert!(parsed.claims_live_work(), "{st} must claim live work");
        }
        for st in amux_core::board::TaskStatus::ALL {
            if st.claims_live_work() {
                assert!(
                    now.contains(&crate::db::board_store::db_status_spelling(st)),
                    "a status added to the enum must join this set automatically: {st:?}"
                );
            }
        }
    }

    #[test]
    fn the_extractor_selects_both_the_wired_and_the_forked_shape() {
        // BUILT from the canonical list, not spelled out beside it. This
        // fixture was a THIRD copy of the six-event set (after the invariant's
        // and the installer's) and it drifted with them: when AMUX-4723 added
        // Notification, this one kept asserting Pass on a set that no longer
        // was one, and it only surfaced when the invariant's copy was corrected
        // (AMUX-4783). The matcher still rides on the GROUP for tool events,
        // which is the thing this test exists to pin.
        let mut events = serde_json::Map::new();
        for (event, args) in checks::CANONICAL_REPORT_HOOKS {
            let mut group = serde_json::json!({"hooks": [{
                "type": "command",
                "command": format!("bash \"$HOME/.amux/hook-report.sh\" {args}"),
            }]});
            if matches!(*event, "PreToolUse" | "PostToolUse") {
                group["matcher"] = serde_json::json!(".*");
            }
            events.insert((*event).to_string(), serde_json::json!([group]));
        }
        let wired = serde_json::json!({ "hooks": events });
        let got = extract_report_hooks(&wired);
        assert_eq!(
            got.len(),
            checks::CANONICAL_REPORT_HOOKS.len(),
            "every canonical report hook must be selected"
        );
        assert_eq!(
            got.iter()
                .find(|e| e.event == "PostToolUse")
                .unwrap()
                .matcher
                .as_deref(),
            Some(".*"),
            "the matcher lives on the GROUP, not the hook — reading the wrong level \
             reports every tool entry as matcher-less"
        );
        assert_eq!(checks::report_hooks_wired(Ok(got))[0].status, Status::Pass);

        let forked = serde_json::json!({"hooks": {
            "Stop": [{"hooks": [{"type": "command",
                "command": "curl -sk -X POST -d '{\"state\":\"idle\"}' \
                            \"$AMUX_URL/api/sessions/$AMUX_SESSION/report\""}]}]
        }});
        let got = extract_report_hooks(&forked);
        assert_eq!(
            got.len(),
            1,
            "an inline fork must be IN the denominator, not filtered out"
        );
        assert_eq!(
            checks::report_hooks_wired(Ok(got))[0].status,
            Status::Fail,
            "the incident shape must fail end to end, extractor included"
        );

        // A settings.json full of unrelated hooks must not be dragged in.
        let unrelated = serde_json::json!({"hooks": {
            "PostToolUse": [{"matcher": "Write|Edit", "hooks": [{"type": "command",
                "command": "bash .claude/check-and-commit.sh"}]}]
        }});
        assert!(
            extract_report_hooks(&unrelated).is_empty(),
            "unrelated hooks must not be selected"
        );
    }

    /// Wiring, on the REAL file. Vacuous where there is no settings.json (CI),
    /// and it says so rather than passing quietly — but on a machine that HAS
    /// report hooks, the monitor must reach a real verdict about them. This is
    /// the assertion that catches the extractor going blind against the actual
    /// on-disk shape, which no synthetic fixture can.
    #[test]
    fn the_report_hook_check_reaches_a_verdict_on_the_real_settings_file() {
        let path = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join(".claude/settings.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            eprintln!(
                "no {} — vacuous here, real on a fleet machine",
                path.display()
            );
            return;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            return;
        };
        if extract_report_hooks(&v).is_empty() {
            eprintln!("no report hooks configured — vacuous here");
            return;
        }
        let rs = report_hooks_check();
        assert_ne!(
            rs[0].status,
            Status::Unknown,
            "settings.json HAS report hooks but the monitor reached no verdict — the \
             extractor and the live file disagree: {rs:?}"
        );
    }
}

/// Count this window's session reports, split on whether the write was stamped.
///
/// Reads `_amux_request_log` directly because that is where the ANSWER is: the
/// `amux_session` column is the header stamp, and it is the same column the
/// attribution audit and the send-ledger read. Deriving it from anywhere else
/// would let the check disagree with the thing it describes.
/// AMUX-3397. The check itself only fails at critical, but the WARN
/// transition still lands in the server log — that is the "death spiral in
/// progress" line the card asks a log sweep to be able to catch, emitted on
/// the crossing rather than every cycle so it cannot wallpaper the log.
fn host_memory_check() -> Vec<InvariantResult> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static LAST_LEVEL: AtomicU32 = AtomicU32::new(0);
    let m = crate::api::health::mem_health();
    let lvl = m.pressure_level.unwrap_or(0);
    let prev = LAST_LEVEL.swap(lvl, Ordering::Relaxed);
    if lvl >= 2 && prev < 2 {
        tracing::warn!(
            pressure_level = lvl,
            swap_used_mb = m.swap_used_mb.unwrap_or(0.0),
            swap_total_mb = m.swap_total_mb.unwrap_or(0.0),
            "host memory pressure crossed to {} — the 08-19 panic class (AMUX-3397); \
             watch swap growth and consider shedding lanes",
            m.pressure,
        );
    }
    checks::host_memory_not_critical(m.pressure_level, m.swap_used_mb, m.swap_total_mb)
}

/// AMUX-3397. Filename + mtime only — most artifacts in this directory are
/// root-owned and unreadable to the server user, but the LISTING is enough
/// for the tripwire, and the fail text routes a human to the file.
/// What each `com.amux.*` launchd job runs, compared with origin/main (AF-1826).
/// None when the host has no LaunchAgents directory.
fn launchd_programs() -> Option<Vec<checks::LaunchdProgram>> {
    let home = std::env::var_os("HOME")?;
    let dir = std::path::Path::new(&home).join("Library/LaunchAgents");
    let entries = std::fs::read_dir(&dir).ok()?;
    let git = |dir: &std::path::Path, args: &[&str]| -> Option<Vec<u8>> {
        let o = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
        o.status.success().then_some(o.stdout)
    };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.starts_with("com.amux.") && name.ends_with(".plist")) {
            continue;
        }
        let job = name.trim_end_matches(".plist").to_string();
        let Some(json) = std::process::Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-"]).arg(e.path()).output().ok()
            .filter(|o| o.status.success())
            .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
        else {
            out.push(checks::LaunchdProgram { job, path: String::new(), verdict: "unreadable".into(), behind_s: None });
            continue;
        };
        let args: Vec<String> = json["ProgramArguments"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .or_else(|| json["Program"].as_str().map(|p| vec![p.to_string()])).unwrap_or_default();
        for path in args.into_iter().filter(|a| a.starts_with('/') && std::path::Path::new(a).is_file()) {
            let p = std::path::Path::new(&path);
            let parent = p.parent().unwrap_or(p);
            let Some(top) = git(parent, &["rev-parse", "--show-toplevel"]).map(|o| String::from_utf8_lossy(&o).trim().to_string()) else {
                out.push(checks::LaunchdProgram { job: job.clone(), path, verdict: "outside_repo".into(), behind_s: None });
                continue;
            };
            let top = std::path::Path::new(&top);
            let rel = p.strip_prefix(top).map(|r| r.to_string_lossy().to_string()).unwrap_or_default();
            let on_main = git(top, &["show", &format!("origin/main:{rel}")]);
            let here = std::fs::read(p).ok();
            let verdict;
            let mut behind_s = None;
            if on_main.is_none() || here.is_none() {
                verdict = "unreadable";
            } else if on_main == here {
                verdict = "matches";
            } else {
                // How long the checkout has been behind: now minus the time of
                // the oldest origin/main commit its HEAD lacks.
                let oldest = git(top, &["log", "--reverse", "--format=%ct", "HEAD..origin/main"])
                    .and_then(|o| String::from_utf8_lossy(&o).lines().next().and_then(|l| l.trim().parse::<i64>().ok()));
                behind_s = oldest.map(|t| chrono::Utc::now().timestamp() - t);
                verdict = if behind_s.is_some_and(|s| s > 3600) { "stale" } else { "catching_up" };
            }
            out.push(checks::LaunchdProgram { job: job.clone(), path, verdict: verdict.into(), behind_s });
        }
    }
    Some(out)
}

fn kernel_panic_check() -> Vec<InvariantResult> {
    let window_s = std::env::var("AMUX_PANIC_FRESH_S")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(7.0 * 86400.0);
    let dir = std::env::var("AMUX_PANIC_DIR")
        .unwrap_or_else(|_| "/Library/Logs/DiagnosticReports".into());
    let now = std::time::SystemTime::now();
    let mut files: Vec<(String, f64)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            // Dotfiles are the OS's staging copies (`.contents.panic` is
            // rewritten in place); the named artifact is the durable one.
            if name.starts_with('.') || !name.ends_with(".panic") {
                continue;
            }
            if let Ok(mt) = e.metadata().and_then(|md| md.modified()) {
                let age_s = now
                    .duration_since(mt)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                files.push((name, age_s));
            }
        }
    }
    // Same `now` the ages above were measured against (AMUX-3645): the check
    // derives its declared heal epoch as now - age + window, and a second
    // clock read here would offset every one of them by the scan duration.
    let now_epoch = now
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    checks::no_fresh_kernel_panic(&files, window_s, now_epoch)
}

/// AMUX-3489. The budget is env-tunable (AMUX_INVARIANT_RESULT_BUDGET) so a
/// deliberate fan-out increase moves the number in config rather than
/// re-tuning a constant; 500k sits ~10x above the post-differential-retention
/// steady state (~50k) and ~16x below the 8M incident specimen.
fn result_log_bounded_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "store.result_log_bounded";
    let budget = std::env::var("AMUX_INVARIANT_RESULT_BUDGET")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(500_000);
    match super::store::result_log_stats(&state.store) {
        Ok((rows, oldest_age_s)) => checks::result_log_bounded(rows, budget, oldest_age_s),
        Err(e) => vec![InvariantResult::unknown(
            ID,
            format!("could not count the log: {e}"),
        )],
    }
}

/// The board must be readable THROUGH THE READER THE API USES.
///
/// 2026-08-30, ~20 minutes, every session: `GET /api/board` answered
/// `{"error":"Invalid column type Real at index: 6, name: updated"}`. A runtime
/// job wrote `updated` with an f64; SQLite is dynamically typed so that row
/// stored REAL, and rusqlite's `FromSql` is strict per storage type, so
/// `issue_from_row` failed and took the WHOLE list read with it. 12,959 correct
/// rows made unreadable by 3 wrong ones.
///
/// NOTHING ALARMED. `/health` does not read the board. And this file already had
/// two board invariants which both stayed green, because each runs its OWN
/// `SELECT id, type ...` and never touches `updated` or `issue_from_row`. So 537
/// invariants were evaluated and not one of them asked the question the fleet
/// actually cared about: can the board be read?
///
/// That is ethos rule 1 — a view must share the predicate of the mechanism it
/// describes. "The issues table is queryable" and "the board is readable" are
/// different claims, and only the second is what a session loses.
///
/// So this check deliberately calls `list_issues`, the same function the handler
/// calls, rather than a SELECT of its own. A cheaper query would be a third
/// predicate that can pass while the API is down, which is precisely the failure
/// being closed. It is the one board check that must never be "optimised" into
/// its own SQL.
fn task_graph_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "board.graph_integrity";
    let result = state
        .store
        .read()
        .and_then(|conn| crate::db::task_graph_store::verify_graph(&conn));
    match result {
        Ok((n, verification)) => {
            let evidence = json!({"measured":true,"n_considered":n,"findings":verification.findings,
                "dependency_cycles":verification.dependencies.cycles,
                "unbuildable_count":verification.dependencies.unbuildable.len(),
                "lineage_cycles":verification.lineage.cycles});
            let row = if verification.valid {
                InvariantResult::pass(ID)
            } else {
                InvariantResult::fail(
                    ID,
                    "resolvable, acyclic task dependencies and parent lineage",
                    format!(
                        "{} graph findings; GET /api/graph/board",
                        verification.findings.len()
                    ),
                )
            };
            vec![row.evidence(evidence)]
        }
        Err(error) => vec![InvariantResult::unknown(ID, error.to_string()).evidence(
            json!({"measured":false,"n_considered":0,"why_unmeasured":error.to_string()}),
        )],
    }
}

/// The monitor's entry to [`board_list_read_check`]: a PASS is reused for
/// [`BOARD_LIST_READ_PASS_TTL`], a fail or unknown re-runs every tick so a
/// recovery shows at once. Profile 2026-12-07 (desktop): the full read of all
/// 33,102 cards (55 columns, a tags join, a sort) every 30 s was the
/// invariant monitor's largest cost and 14% of the server's active samples.
/// A board that becomes unreadable is still caught within the TTL, and every
/// GET /api/board fails loudly on its own in the meantime.
const BOARD_LIST_READ_PASS_TTL: std::time::Duration = std::time::Duration::from_secs(300);
static BOARD_LIST_READ_LAST_PASS: std::sync::Mutex<Option<(std::time::Instant, Vec<InvariantResult>)>> =
    std::sync::Mutex::new(None);

fn board_list_read_check_paced(state: &AppState) -> Vec<InvariantResult> {
    if let Some((at, rs)) = BOARD_LIST_READ_LAST_PASS.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        if at.elapsed() < BOARD_LIST_READ_PASS_TTL {
            return rs.clone();
        }
    }
    let rs = board_list_read_check(state);
    let passed = rs.iter().all(|r| r.status == crate::invariants::Status::Pass);
    *BOARD_LIST_READ_LAST_PASS.lock().unwrap_or_else(|p| p.into_inner()) =
        passed.then(|| (std::time::Instant::now(), rs.clone()));
    rs
}

fn board_list_read_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "board.list_read_succeeds";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    match crate::db::board_store::list_issues(
        &conn,
        &[],
        &[],
        crate::db::board_store::ArchivedFilter::All,
    ) {
        // A pass carries no count here (InvariantResult::pass takes only an id);
        // the point of this check is binary — the reader either works for the
        // whole table or it works for none of it.
        Ok(_rows) => vec![InvariantResult::pass(ID)],
        // The MESSAGE is the diagnosis. rusqlite names the column and the storage
        // class it refused ("Invalid column type Real at index: 6, name: updated"),
        // which is enough to find the offending writer without reproducing the
        // outage — so it is carried through verbatim rather than summarised.
        Err(e) => vec![InvariantResult::fail(
            ID,
            "list_issues returns rows for every non-deleted card",
            format!(
                "GET /api/board is DOWN for every session: {e}. One bad cell fails the \
                 whole list read. Find the row (e.g. SELECT id, typeof(updated) FROM issues \
                 WHERE typeof(updated) != 'integer') and the job that wrote it."
            ),
        )],
    }
}

fn card_type_vocabulary_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "board.card_types_are_in_vocabulary";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    // The vocabulary comes from KNOWN_TYPES, not from a literal here: a second
    // copy of the list is the drift this check exists to catch, one layer up.
    let placeholders = crate::db::board_store::KNOWN_TYPES
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT id, type FROM issues WHERE deleted IS NULL AND COALESCE(archived,0)=0 \
         AND status NOT IN ('done','verified','discarded') \
         AND COALESCE(type,'') NOT IN ({placeholders}) ORDER BY created"
    );
    let params: Vec<&dyn rusqlite::types::ToSql> = crate::db::board_store::KNOWN_TYPES
        .iter()
        .map(|t| t as &dyn rusqlite::types::ToSql)
        .collect();
    let rows: Result<Vec<(String, String)>, _> = conn.prepare(&sql).and_then(|mut st| {
        st.query_map(params.as_slice(), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1).unwrap_or_default(),
            ))
        })
        .map(|it| it.flatten().collect())
    });
    match rows {
        Ok(offenders) => checks::card_types_are_in_vocabulary(&offenders),
        Err(e) => vec![InvariantResult::unknown(
            ID,
            format!("could not read card types: {e}"),
        )],
    }
}

/// AF-191. Joins `frustrations.md` against the board so the ledger's own
/// primary grep cannot silently drift from what the cards say.
///
/// SOURCE ORDER, and it is the whole reason this is not a plain `include_str!`:
/// `frustrations.md` deploys on COMMIT, not on binary rebuild. The builder only
/// rebuilds when `crates/` or `Cargo.*` move, so a baked copy goes stale on
/// every ledger-only commit and the check would then fire on the healthy state —
/// the identical trap AF-132 already caught in the git-guard check above.
/// Worktree first (that is what a `grep` in this checkout sees, which is what
/// the file's header promises), then `HEAD`, then the baked copy as the no-repo
/// fallback (cloud image). Which one was used rides in the message and the
/// evidence of every evaluation, because "the report records WHICH source last
/// wrote it" is the only thing that distinguishes a stale read from a real
/// disagreement.
fn frustration_ledger_check(state: &AppState) -> Vec<InvariantResult> {
    const AGREE: &str = "frustrations.ledger_agrees_with_board";
    const REACH: &str = "frustrations.cards_are_reachable";
    const RETIRED: &str = "frustrations.retired_entries_stay_retired";
    const BAKED: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../frustrations.md"
    ));
    const BAKED_ARCHIVE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../frustrations-archive.md"
    ));
    let repo = crate::api::self_update::repo_dir();
    // One resolver for both files, so the ledger and the archive can never be
    // read from DIFFERENT commits. Comparing a worktree ledger against a baked
    // archive would report every entry archived since the last build as a
    // resurrection, which is the AF-132 trap this module already carries a
    // warning about one function up.
    let load = |name: &str, baked: &'static str| -> (String, &'static str) {
        repo.as_ref()
            .and_then(|d| {
                std::fs::read_to_string(d.join(name))
                    .ok()
                    .map(|s| (s, "worktree"))
            })
            .or_else(|| {
                let dir = repo.as_ref()?;
                let out = std::process::Command::new("git")
                    .args([
                        "-C",
                        &dir.to_string_lossy(),
                        "show",
                        &format!("HEAD:{name}"),
                    ])
                    .output()
                    .ok()?;
                out.status
                    .success()
                    .then(|| (String::from_utf8_lossy(&out.stdout).into_owned(), "HEAD"))
            })
            .unwrap_or_else(|| (baked.to_string(), "baked-at-build"))
    };
    let (md, source) = load("frustrations.md", BAKED);
    let (archive_md, archive_source) = load("frustrations-archive.md", BAKED_ARCHIVE);
    let archive_titles: Vec<String> = checks::parse_frustration_entries(&archive_md)
        .into_iter()
        .map(|e| e.1)
        .collect();
    // AF-434: the second key. Title alone missed a chimera (one entry's heading
    // over another's archived body); prose alone would miss the 17 AF-430
    // resurrections whose authors had revised the text before signing off.
    let archive_prints = checks::frustration_entry_fingerprints(&archive_md);
    let ledger_prints = checks::frustration_entry_fingerprints(&md);

    let entries = checks::parse_frustration_entries(&md);
    // Taken BEFORE the join loop consumes `entries`, and it is every title
    // rather than only the ones that yielded a card: all 29 of AF-430's
    // resurrected entries carried perfectly good CARD lines.
    let ledger_titles: Vec<String> = entries.iter().map(|e| e.1.clone()).collect();
    if entries.is_empty() {
        // Zero entries makes BOTH checks pass vacuously, which is the exact
        // theatre this module forbids. An empty ledger is either a drained file
        // or a broken parse and nothing here can tell them apart, so say so.
        let msg = format!("parsed 0 entries from {source} ({} bytes)", md.len());
        return vec![
            InvariantResult::unknown(AGREE, msg.clone()),
            InvariantResult::unknown(REACH, msg.clone()),
            InvariantResult::unknown(RETIRED, msg),
        ];
    }
    let Ok(conn) = state.store.read() else {
        // The board join needs the store; the ledger/archive comparison does
        // NOT, so it still runs and still reports. A check that goes silent
        // because a DIFFERENT check's dependency is down is how a resurrection
        // sits unseen through an outage.
        return vec![
            InvariantResult::unknown(AGREE, "store unreadable"),
            InvariantResult::unknown(REACH, "store unreadable"),
            checks::frustration_retired_entries_stay_retired(
                &ledger_titles,
                &archive_titles,
                &ledger_prints,
                &archive_prints,
                source,
            ),
        ];
    };
    // The prefixes THIS instance mints, read off the board rather than
    // hardcoded, so a new lane's prefix needs no edit here. An id whose prefix
    // is absent from every card we own belongs to another amux install.
    let local_prefixes: BTreeSet<String> = conn
        .prepare("SELECT DISTINCT substr(id, 1, instr(id,'-')-1) FROM issues WHERE instr(id,'-')>1")
        .and_then(|mut st| {
            st.query_map([], |r| r.get::<_, String>(0))
                .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();
    // Highest number this board has minted per prefix (AMUX-441).
    let local_max: std::collections::BTreeMap<String, u64> = conn
        .prepare(
            "SELECT substr(id, 1, instr(id,'-')-1), MAX(CAST(substr(id, instr(id,'-')+1) AS INTEGER)) \
             FROM issues WHERE instr(id,'-')>1 GROUP BY 1",
        )
        .and_then(|mut st| {
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map(|it| it.flatten().map(|(p, n)| (p, n.max(0) as u64)).collect())
        })
        .unwrap_or_default();
    let mut rows: Vec<checks::LedgerRow> = Vec::new();
    let mut cardless: Vec<(usize, String)> = Vec::new();
    for (line, title, file_status, session, cards) in entries {
        if cards.is_empty() {
            cardless.push((line, title.clone()));
        }
        for card in cards {
            // `deleted IS NULL` only: an ARCHIVED card is still readable and
            // still carries its status, and filtering it out here would report a
            // live link as broken — the archived-filter trap ethos rule 1 logs
            // five instances of.
            // `archived` comes back ALONGSIDE status, never as a filter
            // (AF-246). The comment above is still right that filtering it out
            // would report a live link as broken; the defect was that the flag
            // was not SELECTED at all, so `LedgerRow` could not express
            // "reachable" and the check compared the one axis it had. An
            // instrument that cannot state the discriminator is the bug
            // (ethos rule 4), and here it made an archived card behind a live
            // entry read as agreeing.
            let row: Option<(String, i64)> = conn
                .query_row(
                    "SELECT status, COALESCE(archived,0) FROM issues \
                     WHERE id=?1 AND deleted IS NULL",
                    [&card],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .ok();
            let (st, archived) = match row {
                Some((s, a)) => (Some(s), a != 0),
                None => (None, false),
            };
            rows.push(checks::LedgerRow {
                line,
                card,
                file_status: file_status.clone(),
                session: session.clone(),
                title: title.clone(),
                card_status: st,
                card_archived: archived,
            });
        }
    }
    let mut out = checks::frustration_ledger_agrees_with_board(&rows, source);
    out.extend(checks::frustration_cards_are_reachable_bounded(
        &rows,
        &cardless,
        &local_prefixes,
        &local_max,
        source,
    ));
    // AF-430.
    out.push(checks::frustration_retired_entries_stay_retired(
        &ledger_titles,
        &archive_titles,
        &ledger_prints,
        &archive_prints,
        if source == archive_source {
            source
        } else {
            "ledger and archive from different sources"
        },
    ));
    out
}

/// AF-535: the same defect AF-137 caught for session=NULL, one level up — a
/// card on an ISOLATED lane has a session, so it passes that check, and
/// board_drive still never offers it to anyone.
///
/// The isolation test is `session_is_isolated`, the SAME function board_drive
/// filters its lane list with, so the check and the mechanism cannot drift.
/// It is not expressible in SQL, hence the group-then-filter rather than one
/// query.
/// AF-543. The re-offer history is already in `task.claimed`; nothing counted it.
///
/// Window and threshold are consts rather than settings on purpose: this REPORTS
/// and does not throttle, so neither number changes behaviour, and a knob nobody
/// sets is a knob that drifts from the measurement that justified it.
const REPEAT_OFFER_WINDOW_S: i64 = 7 * 86_400;
/// Measured, not picked — see `checks::repeat_offers_are_visible`. Over 7 days:
/// 867 pairs claimed once, 104 twice, 39 three times, 9 at four, tail to 9x. The
/// distribution knees between 3 and 4.
const REPEAT_OFFER_THRESHOLD: i64 = 4;

/// AF-544, reported by studio-plg. The statuses a card can hold and still be
/// claiming live work; anything else is terminal and archiving it is correct.
///
/// DERIVED from `TaskStatus::claims_live_work`, not written out (AF-555). This
/// was a hand-maintained literal, and it was the ONLY place the fact lived —
/// so every other consumer re-derived it, including one in another repo and
/// another language that got it wrong and silently suppressed a page. A status
/// added to the enum now joins this list automatically, and cannot be added to
/// one and forgotten in the other.
///
/// AMUX-4801 moved the SQL-ready form to `board_store::live_work_status_list`,
/// because autofix needed the same fact and hand-wrote its inverse five times.
/// This stays as the Vec form its own callers want, derived identically.
fn non_terminal_statuses() -> Vec<&'static str> {
    amux_core::board::TaskStatus::ALL
        .iter()
        .filter(|s| s.claims_live_work())
        .map(|s| crate::db::board_store::db_status_spelling(*s))
        .collect()
}

fn archived_terminal_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "board.archived_cards_are_terminal";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    // The list is built from the const rather than inlined, so adding a status
    // there cannot leave this check quietly measuring the old set.
    let live_statuses = non_terminal_statuses();
    let placeholders = live_statuses
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let params: Vec<&dyn rusqlite::ToSql> = live_statuses
        .iter()
        .map(|s| s as &dyn rusqlite::ToSql)
        .collect();

    let by_status: Result<Vec<(String, i64)>, _> = conn
        .prepare(&format!(
            "SELECT status, COUNT(*) FROM issues WHERE deleted IS NULL              AND COALESCE(archived,0)=1 AND status IN ({placeholders})              GROUP BY status ORDER BY 2 DESC"
        ))
        .and_then(|mut st| {
            st.query_map(params.as_slice(), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map(|it| it.flatten().collect())
        });
    let Ok(by_status) = by_status else {
        return vec![InvariantResult::unknown(ID, "archived-status query failed")];
    };
    let params2: Vec<&dyn rusqlite::ToSql> = live_statuses
        .iter()
        .map(|s| s as &dyn rusqlite::ToSql)
        .collect();
    let worst = conn
        .prepare(&format!(
            "SELECT COALESCE(session,'<unassigned>'), COUNT(*) FROM issues              WHERE deleted IS NULL AND COALESCE(archived,0)=1              AND status IN ({placeholders}) GROUP BY 1 ORDER BY 2 DESC LIMIT 1"
        ))
        .and_then(|mut st| {
            st.query_row(params2.as_slice(), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
        })
        .ok();
    checks::archived_cards_are_terminal(&by_status, worst)
}

fn repeat_offer_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "board.repeat_offers_are_visible";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    let cut = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
        - REPEAT_OFFER_WINDOW_S as f64;
    // json_extract in SQL rather than pulling 1279 rows into Rust to group them:
    // the store can do this, and ethos rule 2 says not to spend the process on
    // string manipulation a GROUP BY already does.
    // The card's CURRENT status rides along, so the check can tell a live fault
    // from history: a pair that crossed the threshold on a card which has since
    // closed cannot be re-offered again (AMUX-4541). Measured on this board,
    // those are 23 of 40 pairs and 742 of 847 claims, so without the join the
    // headline is a resolved burst.
    let rows: Result<Vec<(String, String, i64, bool)>, _> = conn
        .prepare(
            "SELECT e.session, json_extract(e.data, '$.issue') AS issue, COUNT(*) AS n, \
                    COALESCE(MAX(i.status IN ('done','verified','discarded','quarantined','cancelled')), 0) \
             FROM session_events e LEFT JOIN issues i ON i.id = json_extract(e.data, '$.issue') \
             WHERE e.type='task.claimed' AND e.ts > ?1 AND issue IS NOT NULL \
             GROUP BY e.session, issue ORDER BY n DESC",
        )
        .and_then(|mut st| {
            st.query_map([cut], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)? != 0,
                ))
            })
            .map(|it| it.flatten().collect())
        });
    let Ok(all) = rows else {
        return vec![InvariantResult::unknown(ID, "task.claimed query failed")];
    };
    let total = all.len() as i64;
    let pairs: Vec<checks::RepeatOfferPair> = all
        .into_iter()
        .filter(|(_, _, n, _)| *n >= REPEAT_OFFER_THRESHOLD)
        .map(
            |(lane, card, claims, card_closed)| checks::RepeatOfferPair {
                lane,
                card,
                claims,
                card_closed,
            },
        )
        .collect();
    checks::repeat_offers_are_visible(&pairs, total, REPEAT_OFFER_THRESHOLD)
}

/// AMUX-4946: read `ps` the way the human who found the leak did.
///
/// Identifier-shaped keys only (`NAME=VALUE`, letters/digits/underscore), which
/// is exactly the env-assignment form `-e KEY=VALUE` produces. A flag-style
/// `--api-key=...` is the same hazard and is deliberately NOT matched: it also
/// matches ordinary references like `--secret-name=foo`, and a noisy security
/// invariant is one people learn to skip past.
///
/// The predicate is `tmux::env_pair_is_argv_safe`, the SAME one the spawn guard
/// refuses on, so the detector and the mechanism cannot come to disagree about
/// what counts as a secret.
/// AMUX-4957: compare the SERVED commit to origin/main.
///
/// `AMUX_REPO_DIR` is the same knob the builder itself reads, so the check
/// cannot end up looking at a different checkout from the one that deploys.
/// Every failure to read is UNKNOWN with a reason, never a pass — an
/// unmeasured deploy pipeline is not a healthy one, which is the entire lesson
/// of AMUX-4947.
async fn served_commit_check() -> Vec<InvariantResult> {
    let served = crate::activation::served().full.as_str();
    let Some(repo) = std::env::var("AMUX_REPO_DIR")
        .or_else(|_| std::env::var("AMUX_REPO"))
        .ok()
        .filter(|p| !p.trim().is_empty())
    else {
        return checks::served_commit_is_current(
            None,
            "AMUX_REPO_DIR is unset, so origin/main cannot be read",
            checks::deploy_lag_threshold_s(),
        );
    };
    let git = |args: Vec<String>| {
        let repo = repo.clone();
        async move {
            let out = tokio::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .await
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
    };
    let Some(origin_head) = git(vec!["rev-parse".into(), "origin/main".into()]).await else {
        let why = format!("git rev-parse origin/main failed in {repo}");
        return checks::served_commit_is_current(None, &why, checks::deploy_lag_threshold_s());
    };
    let range = format!("{served}..origin/main");
    let Some(behind) = git(vec!["rev-list".into(), "--count".into(), range.clone()]).await else {
        // The served commit is not in this repo — an unpushed or foreign build.
        // That is unmeasurable here, not healthy.
        let why = format!("the served commit {served} is not present in {repo}");
        return checks::served_commit_is_current(None, &why, checks::deploy_lag_threshold_s());
    };
    let behind: i64 = behind.parse().unwrap_or(0);
    // How long origin/main has been AHEAD of served: git's own record, so a
    // server restart (which a deploy causes) cannot reset it.
    //
    // AMUX-4977: this used to take the COMMITTER TIMESTAMP of the oldest
    // unserved commit, which measures when the work was WRITTEN, not when it
    // became the builder's job. A push held back for an hour lands as
    // hour-old commits and trips the threshold instantly, reporting a stall
    // that never happened.
    //
    // The reflog of origin/main records ARRIVAL, and is on disk, so it keeps
    // the restart-immunity the old choice was made for. Walking newest to
    // oldest, the entry immediately NEWER than the one matching `served` is
    // when origin/main first moved past it, which is exactly when this
    // divergence began.
    let (oldest_unserved_age_s, age_source) = if behind > 0 {
        let reflog = git(vec![
            "log".into(),
            "-g".into(),
            "--format=%H %gd".into(),
            "--date=unix".into(),
            "origin/main".into(),
        ])
        .await
        .unwrap_or_default();
        let began_at = checks::divergence_began_at(&reflog, served);
        match began_at {
            Some(t) => (chrono::Utc::now().timestamp() - t, "origin_reflog_arrival"),
            None => {
                // No reflog entry for the served commit: a fresh clone, a
                // pruned reflog, or a served build that never came from
                // origin/main. Fall back to committer time, which is the old
                // behaviour and can over-report, and SAY SO in the evidence.
                let stamps = git(vec!["log".into(), "--format=%ct".into(), range])
                    .await
                    .unwrap_or_default();
                let age = stamps
                    .lines()
                    .last()
                    .and_then(|t| t.trim().parse::<i64>().ok())
                    .map(|t| chrono::Utc::now().timestamp() - t)
                    .unwrap_or(0);
                (age, "commit_time_fallback")
            }
        }
    } else {
        (0, "not_behind")
    };
    checks::served_commit_is_current(
        Some(&checks::DeployLag {
            served: served.to_string(),
            origin_head,
            behind,
            oldest_unserved_age_s,
            age_source: age_source.to_string(),
            gate_hold: crate::api::self_update::gate_state()
                .as_ref()
                .and_then(|g| checks::gate_hold_reason(g, served)),
            target_wait_s: crate::api::self_update::gate_state()
                .as_ref()
                .and_then(|g| checks::target_wait_s(g, served, chrono::Utc::now().timestamp())),
            restart_pending: installed_awaiting_restart(served),
            gate_verdict: crate::api::self_update::gate_state().as_ref().and_then(|g| g["verdict"].as_str().map(str::to_string)),
            gate_target: crate::api::self_update::gate_state().as_ref().and_then(|g| g["target"].as_str().map(str::to_string)),
            target_is_served: crate::api::self_update::gate_state().as_ref().is_some_and(|g| {
                let t = g["target"].as_str().unwrap_or("");
                let n = t.len().min(served.len());
                n >= 7 && t[..n] == served[..n]
            }),
        }),
        "",
        checks::deploy_lag_threshold_s(),
    )
}

/// The tmux server's real binary (a symlink in /usr/local/bin is not what
/// macOS records) and TCC's Developer Tools list.
async fn worker_launcher_developer_tool() -> Result<(String, Vec<(String, i64)>), String> {
    let pid = crate::backend::tmux_health::observe().await.responding_pid.ok_or("no tmux server to check")?;
    tokio::task::spawn_blocking(move || Ok((pid_path(pid)?, developer_tool_rows()?)))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(target_os = "macos")]
fn pid_path(pid: u32) -> Result<String, String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is owned here and its true length is passed.
    let n = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return Err(format!("macOS did not name the binary of the tmux server (pid {pid})"));
    }
    buf.truncate(n as usize);
    String::from_utf8(buf).map_err(|e| e.to_string())
}

#[cfg(not(target_os = "macos"))]
fn pid_path(_pid: u32) -> Result<String, String> {
    Err("only macOS scans new binaries".into())
}

/// Read only. Needs Full Disk Access; without it this is unknown.
fn developer_tool_rows() -> Result<Vec<(String, i64)>, String> {
    let why = |e: rusqlite::Error| format!("macOS's permission list could not be read (the server needs Full Disk Access): {e}");
    let c = rusqlite::Connection::open_with_flags("/Library/Application Support/com.apple.TCC/TCC.db",
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(why)?;
    let mut st = c.prepare("SELECT client, auth_value FROM access WHERE service = 'kTCCServiceDeveloperTool'").map_err(why)?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(why)?;
    rows.collect::<Result<_, _>>().map_err(why)
}

/// The installed build, when it is not the served one and was installed within
/// [`checks::RESTART_PENDING_S`]: the server is about to restart onto it.
/// Read from the builder's provenance file (`ACTIVATION INSTALLED identity=`).
fn installed_awaiting_restart(served: &str) -> Option<String> {
    let path = std::env::var("AMUX_RS_BUILD_PROVENANCE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| crate::config::amux_home().join("rust-build-provenance.json"));
    let age_s = std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()?.as_secs() as i64;
    if age_s > checks::RESTART_PENDING_S {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
    let sha = v["sha"].as_str()?;
    let n = sha.len().min(served.len());
    if n >= 7 && sha[..n] == served[..n] {
        return None;
    }
    Some(format!("build {} installed {age_s}s ago; the server restarts onto it", sha.chars().take(12).collect::<String>()))
}

async fn argv_secret_check() -> Vec<InvariantResult> {
    const ID: &str = "security.no_secrets_in_process_argv";
    let output = tokio::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,etime=,command="])
        .output()
        .await;
    match output {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut found = Vec::new();
            let mut considered = 0usize;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                considered += 1;
                // pid, etime, then the command. AMUX-4985: etime is what tells
                // a 3d22h exposure apart from a 90-second agent shell, and the
                // two were previously the same verdict.
                let (pid, rest) = line.split_once(' ').unwrap_or((line, ""));
                let rest = rest.trim_start();
                let (ppid, rest) = rest.split_once(' ').unwrap_or((rest, ""));
                let rest = rest.trim_start();
                let (etime, rest) = rest.split_once(' ').unwrap_or((rest, ""));
                // The executable's NAME only (AMUX-6586), so a seconds-old
                // carrier can be traced to whatever launched it.
                let exe = rest
                    .split_whitespace()
                    .next()
                    .map(|a| a.rsplit('/').next().unwrap_or(a).to_string())
                    .unwrap_or_default();
                let age_s = crate::runtime_jobs::mac_health::parse_etime(etime);
                for token in rest.split_whitespace() {
                    let Some((key, value)) = token.split_once('=') else {
                        continue;
                    };
                    // ENV-VAR SHAPE, not merely identifier shape (AMUX-4964).
                    // Identifier shape alone matched `jsonwebtoken`, an npm
                    // package whose name uppercases to contain TOKEN.
                    if checks::argv_key_is_env_shaped(key)
                        && !checks::argv_value_is_expansion(value)
                        && !crate::backend::tmux::env_pair_is_argv_safe(key, value)
                    {
                        found.push(checks::ArgvSecret {
                            pid: pid.to_string(),
                            key: key.to_string(),
                            // LENGTH, never the value.
                            value_len: value.len(),
                            age_s,
                            exe: exe.clone(),
                            ppid: ppid.to_string(),
                            cmd_head: checks::argv_command_head(rest),
                        });
                    }
                }
            }
            checks::no_secrets_in_process_argv(&found, considered)
        }
        Ok(out) => vec![InvariantResult::unknown(
            ID,
            format!(
                "ps exited {} — cannot confirm no argv carries a credential",
                out.status
            ),
        )],
        Err(e) => vec![InvariantResult::unknown(
            ID,
            format!("ps unavailable ({e}) — cannot confirm no argv carries a credential"),
        )],
    }
}

async fn todo_reachable_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "board.todo_is_reachable_by_dispatch";
    // Scoped so the read guard is dropped before the awaits below.
    let per_lane = {
        let Ok(conn) = state.store.read() else {
            return vec![InvariantResult::unknown(ID, "store unreadable")];
        };
        let rows: Result<Vec<(String, i64)>, _> = conn
            .prepare(
                "SELECT COALESCE(session,''), COUNT(*) FROM issues \
                 WHERE deleted IS NULL AND COALESCE(archived,0)=0 AND status='todo' \
                 GROUP BY 1",
            )
            .and_then(|mut st| {
                st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                    .map(|it| it.flatten().collect())
            });
        let Ok(per_lane) = rows else {
            return vec![InvariantResult::unknown(ID, "query failed")];
        };
        per_lane
    };
    // Isolated boards are historical data, not dispatch queues. A managed
    // worker can be stopped or paused without losing ownership of its queue;
    // only a missing worker makes this assignment unreachable.
    let managed: Vec<_> = per_lane
        .into_iter()
        .filter(|(lane, _)| {
            !lane.is_empty()
                && !crate::api::session_verbs::session_is_isolated(lane)
                // The owner's board (OWNER) has no worker registration and is
                // not dispatched: its cards wait on the owner, not on a lane.
                && !lane.eq_ignore_ascii_case(crate::api::turn_end::owner_name().trim())
        })
        .collect();
    let total = managed.iter().map(|(_, n)| n).sum();
    let stranded = unregistered_board_owners(managed, &|lane| {
        crate::api::session_verbs::home()
            .join("sessions")
            .join(format!("{lane}.env"))
            .is_file()
    });
    checks::todo_is_reachable_by_dispatch(&stranded, total)
}

fn unregistered_board_owners(
    per_lane: Vec<(String, i64)>,
    registered: &dyn Fn(&str) -> bool,
) -> Vec<(String, i64)> {
    let mut stranded: Vec<_> = per_lane
        .into_iter()
        .filter(|(lane, _)| !registered(lane))
        .collect();
    stranded.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    stranded
}

#[cfg(test)]
mod isolated_board_diagnostics_tests {
    use super::*;

    #[test]
    fn isolated_transport_is_never_expected_to_capture_board_work() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        std::fs::write(dir.path().join("sessions/raw.env"), "CC_ISOLATED=1\n").unwrap();
        let prompt = "Implement parser validation and regression tests";
        assert!(!measures_board_capture("raw", prompt));
        assert!(measures_board_capture("managed", prompt));
        assert!(!measures_board_capture("", prompt));
    }

    #[test]
    fn only_missing_managed_owners_are_unreachable() {
        let lanes = vec![
            ("paused".into(), 3),
            ("stopped".into(), 5),
            ("missing".into(), 2),
        ];
        assert_eq!(
            unregistered_board_owners(lanes, &|name| name != "missing"),
            vec![("missing".into(), 2)]
        );
        assert!(unregistered_board_owners(vec![("active".into(), 4)], &|_| true).is_empty());
    }
}

fn autofix_dispatchable_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "board.autofix_cards_are_dispatchable";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    // Same open-statuses shape the board's own views use; desc marker is the
    // filer's fixed first line, so the check and the filer cannot drift apart
    // without this going red.
    let rows: Result<Vec<String>, _> = conn
        .prepare(
            "SELECT id FROM issues WHERE deleted IS NULL AND COALESCE(archived,0)=0 \
             AND status NOT IN ('done','verified','discarded') \
             AND COALESCE(session,'')='' \
             AND desc LIKE '%Filed automatically by amux%' ORDER BY created DESC",
        )
        .and_then(|mut st| {
            st.query_map([], |r| r.get::<_, String>(0))
                .map(|it| it.flatten().collect())
        });
    match rows {
        Ok(ids) => {
            let examples: Vec<String> = ids.iter().take(3).cloned().collect();
            checks::autofix_cards_are_dispatchable(ids.len() as i64, &examples)
        }
        Err(e) => vec![InvariantResult::unknown(ID, format!("query failed: {e}"))],
    }
}

fn reports_attributed_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "hooks.reports_are_attributed";
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    let since = crate::config::now_f64() - 3600.0;
    let row = conn.query_row(
        "SELECT COUNT(*), SUM(CASE WHEN COALESCE(amux_session,'')='' THEN 1 ELSE 0 END) \
         FROM _amux_request_log \
         WHERE method='POST' AND path LIKE '/api/sessions/%/report' AND ts >= ?1",
        [since],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
            ))
        },
    );
    match row {
        Ok((total, unattr)) => checks::reports_are_attributed(total, unattr),
        Err(e) => vec![InvariantResult::unknown(ID, format!("query failed: {e}"))],
    }
}

/// AF-410 (restored under AF-943): roll `guard_verdicts` up to one row per
/// checkout — the newest `GUARD_VERSION` it has reported in the window, and
/// how much traffic that version served.
///
/// `COALESCE(guard_version, 0)` deliberately keeps version-0 rows in the
/// rollup rather than filtering them in SQL: a checkout whose ONLY rows are
/// version 0 must reach the check and be reported as unmeasured, not vanish
/// into an empty result that reads identically to "no data at all". The
/// check applies the `>= 1` predicate itself, where the distinction is
/// expressible.
fn guard_reach_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "hooks.guard_reaches_every_checkout";
    let days = std::env::var("AMUX_INVARIANT_GUARD_WINDOW_D")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(14.0);
    let since = crate::config::now_f64() - days * 86_400.0;
    let Ok(conn) = state.store.read() else {
        return vec![InvariantResult::unknown(ID, "store unreadable")];
    };
    let mut stmt = match conn.prepare(
        "SELECT g.dir, g.gv, COUNT(*), COUNT(DISTINCT v.session) \
         FROM (SELECT dir, MAX(COALESCE(guard_version, 0)) gv FROM guard_verdicts \
               WHERE ts >= ?1 GROUP BY dir) g \
         JOIN guard_verdicts v \
           ON v.dir = g.dir AND COALESCE(v.guard_version, 0) = g.gv AND v.ts >= ?1 \
         GROUP BY g.dir, g.gv",
    ) {
        Ok(s) => s,
        Err(e) => return vec![InvariantResult::unknown(ID, format!("prepare failed: {e}"))],
    };
    let rows = stmt.query_map([since], |r| {
        Ok(checks::GuardCheckout {
            dir: r.get::<_, String>(0)?,
            version: r.get::<_, i64>(1)?,
            runs: r.get::<_, i64>(2)?,
            lanes: r.get::<_, i64>(3)?,
        })
    });
    let checkouts: Vec<checks::GuardCheckout> = match rows {
        Ok(it) => match it.collect::<Result<Vec<_>, _>>() {
            Ok(v) => v,
            Err(e) => {
                return vec![InvariantResult::unknown(
                    ID,
                    format!("row decode failed: {e}"),
                )]
            }
        },
        Err(e) => return vec![InvariantResult::unknown(ID, format!("query failed: {e}"))],
    };
    checks::guard_reaches_every_checkout(&checkouts)
}

/// The steering queue, joined against each target's reported state.
///
/// Reads the same `session_reports` blob the delivery gate reads, so the check
/// and the mechanism it audits cannot disagree about what "idle" means — the
/// ethos rule about a view sharing the predicate of the mechanism it describes.
async fn steering_queue_check(state: &AppState) -> Vec<InvariantResult> {
    const ID: &str = "queue.has_live_consumer";
    // Read everything from the store in a scope that ENDS before any await: the
    // rusqlite Connection guard and Statement are !Send, so they must be fully
    // out of scope (not merely dropped) before lane_block_reason's tmux await,
    // or the whole invariant future stops being Send. This also releases the
    // read lock before that terminal I/O rather than holding it across the await.
    let (reports, rows): (serde_json::Value, Vec<(String, f64, usize)>) = {
        let Ok(conn) = state.store.read() else {
            return vec![InvariantResult::unknown(ID, "store unreadable")];
        };
        let reports = conn
            .query_row(
                "SELECT value FROM prefs WHERE key='session_reports'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        let Ok(mut stmt) = conn.prepare(
            // COUNT(*) as well as MIN(queued_at): this query is grouped per
            // lane, so an invariant counting the rows it returns can only ever
            // say "1". queue.parked_behind_hold shipped doing exactly that.
            // A scheduled row counts from when it is due (STEER_DUE_AT_SQL), and
            // one not yet due is not parked.
            "SELECT session, MIN(MAX(queued_at, COALESCE(deliver_at,0))), COUNT(*) FROM steering_queue \
             WHERE COALESCE(deliver_at,0) <= (julianday('now') - 2440587.5) * 86400.0 GROUP BY session",
        ) else {
            // The table not existing is a real answer (nothing queued), but an
            // unreadable one is not; do not turn a failed read into a clean pass.
            return vec![InvariantResult::unknown(ID, "steering_queue unreadable")];
        };
        let rows: Vec<(String, f64, usize)> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, i64>(2)? as usize,
                ))
            })
            .map(|it| it.flatten().collect())
            .unwrap_or_default();
        (reports, rows)
    };

    let mut items: Vec<checks::QueuedItem> = Vec::with_capacity(rows.len());
    for (session, queued_at, queued_count) in rows {
        let report = &reports[&session];
        let idle = report["state"].as_str() == Some("idle");
        // The report's own timestamp IS when the lane went idle: the Stop hook
        // writes the row at the end of the turn and nothing rewrites it until
        // the next state change, so `ts` on an idle report is the moment of the
        // busy->idle transition (AMUX-3572).
        let idle_since = if idle { report["ts"].as_f64() } else { None };
        // block_reason is the SAME predicate the delivery loop gates on
        // (session_verbs::lane_block_reason), so the check cannot disagree with
        // the mechanism about ROUTABILITY either, which is the missing half that
        // made a renamed-away ghost target read as a dead consumer (AMUX-3084).
        let block_reason = crate::api::session_verbs::lane_block_reason(&session)
            .await
            .map(str::to_string);
        // AF-219: the report's "active"/"idle" split cannot name "waiting on a
        // human at a selector" -- an active report has no staleness bound,
        // since its only exit is the turn ending, and a turn blocked on a
        // human never ends. Only worth the extra pane scrape in the one
        // combination the report vocabulary cannot answer: routable
        // (block_reason is None) and not self-reported idle. Every other row
        // already has a decisive answer and does not pay this cost.
        let selector_wait = if block_reason.is_none() && !idle {
            let pane = crate::api::session_verbs::tmux_capture(&session, 12).await;
            crate::api::session_verbs::detect_claude_status(&pane) == "waiting"
                && !crate::api::session_verbs::is_rate_limit_menu(&pane)
        } else {
            false
        };
        items.push(checks::QueuedItem {
            queue: "steering".into(),
            target: session,
            queued_at,
            target_idle: idle,
            block_reason,
            idle_since,
            target_selector_wait: selector_wait,
            queued_count,
        });
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    // 300s: comfortably more than several delivery ticks, so a normal
    // busy->idle transition never trips it, but far below the 2h6m the real
    // incident reached.
    let mut out = checks::queue_has_live_consumer(
        &items,
        now,
        300.0,
        crate::api::session_verbs::steer_dead_letter_s(),
    );
    // Second question, same rows: `has_live_consumer` asks whether the REAPER
    // failed, and answers "no" for every deliberate hold. That is right and it
    // is why 61 messages parked up to 9.1 days behind paused lanes all read as
    // PASS (AMUX-5006). This one asks whether anything still expects them to
    // arrive.
    out.extend(checks::queue_parked_behind_hold(
        &items,
        now,
        checks::queue_parked_max_s(),
    ));
    out
}

/// Client call sites, extracted from the shipped artifacts.
///
/// Sourced from the EMBEDDED dashboard bytes rather than from disk: the binary
/// serves what it embedded, so checking a file on disk would audit a different
/// artifact than the one users load — the same class of mistake as verifying a
/// fix against a file the server is not running.
fn extract_caller_paths() -> Vec<checks::CallerPath> {
    let mut out = Vec::new();
    if let Some(js) = amux_dashboard::asset("app.js") {
        let text = String::from_utf8_lossy(&js);
        out.extend(scan_js_calls(&text, "spa:app.js"));
    }
    // THE CLI HALF (AMUX-2917). CallerPath::source has documented
    // `"spa:app.js" / "cli:amux"` since this check was written, and CLAUDE.md's
    // observability table describes the invariant as enumerating "SPA/CLI call
    // sites" — but only the SPA was ever scanned. The CLI is the fleet's other
    // real client (every `amux board`, `amux send`, `amux crm` is a curl), so
    // half the callers were outside the only check that can name an unrouted
    // one.
    //
    // Embedded at BUILD time, like app.js, deliberately: reading it off disk
    // would check whatever `amux` happens to be sitting in the checkout —
    // possibly a peer's mid-edit — instead of the source this binary was built
    // from. Same reason the e2e harness builds HEAD (AMUX-2924).
    out.extend(scan_shell_calls(
        include_str!("../../../../amux"),
        "cli:amux",
    ));
    out
}

/// Pull `"$AMUX_URL/api/..."` call sites out of the bash CLI, with their method.
///
/// METHOD IS KNOWABLE HERE, unlike in the SPA, because curl's own rules decide
/// it: an explicit `-X VERB` wins, otherwise `-d`/`--data`/`--data-binary`
/// means POST, otherwise GET. That is not a heuristic, it is curl's documented
/// behaviour — so these call sites carry `method_known: true` and a genuine
/// 405 (route exists, wrong verb) is detectable in the CLI as well.
///
/// Anchored on the `curl` token rather than on the path, and that is the whole
/// accuracy story: this file is 2400 lines of shell in which `/api/...` also
/// appears inside help text, echoed examples and comments. Requiring a `curl`
/// within the preceding window is what keeps a printed example (`echo "  curl
/// -sk \"$AMUX_URL/api/workers/...\""`) from being reported as a live caller —
/// though an echoed example that really is malformed will still be caught,
/// which is a feature.
/// The last `curl` in `w` that is a real INVOCATION, not the word inside a
/// longer identifier or a comment (AF-191).
///
/// Two tests, and neither is a guess:
///
/// * the character AFTER the token must not continue the word. This is the one
///   that fixes the reported bug: `rfind("curl")` matched `curl_exit`, a JSON
///   field name in a printf format 251 chars before a path mentioned in prose.
/// * the token's own line must not be a `#` comment. A curl in a comment is a
///   recipe, not a call.
///
/// What it deliberately does NOT require is a shell operator before the token.
/// I borrowed that from `cli_curl_timeout_guard.rs` on the first attempt and it
/// broke 42 of the CLI's 63 curl mentions, because PR 143 routed every real call
/// site through the `_curl` WRAPPER — so the preceding character is `_`. That
/// test's polarity is the opposite of this one's: it hunts BARE curl and
/// excludes `_curl` on purpose, where this hunts call sites and `_curl` IS the
/// call site. Same discriminator, inverted sign; copying it unchanged inverted
/// the check. The existing CLI-census cells caught it, which is what they are for.
fn rfind_curl_invocation(w: &str) -> Option<usize> {
    let b = w.as_bytes();
    let mut from = w.len();
    while let Some(rel) = w[..from].rfind("curl") {
        let after_ok = b
            .get(rel + 4)
            .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_' && *c != b'-');
        let before_ok = rel
            .checked_sub(1)
            .map(|i| b[i])
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let line_start = w[..rel].rfind('\n').map_or(0, |i| i + 1);
        let commented = w[line_start..rel].trim_start().starts_with('#');
        if after_ok && before_ok && !commented {
            return Some(rel);
        }
        if rel == 0 {
            break;
        }
        from = rel;
    }
    None
}

fn scan_shell_calls(sh: &str, source: &str) -> Vec<checks::CallerPath> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(p) = sh[i..].find("/api/") {
        let start = i + p;
        // The literal runs until a shell word terminator. A `$id` that is a WHOLE
        // mid-path segment is kept as a `:id` placeholder and scanning continues,
        // so a suffix after the param (the `/claim` in `/api/board/$id/claim`) is
        // checked, not discarded (AMUX-3134); a trailing or mid-segment `$` (and a
        // backtick) still ends the literal as an interpolated PREFIX.
        let (raw, consumed, mut interpolated) = extract_shell_path(&sh[start..]);
        i = start + consumed.max(1);

        // NOT trimming prose punctuation here, deliberately (AF-191). I wrote
        // that trim first — `/api/x,` in a sentence is a mention of `/api/x` —
        // and then could not construct a case where it mattered that the two
        // checks above do not already reject. A change no cell can pin is one
        // that ships on faith, so it came back out. If a specimen turns up
        // (an unquoted path with trailing punctuation on a non-comment line
        // after a real curl), add the trim WITH the cell that fails without it.
        let path = raw.trim_end_matches('/');
        if path.len() < 5 || !path.starts_with("/api/") {
            continue;
        }
        // A GLOB IS DOCUMENTATION, NOT A CALL SITE. `amux crm help` prints
        // "HTTP: /api/crm/*", and the curl anchor does NOT save it — the help
        // heredoc sits within 600 chars of the branch's real curls. So the
        // anchor narrows the phantom class, it does not eliminate it, and the
        // remaining shapes have to be named. `*` cannot appear in a request
        // path this server routes, so a literal containing one is prose.
        //
        // Caught by dumping what the scanner actually reported instead of
        // trusting the failure count: the census was clean, because the SPA
        // catch-all happens to match `/api/crm/*` today. A phantom that is
        // currently harmless is still a phantom, and it would have surfaced as
        // a false failure the moment that matching changed.
        if path.contains('*') || path.contains('{') || path.contains('%') {
            continue;
        }
        // A trailing slash is also a prefix (`/api/board/` before a space);
        // `extract_shell_path` already set `interpolated` for a cutting `$`/backtick.
        interpolated = interpolated || raw.ends_with('/');

        // Backward to the anchoring `curl`. Bash puts flags BEFORE the URL, so
        // backward is correct here — the opposite of the SPA, where the method
        // literal follows the URL.
        // THE PATH'S OWN LINE MUST NOT BE A COMMENT (AF-191). The reported
        // specimen was `# Ship the backlog to /api/client-debug, which logs …`
        // in the CLI — a sentence about an endpoint, not a call to it. Checked
        // here rather than only at the curl, because the two can sit on
        // different lines and it is the PATH whose line decides what it is.
        {
            let ls = sh[..start].rfind('\n').map_or(0, |i| i + 1);
            if sh[ls..start].trim_start().starts_with('#') {
                continue;
            }
        }
        let win_start = start.saturating_sub(600);
        let mut win_start = win_start;
        while win_start > 0 && !sh.is_char_boundary(win_start) {
            win_start -= 1;
        }
        let window = &sh[win_start..start];
        // A `curl` TOKEN IS NOT A CURL INVOCATION (AF-191).
        //
        // This was `rfind("curl")`, and on 2026-08-24 it matched `curl_exit` —
        // a JSON field name inside a printf format string 251 chars before a
        // path mentioned in a `#` comment. The guard that establishes "this
        // path is preceded by a curl call" was satisfied by a substring of an
        // identifier, so the invariant reported `GET /api/client-debug,` (note
        // the comma: prose punctuation) as an unmounted caller while the route
        // was mounted with both methods and answering 200.
        //
        // The discriminator is tsukimiya's, from `cli_curl_timeout_guard.rs` in
        // the same PR whose comment tripped this: a command starts a line or
        // follows a shell operator, so the character immediately before the
        // token decides it. Borrowed rather than re-derived — two spellings of
        // "is this a real invocation" is how they drift.
        let Some(curl_at) = rfind_curl_invocation(window) else {
            continue;
        };
        let cmd = &window[curl_at..];

        let method = if let Some(x) = cmd.find("-X ") {
            cmd[x + 3..]
                .split_whitespace()
                .next()
                .unwrap_or("GET")
                .trim_matches(|c: char| !c.is_ascii_alphabetic())
                .to_uppercase()
        } else if cmd.contains(" -d ") || cmd.contains("--data") {
            // curl: a body without an explicit verb is a POST.
            "POST".to_string()
        } else {
            "GET".to_string()
        };
        if method.is_empty() {
            continue;
        }
        out.push(checks::CallerPath {
            method,
            path: path.to_string(),
            source: source.to_string(),
            interpolated,
            method_known: true,
        });
    }
    out
}

/// Extract the request path of a `/api/...` shell call, KEEPING a mid-path shell
/// expansion (`$id`, `${id}`, `$1`) that forms a WHOLE segment as a `:id`
/// placeholder and continuing past it — so the LITERAL SUFFIX after the param
/// (the `/claim` in `/api/board/$id/claim`) is checked against the route table
/// instead of discarded (AMUX-3134). Returns `(path, bytes_consumed, interpolated)`.
///
/// The pre-AMUX-3134 scanner stopped at the first `$` and marked the whole thing
/// an interpolated PREFIX, so `/api/board/$id/claim` was recorded as
/// `/api/board/` and the `/claim` suffix — the part that was unrouted — was never
/// checked. That is why the claim endpoint was invisible to the very invariant
/// that exists to catch it.
///
/// Phantom-failure resistance is preserved (amux-frustrations' constraint: never
/// trade a false negative for a false positive on a check people act on): a `$`
/// is reconstructed ONLY when it is a whole segment (preceded by `/`, followed by
/// `/`). A trailing `$id`, a mid-segment `$` (`foo$bar`), or a `` ` `` still ends
/// the literal as an interpolated prefix, exactly as before — the reconstruction
/// only ADDS the mid-path-param shape, and the `:id` placeholder matches only at a
/// route PARAM position (via `segments_match`), so a wrong suffix finds no route
/// and a right one matches, with no path ever guessed.
fn extract_shell_path(rest: &str) -> (String, usize, bool) {
    let b = rest.as_bytes();
    let mut out = String::new();
    let mut j = 0usize;
    let mut interpolated = false;
    while j < b.len() {
        let c = b[j];
        if c == b'`' {
            interpolated = true;
            break;
        }
        if c.is_ascii_whitespace()
            || matches!(c, b'"' | b'\'' | b'?' | b'\\' | b')' | b';' | b'|' | b'>')
        {
            break;
        }
        if c == b'$' {
            // Bound the `$var` / `${var}` token.
            let tok_end = if j + 1 < b.len() && b[j + 1] == b'{' {
                rest[j..].find('}').map(|k| j + k + 1)
            } else {
                let mut k = j + 1;
                while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == b'_') {
                    k += 1;
                }
                (k > j + 1).then_some(k)
            };
            match tok_end {
                // A WHOLE mid-path segment: preceded by '/', followed by '/'.
                Some(te) if out.ends_with('/') && te < b.len() && b[te] == b'/' => {
                    out.push_str(":id");
                    j = te;
                    continue;
                }
                // Trailing or mid-segment expansion: a prefix, stop here.
                _ => {
                    interpolated = true;
                    break;
                }
            }
        }
        out.push(c as char);
        j += 1;
    }
    (out, j, interpolated)
}

/// Pull `API + '/api/...'` call sites out of the SPA, with their method.
///
/// Conservative by construction: only literal paths are extracted, and a path
/// built by interpolation is skipped rather than guessed at. A guessed path
/// would produce a phantom failure, and a check that cries wolf is one people
/// turn off — worse than the gap it was covering.
fn scan_js_calls(js: &str, source: &str) -> Vec<checks::CallerPath> {
    // Byte offsets from `find` are not necessarily char boundaries, and app.js
    // is full of box-drawing characters in comments. Slicing blind panicked on
    // the real bundle — caught by this module's own extractor test, which is
    // the argument for having one.
    let clamp = |i: usize| -> usize {
        let mut i = i.min(js.len());
        while i > 0 && !js.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(p) = js[i..].find("'/api/") {
        let start = i + p + 1;
        let Some(endrel) = js[start..].find('\'') else {
            break;
        };
        let end = start + endrel;
        let raw = &js[start..end];
        i = end;
        // Interpolated or query-bearing paths: keep the literal prefix only,
        // and skip if that leaves nothing addressable. Guessing at an
        // interpolated path produces phantom failures, and a check that cries
        // wolf gets turned off.
        let path = raw
            .split(['?', '$', '`'])
            .next()
            .unwrap_or("")
            .trim_end_matches('/');
        if path.len() < 5 || !path.starts_with("/api/") {
            continue;
        }
        // Is the literal followed by concatenation/interpolation? Then `path`
        // is a PREFIX (`'/api/board/' + id`) and must be matched leniently.
        // Also true when the literal itself ended in '/' or carried a template
        // marker. Getting this wrong is not a stricter check but a wrong one —
        // it produced 86 false failures on the first live run.
        let tail = &js[clamp(end)..clamp(end + 12)];
        let interpolated = raw.ends_with('/')
            || raw.contains('$')
            || raw.contains('`')
            || tail.trim_start().starts_with('+');
        // Method literal, looking FORWARD first: `fetch(API + '/x', {method:
        // 'POST'})` puts it after the URL, which is the overwhelmingly common
        // shape. A backward-only window read every POST as a GET and would
        // have made the whole 405 class invisible — the exact bug this census
        // exists to catch. Backward is still consulted for the
        // `const opts = {method:'PATCH'}; fetch(url, opts)` shape.
        // BOUNDED TO THE SAME STATEMENT. A flat 200-char window bleeds past the
        // end of this call and attaches a neighbour's verb: `fetch('/api/
        // layout-presets')` (a GET) sat within 200 chars of a later
        // `{method:'DELETE'}` and was reported as `DELETE /api/layout-presets`
        // — a route that does not exist, while the DELETE the client really
        // makes (`/api/layout-presets/{name}`) is mounted and fine. One
        // confirmed false positive in the 2026-08-11 census, on a check whose
        // entire output is a work list. The options object lives inside the
        // same statement, so stopping at the first `;` keeps every real shape
        // and drops the bleed.
        let fwd_raw = &js[clamp(end)..clamp(end + 200)];
        let fwd = fwd_raw.split(';').next().unwrap_or(fwd_raw);
        // BOUNDED THE SAME WAY, and for the same reason. Bounding only forward
        // left the bug alive by the other door: app.js:3826's plain GET picked
        // up the `{method:'DELETE'}` from the DIFFERENT call six lines earlier
        // and was still reported as `DELETE /api/layout-presets`. Take only the
        // text after the previous `;` — the current statement.
        //
        // The shape this fallback was kept for (`const opts = {method:'PATCH'};
        // fetch(url, opts)`) does not occur in app.js: the one indirect call
        // (apiCall, :1842) passes a VARIABLE url, so this extractor — which
        // scans for literal '/api/...' strings — never reaches it. The fallback
        // was buying nothing and costing a phantom row.
        let back_raw = &js[clamp(start.saturating_sub(200))..clamp(start)];
        let back = back_raw.rsplit(';').next().unwrap_or(back_raw);
        let find_m = |hay: &str| {
            ["POST", "PATCH", "DELETE", "PUT"]
                .iter()
                .find(|m| hay.contains(&format!("'{m}'")) || hay.contains(&format!("\"{m}\"")))
                .map(|m| m.to_string())
        };
        let observed = find_m(fwd).or_else(|| find_m(back));
        let method_known = observed.is_some();
        let method = observed.unwrap_or_else(|| "GET".into());
        out.push(checks::CallerPath {
            method,
            path: path.to_string(),
            source: source.to_string(),
            interpolated,
            method_known,
        });
    }
    out.sort_by(|a, b| (&a.path, &a.method).cmp(&(&b.path, &b.method)));
    out.dedup_by(|a, b| {
        a.path == b.path && a.method == b.method && a.interpolated == b.interpolated
    });
    out
}

/// One evaluation pass: check, persist, reconcile incidents.
pub async fn tick(state: &AppState) -> (Confidence, usize) {
    let t0 = std::time::Instant::now();
    let results = evaluate_all(state).await;
    let conf = super::rollup(&results);
    // Publish for /health (AMUX-2625): the endpoint everyone polls reads this
    // cached verdict rather than re-running the suite per request.
    super::record_confidence(conf, chrono::Utc::now().timestamp() as f64);
    let opened = store::record(&state.store, results, t0.elapsed().as_millis() as i64).await;
    if opened > 0 {
        tracing::warn!(
            opened,
            confidence = conf.as_str(),
            "invariant incidents opened"
        );
    }
    (conf, opened)
}

/// Background driver.
pub async fn run(state: AppState) {
    // Stagger past boot so the first pass sees a settled process rather than
    // half-initialised state, which would open incidents that immediately heal
    // and teach everyone the monitor is noisy.
    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
    loop {
        one_pass(&state).await;
        tokio::time::sleep(std::time::Duration::from_secs(TICK_SECS)).await;
    }
}

/// One monitor iteration. Returns true when the pass finished and its verdicts
/// are durable.
///
/// AMUX-4734. THE TICK NOW BOOKENDS THE PASS INSTEAD OF PRECEDING IT, and the
/// order is the whole fix. `registry::tick` used to fire at the TOP of the loop,
/// before the pass ran, which made `monitor.ticks` mean "a pass was started"
/// while every reader takes it to mean "a pass is done". Three separate wrong
/// answers came out of that one placement:
///
/// 1. A READER THAT WAITS FOR A TICK CAN SEE NO VERDICTS. That is the reported
///    symptom: ticks=1, last_tick_age_s=13.3, and verdicts_build=null beside
///    counts from the PREVIOUS generation, an internally inconsistent payload.
///    The window is not a write-commit gap: `store::record` already awaits its
///    `write_async`, so verdicts ARE durable once the pass returns. The window
///    is the whole pass.
///
/// 2. A HEALTHY MONITOR REPORTED ITSELF STALLED. `last_tick_age_s` measured
///    time since the pass STARTED, so it carried the pass duration. Measured on
///    this box: passes land 118s apart while `duration_ms` records only ~8.5s,
///    because `record` then waits on a contended store writer (AMUX-4744). With
///    stall_after_s(30) = 90, the endpoint served `state: "stalled"` on a
///    monitor whose verdicts were current and from the serving build.
///
/// 3. A MONITOR THAT PANICKED EVERY PASS LOOKED ALIVE FOREVER. The tick fired
///    before the spawn and the Err arm only logged, so ticks kept climbing while
///    zero verdicts were produced. That is precisely the failure the comment
///    below says this module exists to make visible, and the placement let it
///    happen quietly.
///
/// So the tick is now recorded ONLY when the pass returns Ok, which is after
/// `record` has awaited its write. `tick_start`/`tick_end` rather than the
/// one-shot `tick`, so `last_ms` also becomes the real wall time of a pass
/// instead of the zero that `tick` records by setting start and end together.
async fn one_pass(state: &AppState) -> bool {
    crate::runtime_jobs::registry::tick_start(crate::runtime_jobs::registry::ids::INVARIANTS);
    let st = state.clone();
    // A panic in one pass must not kill the monitor for the process
    // lifetime. A dead monitor is the failure this whole module exists to
    // make visible, so it must not be able to die quietly itself.
    match tokio::spawn(async move { tick(&st).await }).await {
        Ok(_) => {
            crate::runtime_jobs::registry::tick_end(crate::runtime_jobs::registry::ids::INVARIANTS);
            true
        }
        Err(e) => {
            // NO TICK on this path, deliberately. A pass that panicked produced
            // no verdicts, and letting it tick is what made a dead monitor
            // indistinguishable from a working one.
            tracing::error!(error = %e, "invariant tick panicked");
            false
        }
    }
}

#[cfg(test)]
mod tests {

    /// AMUX-4753. One route shape accumulates a `MAX(ts)` from each raw path
    /// that folds into it, and the fold has to keep the NEWEST.
    ///
    /// This cell exists because the rule was untestable where it was written:
    /// inline in `evaluate_all`, a mutation from `max` to `min` left the entire
    /// suite green. Order-independence is the half that matters — a fold that
    /// only works when the newest row happens to arrive last is a bug that
    /// reproduces on someone else's data.
    #[test]
    fn folding_recency_keeps_the_newest_reading_in_either_order() {
        use super::newest;
        let (old, new) = (1_000.0, 2_000.0);
        assert_eq!(
            newest(Some(old), Some(new)),
            Some(new),
            "newest arriving last"
        );
        assert_eq!(
            newest(Some(new), Some(old)),
            Some(new),
            "newest arriving first"
        );
        // ABSENCE IS NOT ZERO. A path with no timestamp must not drag a shape's
        // recency back to the epoch, and it must not erase one already known.
        assert_eq!(
            newest(Some(new), None),
            Some(new),
            "an unmeasured row erases nothing"
        );
        assert_eq!(
            newest(None, Some(old)),
            Some(old),
            "the first reading is adopted"
        );
        assert_eq!(
            newest(None, None),
            None,
            "nothing measured stays nothing measured"
        );
    }

    /// AMUX-4734: the tick BOOKENDS the pass, and only a completed pass ticks.
    ///
    /// A property of the SOURCE, because it is an ORDERING and the thing that
    /// goes wrong is someone moving one line. The behavioural cell above pins
    /// that verdicts are durable when a pass returns; this pins that the tick
    /// is taken at that moment rather than before the pass starts.
    ///
    /// Reading the source is the weaker instrument and it is the one that fits:
    /// driving `one_pass` means running `evaluate_all`, 693 checks that shell
    /// out to git and tmux, which took over 60 seconds against an empty store
    /// when tried.
    #[test]
    fn the_tick_is_taken_after_the_pass_and_only_when_it_completed() {
        let src = include_str!("monitor.rs");
        // BOUND THE SLICE TO ONE FUNCTION, at its closing brace in column 0.
        // A fixed character window swept past `one_pass` into this very test
        // module, whose assertion below contains the literal "registry::tick(",
        // so the guard matched its OWN source and failed on a correct file.
        // Third instance of that trap in this codebase today.
        let body_start = src.find("async fn one_pass(").expect("one_pass exists");
        let rest = &src[body_start..];
        let body = &rest[..rest
            .find("\n}\n")
            .map(|i| i + 2)
            .expect("one_pass is closed")];

        let start_at = body
            .find("tick_start(")
            .expect("the pass is bracketed with tick_start");
        let spawn_at = body
            .find("tokio::spawn(")
            .expect("the pass runs in a spawned task");
        let end_at = body.find("tick_end(").expect("the pass records a tick_end");
        let ok_at = body
            .find("Ok(_) =>")
            .expect("the completed arm is matched explicitly");

        assert!(start_at < spawn_at, "tick_start must precede the pass");
        assert!(
            spawn_at < end_at,
            "tick_end must come AFTER the pass: a tick taken first means a pass that was \
             STARTED, while every reader takes ticks to mean a pass that is DONE"
        );
        assert!(
            ok_at < end_at,
            "tick_end must sit in the Ok arm: a panicking pass that still ticks makes a dead \
             monitor indistinguishable from a working one"
        );

        // The one-shot `registry::tick(` sets last_start and last_end to the
        // same instant, so it can neither express a duration nor separate
        // start from finish. Using it here is what the fix replaced.
        assert!(
            !body.contains("registry::tick("),
            "one_pass must not use the one-shot tick; it cannot distinguish started from done"
        );
    }

    /// AMUX-4734: by the time a pass returns, its verdicts are ALREADY durable.
    ///
    /// This is the fact the card got wrong, and it decides the fix. The card
    /// said `record` "writes through write_async, so the rows land on the
    /// store's writer thread" and that the tick therefore beats the commit.
    /// `record` AWAITS that write. So there is no write-commit window at all,
    /// and the reported symptom came from somewhere else: the tick was being
    /// taken at the TOP of the loop, before the pass had even started.
    ///
    /// Pinning it here matters because the whole fix rests on it. Moving the
    /// tick to after the pass only makes `ticks` mean "durable" if `record` has
    /// really finished writing by then. If someone later drops the `.await`,
    /// the tick placement silently stops delivering what it promises, and this
    /// cell is what says so.
    ///
    /// Deliberately NOT driven through `one_pass`: that runs `evaluate_all`, 693
    /// checks, several of which shell out to git and tmux. A first cut of this
    /// cell did exactly that and ran for over 60 seconds against an empty temp
    /// store before being killed. A slow, environment-dependent cell in the
    /// shared suite buys less than it costs.
    #[tokio::test]
    async fn record_returns_only_after_its_verdicts_are_readable() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            std::sync::Arc::new(crate::db::Store::open(&dir.path().join("inv.db")).unwrap());

        let before: i64 = store
            .read()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM _amux_invariant_result", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(before, 0, "set-up: the fixture store starts empty");

        let results = vec![
            super::super::InvariantResult::pass("amux4734.control").entity("a"),
            super::super::InvariantResult::fail("amux4734.probe", "expected", "observed")
                .entity("b"),
        ];
        super::store::record(&store, results, 7).await;

        // IMMEDIATELY, with no sleep and no retry. A poll loop here would pass
        // against the very bug this pins, which is the difference between
        // testing durability and waiting for it.
        let after: i64 = store
            .read()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM _amux_invariant_result", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            after, 2,
            "record returned but its rows are not readable yet: {after} of 2"
        );
    }

    /// AMUX-4673: an all-zero sample must read as UNKNOWN, never as a FAIL.
    ///
    /// `cmd_history.intake_retry_at` holds 0 for "no retry pending", which
    /// `board_lifecycle` writes on every successful intake. Before the fix,
    /// `MAX(col)` over the newest rows returned 0, the unit check compared 0
    /// against now, and the invariant failed permanently over a healthy table.
    /// Measured live: 2 failures out of 72 entities, both this shape, with 500
    /// of the 500 sampled rows holding the sentinel.
    #[test]
    fn an_all_zero_timestamp_sample_is_unknown_not_a_false_max() {
        let conn = crate::db::migrate::test_memdb();
        for i in 0..5i64 {
            conn.execute(
                "INSERT INTO cmd_history (text, type, session, ts, origin, \
                 intake_called_at, intake_retry_at) \
                 VALUES ('x', 'msg', 's', ?1, 'test', 0, 0)",
                rusqlite::params![1_789_000_000i64 + i],
            )
            .unwrap();
        }

        assert_eq!(
            super::sampled_timestamp_max(&conn, "cmd_history", "intake_retry_at", 500),
            None,
            "0 is an unset sentinel; reporting it as a max makes the unit check fail forever"
        );

        // POSITIVE CONTROL. Without it this passes just as happily against an
        // empty table or a misspelled column, which would make it a test of the
        // fixture rather than of the NULLIF.
        assert_eq!(
            super::sampled_timestamp_max(&conn, "cmd_history", "ts", 500),
            Some(1_789_000_004.0),
            "a real timestamp column must still report its max, or the NULLIF is eating data"
        );
    }

    /// Skipping the sentinel must not skip the row carrying the unit evidence.
    #[test]
    fn one_real_timestamp_among_zeros_is_still_found() {
        let conn = crate::db::migrate::test_memdb();
        for i in 0..4i64 {
            conn.execute(
                "INSERT INTO cmd_history (text, type, session, ts, origin, intake_called_at) \
                 VALUES ('x', 'msg', 's', ?1, 'test', 0)",
                rusqlite::params![1_789_000_000i64 + i],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO cmd_history (text, type, session, ts, origin, intake_called_at) \
             VALUES ('x', 'msg', 's', 9, 'test', ?1)",
            rusqlite::params![1_789_499_020i64],
        )
        .unwrap();

        assert_eq!(
            super::sampled_timestamp_max(&conn, "cmd_history", "intake_called_at", 500),
            Some(1_789_499_020.0),
            "the one non-zero row is the only unit evidence there is; it must not be skipped"
        );
    }
    #[test]
    fn graph_invariant_distinguishes_corruption_from_an_unmeasured_probe() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            std::sync::Arc::new(crate::db::Store::open(&dir.path().join("graph.db")).unwrap());
        let state = crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let result = super::task_graph_check(&state);
        assert_eq!(result[0].status, crate::invariants::Status::Pass);
        assert_eq!(result[0].evidence["measured"], true);
        store
            .write(|conn| {
                conn.execute_batch(
                    "INSERT INTO issues(id,title,status,created,updated,depends_on) VALUES \
                ('G-1','cycle','todo',1,1,'[\"G-1\"]')",
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let result = super::task_graph_check(&state);
        assert_eq!(result[0].status, crate::invariants::Status::Fail);
        assert_eq!(result[0].evidence["n_considered"], 1);
        store
            .write(|conn| {
                conn.execute_batch("ALTER TABLE issues RENAME TO broken_issues")?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let result = super::task_graph_check(&state);
        assert_eq!(result[0].status, crate::invariants::Status::Unknown);
        assert_eq!(result[0].evidence["measured"], false);
    }

    // ── AF-317 fallout: the board's own readability had no invariant ────────
    //
    // 2026-08-30, ~20 minutes, every session: GET /api/board answered
    // {"error":"Invalid column type Real at index: 6, name: updated"}. A runtime
    // job wrote an f64 into an INTEGER column, rusqlite's FromSql is strict per
    // storage type, and `issue_from_row` took the whole 12,959-row list read down
    // over 3 cells.
    //
    // 537 invariants were being evaluated and none of them noticed, because both
    // existing board checks run their own `SELECT id, type ...` and never touch
    // the handler's reader. `/health` does not read the board either. So the
    // fleet lost its primary surface with every instrument green.
    //
    // These two pin the wiring rather than the incident. The incident itself is
    // now unreproducible here on purpose — 66a9e6ed hardened `updated` behind
    // `ts_i64`, so a REAL no longer breaks the read — which means a test that
    // planted a REAL would assert nothing about this check. What must stay true
    // is narrower and outlives that fix: when the handler's reader FAILS, this
    // check FAILS, whatever made it fail.

    /// A broken reader must produce a FAILING invariant, not an absent one.
    #[test]
    fn a_board_read_that_errors_is_reported_as_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        // Replace `issues` with a table that has none of the columns the
        // handler's SELECT names, so `list_issues` fails at prepare. The CAUSE
        // does not matter; that a reader failure surfaces as a failed invariant
        // does.
        store
            .write(|conn| {
                conn.execute_batch(
                    "DROP TABLE IF EXISTS issues; CREATE TABLE issues (nope TEXT);",
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .expect("break the table");
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let rs = super::board_list_read_check(&state);
        let r = rs
            .iter()
            .find(|r| r.invariant_id == "board.list_read_succeeds")
            .expect("the check must reach a verdict, not vanish");
        assert_eq!(
            r.status,
            crate::invariants::Status::Fail,
            "a board the API cannot read must FAIL this invariant; observed: {}",
            r.observed
        );
        assert!(
            r.observed.contains("DOWN for every session"),
            "the message must say what the fleet loses, not just quote rusqlite: {}",
            r.observed
        );
        assert!(
            r.observed.contains("typeof(updated)"),
            "and must carry the recovery query, which is how the 3 offending rows \
             were found without reproducing the outage: {}",
            r.observed
        );
    }

    /// CONTROL: a healthy board passes. Without this the check could be
    /// hard-failing and the test above would still be green.
    #[test]
    fn a_readable_board_passes_the_same_check() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let rs = super::board_list_read_check(&state);
        let r = rs
            .iter()
            .find(|r| r.invariant_id == "board.list_read_succeeds")
            .unwrap();
        assert_eq!(
            r.status,
            crate::invariants::Status::Pass,
            "a migrated, empty board is readable: {}",
            r.observed
        );
    }

    /// The decomposition check owns a query across `issues` and `issue_tags`.
    /// Exercise that query, not only the pure row checker: tags are a relation,
    /// and selecting an imaginary `issues.tags` column made the first live
    /// probe return Unknown while every pure test stayed green.
    #[test]
    fn decomposition_detail_check_reads_the_real_tag_relation() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO issues \
                     (id,title,desc,status,session,creator,owner_type,type,epic,next_action, \
                      acceptance_criteria,source,created,updated) \
                     VALUES ('D-1','Execute the child','Execute this complete child.','todo', \
                             'lane','lane','agent','code','E-1','Run the focused check', \
                             '[\"The focused check passes\"]','decomposition',1,1)",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO issue_tags (issue_id,tag,added_at) VALUES ('D-1','p0',1)",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let rows = super::decomposition_detail_check(&state);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, crate::invariants::Status::Pass, "{rows:?}");
        assert_eq!(rows[0].evidence["n_considered"], serde_json::json!(1));
    }

    use super::*;

    /// The BINDING for the provider-launch invariant (RR-0043 / AMUX-3153):
    /// `provider_launch_check` must reach a verdict, carry only its own id, and
    /// PASS on the REAL registry + launch table — because today every provider's
    /// launch binary matches its adapter's. A FAIL here is a genuine
    /// launcher/adapter divergence, which is the whole point; a dropped binding
    /// would return nothing, and the incident it guards was invisible for exactly
    /// that reason.
    #[test]
    fn the_provider_launch_check_is_wired_and_green_on_the_real_tables() {
        let rs = provider_launch_check();
        assert!(!rs.is_empty(), "the binding must reach a verdict");
        assert!(
            rs.iter()
                .all(|r| r.invariant_id == "provider.launch_matches_adapter"),
            "the sweep contract greps for this exact id"
        );
        let fails: Vec<_> = rs
            .iter()
            .filter(|r| r.status == crate::invariants::Status::Fail)
            .collect();
        assert!(
            fails.is_empty(),
            "launcher/adapter divergence on the live tables: {fails:?}"
        );
    }

    /// The BINDING, not the check. `status_agrees_with_pane` has negative
    /// controls of its own, but a pure check that `evaluate_all` never calls is
    /// a check nobody runs — the "capability that exists but reaches nobody"
    /// failure, one layer down. This asserts the wiring produces a verdict.
    ///
    /// Machine-independent by construction: on a box with a live tmux fleet it
    /// returns one result per probed lane, on one without it returns a single
    /// `Unknown`. What it may never do is return NOTHING, which is what a
    /// silently-dropped binding looks like.
    /// AF-246: the LOADER must actually read `archived`, not merely have a
    /// field for it.
    ///
    /// This test exists because a mutation proved the check-level tests cannot
    /// catch its absence. `checks::negative_controls::an_archived_card_behind_
    /// a_live_entry_is_reported_as_its_own_state` builds `LedgerRow`s directly,
    /// so gutting this loader to `(Some(s), false)` leaves it green — a real
    /// property, correctly asserted, one layer above where the defect would be
    /// introduced (AF-161's shape, found in my own work this time).
    ///
    /// So this one runs the SHIPPED path: a real store, a real archived issue,
    /// a real frustrations.md in a temp home, through `frustration_ledger_check`.
    #[test]
    fn the_ledger_loader_reads_archived_from_the_store() {
        let home = tempfile::tempdir().unwrap();
        // The ledger is read from `repo_dir()`, NOT from AMUX_HOME. The first
        // draft of this test wrote the fixture into the temp home and asserted
        // on the result — it read the REAL repo's frustrations.md the whole
        // time, whose cards are absent from this temp store, so every row was
        // skipped and the check passed for a reason that had nothing to do with
        // the property. It only surfaced because the assertion was written to
        // fail loudly rather than to confirm.
        //
        // AMUX_REPO_DIR is written into the fixture's server.env as well as the
        // process env, deliberately: HomeGuard restores exactly the fixture's
        // OWN server.env keys on drop (AMUX-3719), and Drop runs during unwind,
        // so a panic here cannot leak a temp repo dir into every later test.
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        // repo_dir() accepts only an amux checkout, which carries this file.
        std::fs::create_dir_all(repo.path().join("crates/amux-server")).unwrap();
        std::fs::write(repo.path().join("crates/amux-server/Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(
            repo.path().join("frustrations.md"),
            // The header's own template is indented on purpose; entries start at
            // a column-0 `## ` after the `---`, which is what the parser keys on.
            "# amux frustrations\n\n---\n\n\
             ## an entry whose card is put away\n\
             AREA: cli\nSEVERITY: slows\nSTATUS: open\nDATE: 2026-08-26\n\
             SESSION: amux\nCARD: ZZ-1\nSYMPTOM: x\nCOST: minutes\nFIX: y\n",
        )
        .unwrap();
        let _h = crate::api::settings::test_env::set_home(home.path());
        crate::api::settings::set_server_env_key(
            home.path(),
            "AMUX_REPO_DIR",
            &repo.path().to_string_lossy(),
        )
        .unwrap();
        std::env::set_var("AMUX_REPO_DIR", repo.path());
        // Set-up assertion: if the override did not take, every assertion below
        // is about the real repo's ledger and means nothing.
        assert_eq!(
            crate::api::self_update::repo_dir().as_deref(),
            Some(repo.path()),
            "AMUX_REPO_DIR override did not take; the test would read the real ledger"
        );

        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO issues (id, title, status, archived, created, updated) \
                     VALUES ('ZZ-1', 't', 'todo', 1, 0, 0)",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .expect("seed an ARCHIVED card");
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };

        let rs = frustration_ledger_check(&state);
        let agree = rs
            .iter()
            .find(|r| r.invariant_id == "frustrations.ledger_agrees_with_board")
            .expect("the agreement check must reach a verdict");

        // `todo` over an open entry AGREES on status. The only thing that can
        // make this fail is the archived flag having survived the query.
        assert_eq!(
            agree.status,
            crate::invariants::Status::Fail,
            "an archived card behind a live entry must fail; observed: {}",
            agree.observed
        );
        assert_eq!(
            agree.evidence["archived_open"].as_array().map(Vec::len),
            Some(1),
            "the loader dropped `archived` on the floor: {}",
            agree.evidence
        );

        // CONTROL, in the same test: unarchive the same card and the same
        // fixture must PASS. Without it, a build that failed every open entry
        // would satisfy the assertions above.
        state
            .store
            .write(|conn| {
                conn.execute("UPDATE issues SET archived=0 WHERE id='ZZ-1'", [])?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .expect("unarchive");
        let rs2 = frustration_ledger_check(&state);
        let agree2 = rs2
            .iter()
            .find(|r| r.invariant_id == "frustrations.ledger_agrees_with_board")
            .expect("verdict");
        assert_eq!(
            agree2.status,
            crate::invariants::Status::Pass,
            "the SAME entry over a LIVE todo card is agreement: {}",
            agree2.observed
        );
    }

    #[test]
    fn the_status_pane_check_is_actually_wired_into_the_monitor() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let rs = status_pane_check(&state);
        assert!(!rs.is_empty(), "the binding must always reach a verdict");
        // status_pane_check now wires TWO checks over the SAME lanes: the
        // pane-agreement check and its sharper inverse (AMUX-3047,
        // status.contradicts_fresh_idle_report). Which ids appear is
        // machine-dependent — a box with no tmux fleet early-returns a single
        // `status.agrees_with_pane` Unknown before the lanes (and so the second
        // check) are built, while a box with a live fleet emits both — so this
        // asserts the binding reaches a verdict with NO id outside the expected
        // pair (a third id leaking in is the failure). The second check's own
        // discrimination is proven machine-independently in
        // `checks::tests::fresh_idle_report_contradiction_*`.
        assert!(
            rs.iter().all(|r| {
                r.invariant_id == "status.agrees_with_pane"
                    || r.invariant_id == "status.contradicts_fresh_idle_report"
            }),
            "unexpected invariant id — the sweep contract greps for these exact strings"
        );
    }

    /// AF-410 (restored under AF-943): the binding must REACH A VERDICT
    /// against a real store, and it must be reachable from `evaluate_all`
    /// rather than merely existing. The original of this test (and the check
    /// it wires) shipped under AF-410 and was silently dropped ~10 hours
    /// later by a wholesale file-replacement merge resolution (9c17d990) that
    /// named neither in its commit message.
    #[test]
    fn the_guard_reach_check_is_actually_wired_into_the_monitor() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let rs = guard_reach_check(&state);
        assert!(!rs.is_empty(), "the binding must always reach a verdict");
        assert!(
            rs.iter()
                .all(|r| r.invariant_id == "hooks.guard_reaches_every_checkout"),
            "unexpected invariant id — the sweep contract greps for this exact string"
        );
        assert_eq!(
            rs[0].status,
            crate::invariants::Status::Unknown,
            "empty table must not read as healthy"
        );
        assert_eq!(rs[0].evidence["measured"], serde_json::json!(false));
    }

    /// ...and the binding must be REGISTERED in `evaluate_all`, not merely
    /// callable — a check that exists but is never called is exactly what
    /// 9c17d990 produced for ten hours (well, it dropped the check entirely,
    /// but a defined-and-unregistered check is the same failure mode this
    /// guards against for next time).
    #[test]
    fn the_guard_reach_check_is_registered_in_evaluate_all() {
        let src = include_str!("monitor.rs");
        let start = src
            .find("pub async fn evaluate_all")
            .expect("evaluate_all must exist — the registry is the thing being checked");
        let body = &src[start..];
        let end = body.find("\n}\n").map(|e| e + start).unwrap_or(src.len());
        assert!(
            src[start..end].contains("guard_reach_check(state)"),
            "hooks.guard_reaches_every_checkout is defined but never registered in \
             evaluate_all — it would never run"
        );
    }

    /// AMUX-3134: a mid-path `$id` is kept as a `:id` placeholder so the suffix
    /// after it is still extracted, while a trailing or mid-segment `$` stays an
    /// interpolated prefix (no path guessed). The absence of this is what hid
    /// /api/board/{id}/claim from route.callers_have_routes.
    #[test]
    fn extract_shell_path_keeps_a_mid_path_param_suffix() {
        let (p, _, interp) = extract_shell_path("/api/board/$id/claim\"");
        assert_eq!(p, "/api/board/:id/claim");
        assert!(
            !interp,
            "a whole path with a param is NOT an interpolated prefix"
        );
        let (p, _, interp) = extract_shell_path("/api/board/${card}/archive ");
        assert_eq!(p, "/api/board/:id/archive");
        assert!(!interp);
        // trailing $id -> prefix, still interpolated (unchanged, no guess)
        let (p, _, interp) = extract_shell_path("/api/board/$id\"");
        assert_eq!(p, "/api/board/");
        assert!(interp);
        // mid-segment $ (not a whole segment) -> prefix, interpolated
        let (p, _, interp) = extract_shell_path("/api/foo$bar/x ");
        assert_eq!(p, "/api/foo");
        assert!(interp);
    }

    /// The end-to-end regression, and the whole point of AMUX-3134: a CLI curl to
    /// /api/board/$id/claim is now a FULL caller path, so route.callers_have_routes
    /// reports Missing when the route is unmounted (the catch AMUX-3131 evaded and
    /// a human sweep had to make) and Ok once it is mounted — with no phantom on a
    /// path that IS routed.
    #[test]
    fn a_mid_path_param_caller_is_checked_against_the_route_table() {
        use crate::invariants::Status;
        let sh = "curl -sk -X POST \"$AMUX_API/api/board/$id/claim\"";
        let callers = scan_shell_calls(sh, "cli:amux");
        let claim = callers
            .iter()
            .find(|c| c.path.contains("claim"))
            .expect("the claim caller must be extracted");
        assert_eq!(claim.path, "/api/board/:id/claim");
        assert!(!claim.interpolated, "a full path, not a lenient prefix");
        assert_eq!(claim.method, "POST");

        // Unmounted -> Missing (the pre-AMUX-3131 world; THIS is the catch).
        let without: &[(&str, &[&str])] = &[("/api/board/{id}", &["GET", "PATCH"])];
        assert!(
            checks::route_callers_have_routes(without, &callers)
                .iter()
                .any(|r| r.status == Status::Fail && r.entity_key == "POST /api/board/:id/claim"),
            "an unrouted mid-path suffix must FAIL"
        );

        // Mounted -> Ok (no phantom on a routed path).
        let with: &[(&str, &[&str])] = &[("/api/board/{id}/claim", &["POST"])];
        assert!(
            checks::route_callers_have_routes(with, &callers)
                .iter()
                .any(|r| r.status == Status::Pass && r.entity_key == "POST /api/board/:id/claim"),
            "a mounted mid-path route must PASS"
        );
    }

    /// The SPA extractor must find real call sites in the shipped bundle. If it
    /// returns nothing the census silently covers nothing — the empty-probe
    /// trap this repo has hit repeatedly — so this is a control on the
    /// EXTRACTOR, not on the fleet.
    #[test]
    fn the_spa_extractor_finds_real_call_sites() {
        let calls = extract_caller_paths();
        assert!(
            calls.len() > 20,
            "expected many /api/ call sites in app.js, got {} — extractor is broken",
            calls.len()
        );
        assert!(
            calls.iter().any(|c| c.path.starts_with("/api/board")),
            "the SPA certainly calls /api/board; not finding it means the scan is wrong"
        );
    }

    /// Interpolated paths must be skipped, not guessed — a phantom failure
    /// trains people to ignore the check.
    /// A verb belonging to a LATER call must not be attached to this one.
    /// The flat 200-char forward window did exactly that and produced a
    /// confirmed false positive in the live census (2026-08-11): a plain GET
    /// reported as `DELETE /api/layout-presets`, a path that is not mounted,
    /// while the real DELETE goes to /api/layout-presets/{name} and works.
    /// A URL built into a variable puts the verb outside the URL's own
    /// statement, so no method is observable. The extractor must SAY so rather
    /// than default to GET and let the census file a phantom 405 — which is
    /// what `GET /api/dictate` was, while the real call five lines down is a
    /// POST.
    #[test]
    fn a_defaulted_verb_is_marked_as_not_observed() {
        let js = "const url = API + '/api/dictate?session=' + s;\n\
                  const r = await fetch(url, { method: 'POST' });";
        let got = scan_js_calls(js, "t");
        let d: Vec<_> = got.iter().filter(|c| c.path == "/api/dictate").collect();
        assert!(!d.is_empty(), "the path must still be extracted");
        for c in &d {
            assert!(
                !c.method_known,
                "no verb is in this statement — it must not be claimed as observed"
            );
        }
        // A verb in the SAME statement is still observed.
        let js2 = "await fetch(API + '/api/dictate', {method:'POST'});";
        let got2 = scan_js_calls(js2, "t");
        let d2: Vec<_> = got2.iter().filter(|c| c.path == "/api/dictate").collect();
        assert!(
            d2.iter().all(|c| c.method_known && c.method == "POST"),
            "{got2:?}"
        );
    }

    #[test]
    fn a_neighbours_method_is_not_attached_to_this_call() {
        let js = "const r = await fetch('/api/layout-presets');\n\
                  async function del(name) {\n\
                    await fetch('/api/layout-presets/' + name, {method:'DELETE'});\n\
                  }";
        let got = scan_js_calls(js, "t");
        let base: Vec<_> = got
            .iter()
            .filter(|c| c.path == "/api/layout-presets" && !c.interpolated)
            .collect();
        assert!(!base.is_empty(), "the plain GET must still be extracted");
        for c in &base {
            assert_eq!(
                c.method, "GET",
                "a later {{method:'DELETE'}} must not become this call's verb"
            );
        }
        // ...and the real DELETE is still found, as an interpolated prefix.
        assert!(
            got.iter()
                .any(|c| c.path == "/api/layout-presets" && c.interpolated && c.method == "DELETE"),
            "the parameterised DELETE must still be extracted: {got:?}"
        );
    }

    #[test]
    fn interpolated_paths_are_not_guessed() {
        let js = r#"fetch(API + '/api/workers/' + name + '/send', {method:'POST'})"#;
        let calls = scan_js_calls(js, "t");
        assert!(
            calls
                .iter()
                .all(|c| !c.path.contains("${") && !c.path.contains('`')),
            "must not emit interpolation fragments as paths"
        );
    }

    /// Method detection must see an explicit POST rather than defaulting to GET,
    /// or every verb-missing bug (the 405 class) is invisible to the census.
    #[test]
    fn explicit_method_is_detected() {
        let js = r#"await fetch(API + '/api/board', {method:'POST', body:x})"#;
        let calls = scan_js_calls(js, "t");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "POST", "a POST read as GET hides 405s");
    }
}

#[cfg(test)]
mod shell_scanner_tests {
    use super::*;

    /// curl's own rules, which is why these carry method_known=true: an
    /// explicit -X wins; a body without one is a POST; otherwise GET.
    #[test]
    fn the_method_comes_from_curls_rules_not_a_guess() {
        let sh = r#"
          curl -sk "$AMUX_URL/api/board"
          curl -sk -X PATCH -H 'x: y' -d "$body" "$AMUX_URL/api/prefs"
          curl -sk -d "$json" "$AMUX_URL/api/alert/owner"
          curl -sk -X DELETE "$AMUX_URL/api/schedules/SCHED-1"
        "#;
        let got: Vec<(String, String)> = scan_shell_calls(sh, "t")
            .into_iter()
            .map(|c| (c.method, c.path))
            .collect();
        assert_eq!(
            got,
            vec![
                ("GET".into(), "/api/board".into()),
                ("PATCH".into(), "/api/prefs".into()),
                ("POST".into(), "/api/alert/owner".into()),
                ("DELETE".into(), "/api/schedules/SCHED-1".into()),
            ]
        );
    }

    /// AF-191, the reported specimen verbatim: an endpoint named in a `#`
    /// comment was reported as an unmounted caller while the route was mounted
    /// with both methods and answering 200.
    ///
    /// Three things had to line up and all three are asserted:
    ///   the path carried prose punctuation           `/api/client-debug,`
    ///     (the visible symptom — NOT fixed by trimming it, see the scanner)
    ///   its line was a comment                        `# Ship the backlog to …`
    ///   the "is there a curl in front of it" guard    matched `curl_exit`, a
    ///     JSON field name in a printf format 251 chars earlier
    ///
    /// The third is the load-bearing one: a substring standing in for a
    /// structural test. Fixing only the punctuation would make this pass while
    /// leaving the scanner reading comments — the endpoint IS mounted, so the
    /// symptom disappears and the defect does not.
    #[test]
    fn a_path_named_in_a_comment_after_a_curl_shaped_identifier_is_not_a_caller() {
        let sh = "  printf '{\"ts\":%s,\"curl_exit\":%s,\"method\":\"%s\"}\\n' \\\n\
                  \x20   \"$(date -u +%s)\" \"$rc\" \"$method\"\n\
                  }\n\
                  \n\
                  # Ship the backlog to /api/client-debug, which logs the payload at INFO\n";
        let found = scan_shell_calls(sh, "cli:amux");
        assert!(
            found.is_empty(),
            "a path in a comment, preceded only by the identifier `curl_exit`, is prose: {found:?}"
        );

        // CONTROL 1 — the same path through the real wrapper IS a caller, or the
        // fix has not narrowed the scanner, it has blinded it. `_curl` is how
        // every call site in the CLI is written since PR 143.
        let real = "_curl -sk \"$AMUX_URL/api/client-debug\"\n";
        assert_eq!(
            scan_shell_calls(real, "cli:amux").len(),
            1,
            "a `_curl` call site must still be found — that is 42 of the CLI's 63 curl mentions"
        );

        // CONTROL 2 — a bare curl is still a caller too.
        let bare = "curl -sk \"$AMUX_URL/api/client-debug\"\n";
        assert_eq!(scan_shell_calls(bare, "cli:amux").len(), 1);

        // THE CELL THAT PINS THE CURL FIX ITSELF. Above, the comment check
        // catches the specimen first, so reverting the lookback leaves this
        // test green — I mutated it and it did, which is why this exists. Here
        // the path is on an ORDINARY line and the only `curl` in the lookback
        // is the identifier `curl_exit`, so the invocation test is the only
        // thing between prose and a false caller.
        let ident_only = "  printf '{\"curl_exit\":%s}\\n' \"$rc\"\n                          echo \"see $AMUX_URL/api/client-debug for details\"\n";
        assert!(
            scan_shell_calls(ident_only, "cli:amux").is_empty(),
            "`curl_exit` is an identifier, not an invocation — a substring match here is the \
             defect: {:?}",
            scan_shell_calls(ident_only, "cli:amux")
        );

        // THE CELL THAT PINS THE COMMENT CHECK. With a REAL curl earlier in the
        // file, the invocation test above is satisfied and only the path's own
        // line decides. This is the commoner shape in 2400 lines of shell than
        // the `curl_exit` coincidence: a genuine call, then prose mentioning a
        // different endpoint within the 600-char window.
        let real_curl_then_prose = "curl -sk \"$AMUX_URL/api/sessions\"\n                                    # see $AMUX_URL/api/client-debug for the payload format\n";
        let got = scan_shell_calls(real_curl_then_prose, "cli:amux");
        assert_eq!(
            got.len(),
            1,
            "the real call counts and the comment does not: {got:?}"
        );
        assert!(got[0].path.ends_with("/api/sessions"), "{:?}", got[0].path);

        // CONTROL 3 — punctuation is stripped, not the path.
        let punct = "_curl -sk \"$AMUX_URL/api/client-debug\",\n";
        let p = scan_shell_calls(punct, "cli:amux");
        assert_eq!(p.len(), 1);
        assert!(
            p[0].path.ends_with("client-debug"),
            "trailing comma must be gone: {:?}",
            p[0].path
        );
    }

    /// The anchor is what stops help text and comments being reported as live
    /// callers. Without it this file's 2400 lines of shell would produce
    /// phantom failures, and a check that cries wolf gets turned off.
    #[test]
    fn a_path_with_no_curl_in_front_of_it_is_not_a_caller() {
        let sh = r#"
          # see also /api/does-not-exist for the old contract
          echo "  try: $AMUX_URL/api/also-not-real"
        "#;
        assert!(
            scan_shell_calls(sh, "t").is_empty(),
            "comments and echoes are not call sites"
        );
    }

    /// `$` cuts the literal, so `/api/board/$id` is a PREFIX. Treating it as an
    /// exact path is what produced 86 false failures on the SPA scanner's first
    /// live run.
    #[test]
    fn an_expansion_makes_the_path_a_prefix() {
        let got = scan_shell_calls(r#"curl -sk "$AMUX_URL/api/board/$id""#, "t");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, "/api/board");
        assert!(got[0].interpolated, "an expansion means match leniently");
    }

    /// Documentation shapes are not call sites, even with a curl nearby — the
    /// anchor narrows the phantom class but does not eliminate it.
    #[test]
    fn a_glob_in_the_path_is_prose_not_a_caller() {
        let sh = r#"
          curl -sk "$AMUX_URL/api/crm/contacts"
          cat <<'EOH'
          amux crm — contacts (HTTP: /api/crm/*)
EOH
        "#;
        let got = scan_shell_calls(sh, "t");
        assert!(
            got.iter().all(|c| !c.path.contains('*')),
            "a glob is documentation: {:?}",
            got.iter().map(|c| &c.path).collect::<Vec<_>>()
        );
        assert!(
            got.iter().any(|c| c.path == "/api/crm/contacts"),
            "the real call still counts"
        );
    }

    /// The real CLI must yield real call sites — an extractor that finds
    /// nothing is broken, not vindicated (the empty-grep trap).
    #[test]
    fn the_real_cli_yields_call_sites() {
        let found = scan_shell_calls(include_str!("../../../../amux"), "cli:amux");
        assert!(
            found.len() > 20,
            "only {} call sites scraped from the CLI",
            found.len()
        );
        assert!(
            found.iter().any(|c| c.path.starts_with("/api/board")),
            "the CLI certainly calls /api/board"
        );
    }
}

#[cfg(test)]
mod extractor_wiring_tests {
    /// The CLI scan must actually be WIRED into the census, not merely exist.
    /// A scanner nobody calls and a codebase with no CLI defects produce the
    /// identical result — zero new failures — so the count alone cannot tell
    /// them apart (ethos rule 4).
    #[test]
    fn extract_caller_paths_includes_the_cli() {
        let all = super::extract_caller_paths();
        let cli: Vec<_> = all.iter().filter(|c| c.source == "cli:amux").collect();
        let spa: Vec<_> = all.iter().filter(|c| c.source == "spa:app.js").collect();
        assert!(!spa.is_empty(), "the SPA scan regressed");
        assert!(
            cli.len() > 10,
            "the CLI scan is not reaching the census — found {} cli callers out of {} total",
            cli.len(),
            all.len()
        );
    }
}

#[cfg(test)]
mod section_timing_tests {
    use super::{InvariantResult, SectionTimer};

    /// A mark attributes elapsed time to the checks that appeared SINCE the
    /// previous mark, not to everything accumulated so far. Getting that
    /// backwards is the whole failure mode of this instrument: every section
    /// would report the running total and the last one would look like the
    /// culprit no matter which is actually slow.
    #[test]
    fn each_section_owns_only_the_checks_it_added() {
        let mut out: Vec<InvariantResult> = Vec::new();
        let mut tm = SectionTimer::new();
        out.push(InvariantResult::pass("a"));
        out.push(InvariantResult::pass("b"));
        tm.mark(&out, "first");
        out.push(InvariantResult::pass("c"));
        tm.mark(&out, "second");
        // A SECTION THAT ADDS NOTHING still gets a row. Dropping it would hide
        // a section that is slow AND produces no result, which is the worst
        // combination and the easiest to lose.
        tm.mark(&out, "third-adds-none");
        let t = tm.into_timing();
        let counts: Vec<(&str, usize)> = t.sections.iter().map(|(l, _, n)| (*l, *n)).collect();
        assert_eq!(
            counts,
            vec![("first", 2), ("second", 1), ("third-adds-none", 0)]
        );
        // The parts cannot exceed the whole. A cheap arithmetic control: if
        // `mark` ever measured from `started` instead of `last`, the sum would
        // run away from the total.
        let sum: f64 = t.sections.iter().map(|(_, ms, _)| ms).sum();
        assert!(
            sum <= t.total_ms + 1.0,
            "sections sum to {sum}ms but the run took {}ms — marks are not consecutive",
            t.total_ms
        );
    }

    /// EVERY top-level section of `evaluate_all` is marked. A section added
    /// later with no mark would silently fold its cost into its neighbour, and
    /// the breakdown would still look complete.
    #[test]
    fn every_section_of_evaluate_all_is_marked() {
        let src = include_str!("monitor.rs");
        let body = src
            .split_once("pub async fn evaluate_all(")
            .expect("evaluate_all exists")
            .1;
        let body = body.split_once("\n}\n").expect("its closing brace").0;
        let sections = body.lines().filter(|l| l.starts_with("    // -- ")).count();
        let marks = body
            .lines()
            .filter(|l| l.trim_start().starts_with("tm.mark(&out,"))
            .count();
        assert!(
            sections > 0,
            "the section-comment convention changed; this check is now blind"
        );
        assert_eq!(
            marks, sections,
            "{sections} sections but {marks} marks — an unmarked section's cost is charged to \
             whichever section happens to precede it"
        );
    }
}

/// AMUX-4805. `cadence_seconds` is the deadline the unrecorded-outcome check
/// measures every schedule against, so a wrong number here silently moves the
/// bound for the whole fleet: too small and the check goes back to crying wolf
/// during normal recovery, too large and a dead schedule never surfaces.
#[cfg(test)]
mod cadence_seconds_tests {
    /// A mid-July noon: eight runs of any shape here stay clear of a
    /// daylight-saving change in every zone that has one.
    fn cadence_seconds(expr: &str) -> Option<i64> {
        use chrono::TimeZone;
        let july = chrono::Local.with_ymd_and_hms(2026, 7, 15, 12, 0, 0).single().expect("unambiguous");
        super::cadence_seconds_at(expr, july)
    }

    /// The shapes the live fleet actually runs, with the periods measured off
    /// `schedule_runs` on 2026-09-19: every-15m recovered in 14-15m, every-30m
    /// in 29-30m, every-4h in 240m, daily in 1440m.
    #[test]
    fn the_interval_and_daily_shapes_give_their_own_period() {
        assert_eq!(cadence_seconds("every 15m"), Some(900));
        assert_eq!(cadence_seconds("every 30m"), Some(1_800));
        assert_eq!(cadence_seconds("every 120m"), Some(7_200));
        assert_eq!(cadence_seconds("every 4h"), Some(14_400));
        assert_eq!(cadence_seconds("daily at 08:27"), Some(86_400));
    }

    /// Cron is the shape a per-expression table would have had to reimplement.
    /// SCHED-173 and SCHED-184 are both 4-hourly and both spelled as cron.
    #[test]
    fn cron_periods_come_out_without_a_second_parser() {
        assert_eq!(cadence_seconds("7 */4 * * *"), Some(14_400));
        assert_eq!(cadence_seconds("37 */4 * * *"), Some(14_400));
        assert_eq!(cadence_seconds("0 9 * * *"), Some(86_400));
    }

    /// The WIDEST gap wins. A weekday schedule runs Monday to Friday, so its
    /// Friday-to-Monday gap is three days while every other gap is one. Taking
    /// a narrow gap would call a perfectly healthy Saturday overdue, which is
    /// the same false positive this whole change exists to remove.
    #[test]
    fn a_weekday_schedule_is_measured_by_its_weekend_gap() {
        let got = cadence_seconds("every weekday at 09:00").expect("weekday parses");
        assert_eq!(
            got,
            3 * 86_400,
            "Friday to Monday is the gap that matters, got {got}s"
        );
    }

    /// An expression nobody can parse yields no deadline, and the check treats
    /// `None` as "never overdue". Returning a plausible default here would put
    /// the guesswork back one layer down where no test would see it.
    #[test]
    fn an_unparseable_expression_yields_no_deadline() {
        assert_eq!(cadence_seconds("whenever owner says so"), None);
        assert_eq!(cadence_seconds(""), None);
    }
}

#[cfg(test)]
mod unrecorded_schedule_sql_tests {
    use rusqlite::Connection;

    /// AMUX-5032. A schedule that legitimately FAILS every fire must still be
    /// able to clear a restart-orphaned `unknown`.
    ///
    /// The recovery subquery listed successes plus one refusal, so a schedule
    /// that never records an `ok` could never recover. SCHED-410 sat red for 13
    /// days across 7 episodes for exactly that reason, and only went green 22
    /// seconds after its script was fixed. SCHED-483 is the same shape while
    /// being HEALTHY: a daily GCP drift check that exits non-zero when it finds
    /// drift, so it can go months without an `ok`.
    ///
    /// Drives the SHIPPED query text, not a restatement of it.
    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE schedule_runs(id INTEGER PRIMARY KEY, schedule_id TEXT, ran_at REAL, \
                status TEXT, note TEXT, source TEXT, delivery TEXT, submission TEXT);
             CREATE TABLE schedules(id TEXT PRIMARY KEY, title TEXT, session TEXT, \
                schedule_expr TEXT, enabled INTEGER, deleted INTEGER);
             INSERT INTO schedules(id,title,session,schedule_expr,enabled,deleted) \
                VALUES('S1','drift check','lane','daily at 6am',1,NULL);",
        )
        .unwrap();
        c
    }
    fn run(c: &Connection, at: f64, status: &str, delivery: Option<&str>) {
        c.execute(
            "INSERT INTO schedule_runs(schedule_id,ran_at,status,delivery) VALUES('S1',?1,?2,?3)",
            rusqlite::params![at, status, delivery],
        )
        .unwrap();
    }
    fn recovered_at(c: &Connection) -> Option<f64> {
        c.query_row(super::UNRECORDED_SCHEDULE_OUTCOMES_SQL, [0.0f64], |r| {
            r.get::<_, Option<f64>>(5)
        })
        .unwrap()
    }

    #[test]
    fn a_later_recorded_failure_clears_a_restart_orphaned_unknown() {
        let c = db();
        run(&c, 100.0, "error", Some("unknown")); // the restart orphan
        assert_eq!(
            recovered_at(&c),
            None,
            "nothing after it yet, so it is still outstanding"
        );

        // The schedule fires again and the check legitimately FAILS. That is a
        // recorded outcome: the fire happened and the result was written down.
        run(&c, 200.0, "error", Some("shell"));
        assert_eq!(
            recovered_at(&c),
            Some(200.0),
            "a recorded failure is a recorded OUTCOME, which is what this \
             invariant measures"
        );
    }

    /// TWO ORPHANS AND NOTHING ELSE IS STILL OUTSTANDING — and this passes for
    /// a STRUCTURAL reason, not because of the `<> 'unknown'` guard.
    ///
    /// I wrote this first as "an orphan cannot recover another orphan" and
    /// mutated the guard to prove it: `<> 'unknown'` -> `<> 'nope'` left all
    /// four tests GREEN. The anchor is `MAX(r.ran_at)` over the unknown rows,
    /// so no unknown can ever be after it and the subquery never sees one. The
    /// guard is unreachable from this query shape.
    ///
    /// It stays, because it states the intent and would matter if the anchor
    /// ever stopped being the newest unknown. But it is NOT load-bearing today
    /// and no test can honestly claim it is, so this one claims what it
    /// actually establishes.
    #[test]
    fn two_orphans_with_no_later_fire_stay_outstanding() {
        let c = db();
        run(&c, 100.0, "error", Some("unknown"));
        run(&c, 200.0, "error", Some("unknown"));
        assert_eq!(recovered_at(&c), None);
    }

    #[test]
    fn a_success_still_recovers_exactly_as_before() {
        let c = db();
        run(&c, 100.0, "error", Some("unknown"));
        run(&c, 150.0, "ok", None); // a pre-delivery-column row
        assert_eq!(
            recovered_at(&c),
            Some(150.0),
            "NULL-delivery `ok` rows predate the column and must keep counting"
        );
    }

    #[test]
    fn a_refusal_still_recovers_exactly_as_before() {
        let c = db();
        run(&c, 100.0, "error", Some("unknown"));
        run(&c, 150.0, "refused", Some("refused"));
        assert_eq!(recovered_at(&c), Some(150.0));
    }
}

/// Whether a stalled builder should be kickstarted now. Pure: stalled means
/// the log is older than the invariant's own threshold; `last_kick` bounds
/// it to once per `min_gap_s`.
pub(crate) fn builder_kick_due(log_age_s: Option<f64>, last_kick_age_s: Option<f64>, min_gap_s: f64) -> bool {
    let stalled = log_age_s.is_some_and(|a| a > checks::BUILDER_INTERVAL_S * checks::BUILDER_MAX_INTERVALS);
    stalled && last_kick_age_s.is_none_or(|k| k >= min_gap_s)
}

/// `launchctl kickstart` (no `-k`: it starts the scheduled job, it kills
/// nothing). A job that is already running makes this a no-op. macOS only;
/// elsewhere there is no launchd job to start and nothing happens.
async fn builder_kickstart_if_stalled(log_age_s: Option<f64>) {
    use std::sync::Mutex;
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    if !cfg!(target_os = "macos") {
        return;
    }
    let last_age = LAST.lock().ok().and_then(|g| g.map(|t| t.elapsed().as_secs_f64()));
    if !builder_kick_due(log_age_s, last_age, 900.0) {
        return;
    }
    if let Ok(mut g) = LAST.lock() {
        *g = Some(std::time::Instant::now());
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let target = format!("gui/{uid}/com.amux.server-rs-builder");
    let out = tokio::process::Command::new("launchctl").args(["kickstart", &target]).output().await;
    let (ok, detail) = match &out {
        Ok(o) => (o.status.success(), String::from_utf8_lossy(&o.stderr).trim().chars().take(200).collect::<String>()),
        Err(e) => (false, e.to_string()),
    };
    tracing::warn!(target: "amux::invariants", verdict = "builder_stalled_kickstarted", ok, %detail,
        log_age_s = log_age_s.unwrap_or(-1.0), measured = true, n_considered = 1,
        "builder log silent past the deploy threshold; asked launchd to start {target}");
}

#[cfg(test)]
mod builder_kick_tests {
    use super::builder_kick_due;

    #[test]
    fn kicks_only_a_stalled_builder_and_at_most_every_fifteen_minutes() {
        assert!(!builder_kick_due(Some(120.0), None, 900.0), "a builder mid-cycle is not stalled");
        assert!(!builder_kick_due(None, None, 900.0), "an unmeasured log is not a stall");
        assert!(builder_kick_due(Some(7000.0), None, 900.0));
        assert!(!builder_kick_due(Some(7000.0), Some(60.0), 900.0), "bounded");
        assert!(builder_kick_due(Some(7000.0), Some(901.0), 900.0));
    }
}

#[cfg(test)]
mod enabled_schedule_clock_sql_tests {
    use super::enabled_schedule_clocks;
    use crate::invariants::{checks, Status};
    use rusqlite::Connection;

    const NOW: i64 = 1_800_000_000;

    /// Drives the SHIPPED `ENABLED_SCHEDULE_CLOCK_SQL` and row builder.
    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE schedules(id TEXT PRIMARY KEY, title TEXT, session TEXT, \
                schedule_expr TEXT, sched_type TEXT, enabled INTEGER, deleted INTEGER, \
                last_run TEXT, created INTEGER, next_run TEXT, not_before TEXT);
             CREATE TABLE schedule_audit(id INTEGER PRIMARY KEY, schedule_id TEXT, ts INTEGER, \
                field TEXT, old_value TEXT, new_value TEXT, source TEXT, by_who TEXT);",
        )
        .unwrap();
        c
    }
    fn add(c: &Connection, id: &str, expr: &str, enabled: i64, last_run: Option<i64>, created: i64) {
        c.execute(
            "INSERT INTO schedules(id,title,session,schedule_expr,sched_type,enabled,deleted,\
             last_run,created,next_run) VALUES(?1,'t','lane',?2,'recurring',?3,NULL,?4,?5,'')",
            rusqlite::params![id, expr, enabled, last_run.map(|t| t.to_string()), created],
        )
        .unwrap();
    }
    fn verdict(c: &Connection) -> (Status, String, serde_json::Value) {
        let (rows, scope) =
            enabled_schedule_clocks(c, NOW, chrono::Local::now(), 86_400).unwrap();
        let r = checks::enabled_schedules_are_firing(&rows, scope).remove(0);
        (r.status, r.observed, r.evidence)
    }

    #[test]
    fn a_disabled_stale_schedule_is_ignored_and_an_enabled_one_is_not() {
        let c = db();
        add(&c, "OFF", "every 5m", 0, Some(NOW - 86_400), NOW - 90_000);
        let (st, _, ev) = verdict(&c);
        assert_eq!(st, Status::Pass);
        assert_eq!(ev["total_enabled"], 0);
        add(&c, "ON", "every 5m", 1, Some(NOW - 3600), NOW - 90_000);
        let (st, obs, _) = verdict(&c);
        assert_eq!(st, Status::Fail);
        assert!(obs.contains("ON 't'") && !obs.contains("OFF"), "{obs}");
    }

    #[test]
    fn never_ran_measures_from_creation_and_a_reenable_resets_the_clock() {
        let c = db();
        add(&c, "NEW", "every 5m", 1, None, NOW - 100);
        assert_eq!(verdict(&c).0, Status::Pass, "created 100s ago is not late");
        add(&c, "OLD", "every 5m", 1, None, NOW - 7200);
        let (st, obs, _) = verdict(&c);
        assert_eq!(st, Status::Fail);
        assert!(obs.contains("OLD 't'") && obs.contains("never ran"), "{obs}");
        // Re-enabled 60s ago: silent since then, not since creation.
        c.execute(
            "INSERT INTO schedule_audit(schedule_id,ts,field,old_value,new_value) \
             VALUES('OLD',?1,'enabled','0','1')",
            [NOW - 60],
        )
        .unwrap();
        assert_eq!(verdict(&c).0, Status::Pass);
    }

    /// AF-1062: a PATCH that edits only the brief recomputes next_run from the
    /// edit, so the clock restarts there; a check's pass_state write does not.
    #[test]
    fn a_patched_brief_restarts_the_clock_and_a_check_write_does_not() {
        let c = db();
        add(&c, "BRIEF", "every 120m", 1, Some(NOW - 11_100), NOW - 900_000);
        let (st, obs, _) = verdict(&c);
        assert_eq!(st, Status::Fail, "silent 3h05m on a 2h cadence: {obs}");
        c.execute(
            "INSERT INTO schedule_audit(schedule_id,ts,field,old_value,new_value,source) \
             VALUES('BRIEF',?1,'pass_state','','ok','check')",
            [NOW - 600],
        )
        .unwrap();
        assert_eq!(verdict(&c).0, Status::Fail, "a check's write is not an edit");
        c.execute(
            "INSERT INTO schedule_audit(schedule_id,ts,field,old_value,new_value,source) \
             VALUES('BRIEF',?1,'command','old brief','new brief','api-patch')",
            [NOW - 7_000],
        )
        .unwrap();
        assert_eq!(verdict(&c).0, Status::Pass, "an edit 1h57m ago restarts the 2h clock");
    }

    #[test]
    fn one_shot_and_unparseable_rows_are_counted_not_judged() {
        let c = db();
        add(&c, "BAD", "whenever it feels right", 1, Some(NOW - 9_000_000), 1);
        c.execute(
            "INSERT INTO schedules(id,title,session,schedule_expr,sched_type,enabled,created) \
             VALUES('ONCE','t','lane','','once',1,1)",
            [],
        )
        .unwrap();
        let (st, _, ev) = verdict(&c);
        assert_eq!(st, Status::Pass);
        assert_eq!(ev["total_enabled"], 2);
        assert_eq!(ev["one_shot"], 1);
        assert_eq!(ev["unparseable"], 1);
        assert_eq!(ev["checked"], 0);
    }

    #[test]
    fn a_seasonal_cron_owes_nothing_before_its_season() {
        use chrono::TimeZone;
        // Created 2026-09-01 noon; fires daily 04:30 on Oct 13-31 only.
        let since = chrono::Local
            .with_ymd_and_hms(2026, 9, 1, 12, 0, 0)
            .unwrap()
            .timestamp();
        let (cad, owed) = super::owed_fire("30 4 13-31 10 *", since);
        assert_eq!(cad, Some(86_400));
        assert!(owed.unwrap() > 40 * 86_400, "{owed:?}");
        assert_eq!(super::owed_fire("every 5m", since), (Some(300), Some(300)));
        assert_eq!(super::owed_fire("whenever", since), (None, None));
    }
}

#[cfg(test)]
mod capture_off_tests {
    /// AMUX-6542: a prompt the capture path kept uncarded on purpose is not a
    /// dropped card; an ordinary uncarded prompt still counts.
    #[test]
    fn a_prompt_kept_uncarded_by_the_board_switch_does_not_count() {
        let ask = "can you review this and come up with a robust plan for the seo pages";
        assert!(super::counts_toward_capture("lane-a", ask, ""), "an ordinary prompt counts");
        assert!(!super::counts_toward_capture("lane-a", ask, "board_capture_off"), "a deliberate no-card does not");
        assert!(super::counts_toward_capture("lane-a", ask, "captured"), "other intake states still count");
    }

    /// AF-1150: the state comes from the row, so the proof runs the real SQL.
    #[test]
    fn a_prompt_intake_found_no_task_in_does_not_count() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let state = |raw: Option<&str>| -> String {
            conn.query_row(
                &format!("SELECT {} FROM (SELECT ?1 AS intake_result)", super::INTAKE_STATE_SQL),
                [raw],
                |r| r.get(0),
            )
            .unwrap()
        };
        let ask = "can you review this and come up with a robust plan for the seo pages";
        let question = state(Some(r#"{"state":"committed","task_ids":[]}"#));
        assert_eq!(question, super::INTAKE_DECIDED_NO_TASK);
        assert!(!super::counts_toward_capture("lane-a", ask, &question));
        let carded = state(Some(r#"{"state":"committed","task_ids":["AF-1"]}"#));
        assert_eq!(carded, "committed", "a committed task keeps its state");
        assert!(super::counts_toward_capture("lane-a", ask, &carded));
        assert_eq!(state(None), "", "no verdict still counts as a possible drop");
        assert_eq!(state(Some("not json")), "");
        assert_eq!(state(Some(r#"{"state":"board_capture_off"}"#)), "board_capture_off");
    }
}

#[cfg(test)]
mod pane_oom_journal_tests {
    use super::*;

    /// mixpeek-meta-worker, 2026-11-28: the check re-read six hours of journal
    /// every pass. A fold keeps only tmux-spawn lines, takes the cursor, and
    /// drops lines that left the window, so a later pass reads only new lines
    /// and still fails on a kill it saw earlier.
    #[test]
    fn a_later_read_keeps_earlier_kills_takes_the_cursor_and_drops_old_ones() {
        let mut st = PaneOomJournal::default();
        let kill = "1000.5 host systemd[9]: tmux-spawn-abc.scope: Failed with result 'oom-kill'.";
        let first = format!("900.0 host systemd[9]: tmux-spawn-old.scope: Failed with result 'oom-kill'.\n999.0 host sshd[1]: noise\n{kill}\n-- cursor: s=1;i=a\n");
        assert_eq!(pane_oom_fold(&mut st, &first, 1001.0, 3600.0), (3, 2));
        assert_eq!(st.cursor.as_deref(), Some("s=1;i=a"));
        // The next read has only new noise; the kill stays, and with no cursor line the old cursor stays.
        assert_eq!(pane_oom_fold(&mut st, "1002.0 host sshd[1]: more\n", 1002.0, 3600.0), (1, 2));
        assert_eq!(st.cursor.as_deref(), Some("s=1;i=a"));
        let lines: Vec<String> = st.hits.iter().map(|(_, l)| l.clone()).collect();
        assert!(checks::no_pane_scope_oom_kills(&lines).iter().any(|r| !r.evidence.is_null()), "a kill seen on an earlier read still fails");
        // Past the window the old kill is dropped.
        pane_oom_fold(&mut st, "-- cursor: s=1;i=b\n", 4550.0, 3600.0);
        assert_eq!(st.hits.len(), 1);
        assert_eq!(st.cursor.as_deref(), Some("s=1;i=b"));
    }
}
