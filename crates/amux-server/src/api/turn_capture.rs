//! One record per turn of the state it started from, so any turn can be run
//! again later with something changed (docs/design/turn-capture.md).
//!
//! `task_episodes` answers this per board card, and most workers have no board:
//! in the week to 2026-12-24, 10 of 103 workers with conversations had a row.
//! A turn is what every worker has. The provider's own start and stop events
//! reach `native_status::post`, which calls [`on_event`].
//!
//! A row joins three things:
//! - the CONVERSATION, by the provider's id. The transcript already holds the
//!   system prompt, the tool definitions, every tool result and the messages of
//!   each model request, so none of that is copied here.
//! - the WORLD, the checkout's files (`replay_store.rs`), at the start and end.
//! - the CONFIG, as hashes: settings layers hold credentials.
//!
//! Honest about lateness: reading a checkout takes seconds, so `world_at` says
//! when the files were read and [`readiness`] counts a turn as restorable only
//! within [`CLOSE_S`] of its start. Captures of one checkout are shared between
//! its workers and spaced by [`gap`], which bounds the cost at about a tenth of
//! the time (a thirtieth while the host is critical).
//!
//! On by default (`AMUX_REPLAY_CAPTURE=0` at any scope turns it off). An
//! isolated worker is never captured, whatever its settings say (A9; owner,
//! 2026-12-24). Nothing leaves this machine.
//!
//! Recovery: the row is written `pending` before the files are read. A server
//! killed in between leaves it pending, which counts as not restorable; the
//! moment has passed, so it is never filled in afterwards.

use super::replay_store::{repo_root, ReplayStore, World};
use super::{session_verbs as sv, AppState};
use axum::{
    extract::{Path as AxPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const KEY: &str = "AMUX_REPLAY_CAPTURE";
/// Files read within this many seconds of a turn's start count as its start.
pub const CLOSE_S: f64 = 30.0;
/// An event delivered this late (a replayed spool) says nothing about now.
const LATE_S: f64 = 600.0;
const MIN_FREE_GB: f64 = 20.0;
/// A rebuilt world is a working copy; it is removed after this long.
const OPENED_KEEP_S: u64 = 7 * 86_400;

fn env_f64(k: &str, d: f64) -> f64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

fn max_store_bytes() -> i64 {
    (env_f64("AMUX_REPLAY_MAX_GB", 50.0) * 1e9) as i64
}

/// Why this worker's turns are not captured, if they are not.
fn off_reason(worker: &str) -> Option<&'static str> {
    if !sv::scoped_gate_on(worker, KEY) {
        return Some("off");
    }
    sv::session_is_isolated(worker).then_some("isolated")
}

/// A checkout read this fast is read for every turn.
const CHEAP_S: f64 = 2.0;

/// How long a slow checkout's files are reused before they are read again.
fn gap(took_s: f64, critical: bool) -> f64 {
    (took_s * if critical { 30.0 } else { 10.0 }).clamp(5.0, 900.0)
}

// ── Reading a checkout, once for everyone who needs it ───────────────────────

#[derive(Clone)]
struct Taken {
    world: World,
    /// When the read began: an edit after this may or may not be in it.
    at: f64,
    took: f64,
    /// The sweep count when it was taken: a later sweep may have deleted it.
    epoch: u64,
}

/// How many sweeps have run (see `Taken::epoch`).
static EPOCH: AtomicU64 = AtomicU64::new(0);

type Slot = Arc<tokio::sync::Mutex<Option<Taken>>>;

fn slot(root: &Path) -> Slot {
    static SLOTS: OnceLock<Mutex<HashMap<PathBuf, Slot>>> = OnceLock::new();
    SLOTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).entry(root.to_path_buf()).or_default().clone()
}

/// Held (shared) from before a capture reads files until its row names them,
/// and (alone) by a deletion, whose sweep would otherwise remove files that a
/// row is about to name.
static GATE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Two checkouts are read at a time.
fn permits() -> &'static tokio::sync::Semaphore {
    static P: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    &P
}

/// The files of `root` at or after `asked`. A slow checkout may answer with an
/// earlier reading, but never one from before `changed`, the last moment a turn
/// is known to have edited it: `None` says it is too soon to read again.
async fn world(root: &Path, store: ReplayStore, asked: f64, changed: f64) -> anyhow::Result<Option<(Taken, bool)>> {
    let slot = slot(root);
    let mut last = slot.lock().await;
    let now = crate::config::now_f64();
    if let Some(t) = last.as_ref().filter(|t| t.epoch == EPOCH.load(Ordering::SeqCst)) {
        let wait = t.took > CHEAP_S && now - (t.at + t.took) < gap(t.took, crate::runtime_jobs::host_guard::critical_now().is_some());
        if t.at >= asked || wait && t.at >= changed {
            let mut t = t.clone();
            t.world.bytes_added = 0;
            return Ok(Some((t, true)));
        }
        if wait {
            return Ok(None);
        }
    }
    let _permit = permits().acquire().await?;
    let at = crate::config::now_f64();
    let r = root.to_path_buf();
    let world = tokio::task::spawn_blocking(move || store.capture(&r)).await??;
    let t = Taken { world, at, took: crate::config::now_f64() - at, epoch: EPOCH.load(Ordering::SeqCst) };
    *last = Some(t.clone());
    Ok(Some((t, false)))
}

// ── Rows ─────────────────────────────────────────────────────────────────────

fn config_of(worker: &str, build: &str) -> Value {
    use sha2::Digest;
    let home = sv::home();
    let sha = |p: &Path| std::fs::read(p).map(|b| hex::encode(sha2::Sha256::digest(b))).unwrap_or_default();
    let layers: BTreeMap<String, String> = sv::scope_env_layers(&home, worker)
        .iter()
        .map(|p| (p.strip_prefix(&home).unwrap_or(p).to_string_lossy().to_string(), sha(p)))
        .collect();
    json!({"settings": layers, "memory": sha(&home.join("memory").join(format!("{worker}.md"))),
        "amux_build": build, "utc_offset_s": chrono::Local::now().offset().local_minus_utc()})
}

struct Start {
    id: String,
    worker: String,
    provider: String,
    model: String,
    conversation: String,
    at: f64,
    work_dir: String,
    config: Value,
}

/// Open a row, closing any still open: a message sent while a turn runs is a
/// new decision, marked `mid_turn` because its files are not a clean start.
fn open_row(c: &Connection, s: &Start) -> rusqlite::Result<()> {
    let running = c.execute("UPDATE turn_captures SET ended_at=?2, end_reason='next_message' WHERE worker=?1 AND ended_at IS NULL",
        params![s.worker, s.at])?;
    c.execute(
        "INSERT INTO turn_captures (id, worker, provider, model, conversation, mid_turn, started_at, work_dir, config) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![s.id, s.worker, s.provider, s.model, s.conversation, (running > 0) as i64, s.at, s.work_dir, s.config.to_string()],
    )?;
    Ok(())
}

fn set_world(c: &Connection, id: &str, root: &Path, state: &str, t: Option<&Taken>, note: &str) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE turn_captures SET repo_root=?2, world_state=?3, world=?4, world_at=?5, left_out=?6, bytes_added=bytes_added+?7, note=?8,
           shared_with=(SELECT COUNT(DISTINCT o.worker) FROM turn_captures o WHERE o.repo_root=?2 AND ?2<>'' AND o.ended_at IS NULL
                         AND o.worker<>turn_captures.worker AND o.started_at>turn_captures.started_at-21600)
         WHERE id=?1",
        params![id, root.to_string_lossy(), state, t.map(|t| t.world.id.as_str()).unwrap_or(""), t.map(|t| t.at),
            t.map_or(0, |t| t.world.left_out as i64), t.map_or(0, |t| t.world.bytes_added as i64), note],
    )?;
    Ok(())
}

/// Off the async threads: the first call after a start walks the store.
async fn store_used() -> u64 {
    tokio::task::spawn_blocking(|| ReplayStore::at_home().used()).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, verdict = "replay_store_unmeasured", measured = false, "the store's size could not be read, so only the free-disk limit applies");
        0
    })
}

/// Why nothing more may be stored, if so.
fn no_room(used: u64) -> Option<&'static str> {
    if used as i64 >= max_store_bytes() {
        return Some("store_full");
    }
    crate::runtime_jobs::host_guard::disk_free_gb().is_some_and(|gb| gb < MIN_FREE_GB).then_some("disk_low")
}

async fn write(state: &AppState, f: impl FnOnce(&Connection) -> rusqlite::Result<()> + Send + 'static) -> bool {
    let r = state.store.write_async(move |c| f(c).map(|()| crate::db::WriteOutcome { applied: true, events: vec![] })).await;
    if let Err(e) = &r {
        counters::bump("write_failed");
        tracing::warn!(error = %e, verdict = "turn_capture_write_failed", measured = true, n_considered = 1, "a turn capture row was not written");
    }
    r.is_ok()
}

#[derive(PartialEq)]
enum Edge { Start, Stop, Session }

/// When a turn last ended in this checkout, or for this worker (its row names no
/// checkout until its files are read), as far as `at`. Files read before that lack what the turn did.
fn last_change(c: &Connection, root: &Path, worker: &str, at: f64) -> rusqlite::Result<f64> {
    c.query_row("SELECT COALESCE(MAX(ended_at),0) FROM turn_captures WHERE (repo_root=?1 OR worker=?2) AND ended_at<=?3",
        params![root.to_string_lossy(), worker, at], |r| r.get(0))
}

/// A provider's turn edge. Returns at once; never delays or fails the caller.
pub fn on_event(state: &AppState, worker: &str, event: &Value) {
    let edge = match event["event"].as_str() {
        Some("UserPromptSubmit") => Edge::Start,
        Some("Stop" | "StopFailure") => Edge::Stop,
        // A new process: a turn its predecessor never finished is over. A
        // compaction reports the same event in the middle of a live turn.
        Some("SessionEnd") => Edge::Session,
        Some("SessionStart") if event["start_source"] != "compact" => Edge::Session,
        _ => return,
    };
    let (state, worker, event) = (state.clone(), worker.to_string(), event.clone());
    crate::db::interactions::spawn(async move {
        if let Some(why) = off_reason(&worker) {
            counters::bump(why);
            return;
        }
        let _gate = GATE.read().await;
        match edge {
            Edge::Start => started(&state, &worker, &event).await,
            Edge::Stop => stopped(&state, &worker, &event).await,
            Edge::Session => {
                let at = event["event_ts"].as_f64().unwrap_or_else(crate::config::now_f64);
                write(&state, move |c| {
                    c.execute("UPDATE turn_captures SET ended_at=?2, end_reason='session' WHERE worker=?1 AND ended_at IS NULL AND started_at<=?2", params![worker, at]).map(drop)
                }).await;
            }
        }
    });
}

async fn started(state: &AppState, worker: &str, event: &Value) {
    let asked = crate::config::now_f64();
    let text = |k: &str| event[k].as_str().unwrap_or("").to_string();
    let work_dir = sv::expanduser(&sv::session_work_dir(worker));
    let id = ulid::Ulid::new().to_string();
    let s = Start {
        id: id.clone(), worker: worker.to_string(), provider: text("provider"), model: text("model"), conversation: text("session_id"),
        at: event["event_ts"].as_f64().unwrap_or(asked), work_dir: work_dir.to_string_lossy().to_string(),
        config: config_of(worker, &state.build_hash),
    };
    let at = s.at;
    if !write(state, move |c| open_row(c, &s)).await {
        return;
    }
    let (st, taken, root, note) = files(state, worker, &work_dir, at, asked, Edge::Start).await;
    counters::bump(st);
    if matches!(st, "failed" | "store_full" | "disk_low") {
        tracing::warn!(session = %worker, turn = %id, detail = %note, verdict = %format!("turn_capture_{st}"), measured = true, n_considered = 1,
            "this turn's files were not kept");
    } else {
        tracing::info!(session = %worker, turn = %id, lag_s = taken.as_ref().map(|t| t.at - at), took_s = taken.as_ref().map(|t| t.took),
            bytes = taken.as_ref().map(|t| t.world.bytes_added), verdict = %format!("turn_capture_{st}"), measured = true, n_considered = 1,
            "turn start recorded");
    }
    write(state, move |c| set_world(c, &id, &root, st, taken.as_ref(), &note)).await;
}

async fn files(state: &AppState, worker: &str, dir: &Path, at: f64, asked: f64, edge: Edge) -> (&'static str, Option<Taken>, PathBuf, String) {
    let none = |st, note: String| (st, None, PathBuf::new(), note);
    if asked - at > LATE_S {
        return none("late", format!("the event arrived {:.0}s after the turn began", asked - at));
    }
    let d = dir.to_path_buf();
    let Some(root) = tokio::task::spawn_blocking(move || repo_root(&d)).await.ok().flatten() else {
        return none("not_git", String::new());
    };
    if let Some(why) = no_room(store_used().await) {
        return (why, None, root, String::new());
    }
    // The turn that just ended may have edited until `at`. A record that cannot
    // be read rules reuse out.
    let changed = if edge == Edge::Stop { at } else { state.store.read().ok().and_then(|c| last_change(&c, &root, worker, at).ok()).unwrap_or(at) };
    match world(&root, ReplayStore::at_home(), asked, changed).await {
        Ok(None) => ("too_soon", None, root, String::new()),
        Ok(Some((t, reused))) => (if reused { "reused" } else { "captured" }, Some(t), root, String::new()),
        Err(e) => ("failed", None, root, e.to_string()),
    }
}

async fn stopped(state: &AppState, worker: &str, event: &Value) {
    let asked = crate::config::now_f64();
    let at = event["event_ts"].as_f64().unwrap_or(asked);
    let open = state.store.read().ok().and_then(|c| {
        c.query_row("SELECT id, work_dir FROM turn_captures WHERE worker=?1 AND ended_at IS NULL AND started_at<=?2 ORDER BY started_at DESC LIMIT 1",
            params![worker, at], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional().ok().flatten()
    });
    let Some((id, dir)) = open else { return };
    let i = id.clone();
    write(state, move |c| c.execute("UPDATE turn_captures SET ended_at=?2, end_reason='stop' WHERE id=?1", params![i, at]).map(drop)).await;
    if let (_, Some(t), ..) = files(state, worker, Path::new(&dir), at, asked, Edge::Stop).await {
        write(state, move |c| {
            c.execute("UPDATE turn_captures SET end_world=?2, end_world_at=?3, bytes_added=bytes_added+?4 WHERE id=?1",
                params![id, t.world.id, t.at, t.world.bytes_added as i64]).map(drop)
        }).await;
    }
}

// ── Reading ──────────────────────────────────────────────────────────────────

fn bad(status: StatusCode, code: &str, why: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "code": code, "error": why.into()}))).into_response()
}

/// Whose turns this caller may read: everyone's (`Ok(None)`: the owner, an
/// auditor or an admin), or its own.
fn reader(h: &HeaderMap) -> Result<Option<String>, Box<Response>> {
    match super::capabilities::acting_worker(&crate::config::amux_home(), h) {
        Some(w) => Ok(Some(w)),
        None if super::governance::can_read(h) => Ok(None),
        None => Err(Box::new(bad(StatusCode::FORBIDDEN, "replay_read_refused", "the owner, an auditor, an admin or the worker itself reads its turns"))),
    }
}

/// Restorable: the files were read close to a clean start, and the
/// conversation is known. One definition, used by the counts and the list.
const RESTORABLE: &str = "(world<>'' AND conversation<>'' AND mid_turn=0 AND ABS(world_at-started_at)<=30.0)"; // CLOSE_S

/// Why a turn that is not [`RESTORABLE`] is not, by the first reason that
/// rules it out. The counts and each listed turn say the same words.
const WHY_NOT: &str = "CASE WHEN mid_turn=1 THEN 'message sent during a turn' WHEN conversation='' THEN 'no conversation id' \
    WHEN world_state='pending' THEN 'files not read yet, or the server restarted' WHEN world_state='not_git' THEN 'not a git checkout' \
    WHEN world_state='store_full' THEN 'the store is full' WHEN world_state='disk_low' THEN 'the disk is nearly full' \
    WHEN world_state='too_soon' THEN 'a slow checkout, read too recently to read again' WHEN world_state='late' THEN 'the start was reported too late' WHEN world='' THEN 'the files could not be read' \
    ELSE 'files read more than 30s from the start' END";

pub fn readiness(c: &Connection, since: f64, used: u64) -> rusqlite::Result<Value> {
    let (turns, workers, restorable, whole, alone): (i64, i64, i64, i64, i64) = c.query_row(
        &format!("SELECT COUNT(*), COUNT(DISTINCT worker), COALESCE(SUM({RESTORABLE}),0), COALESCE(SUM({RESTORABLE} AND left_out=0),0),
                    COALESCE(SUM({RESTORABLE} AND shared_with=0),0) FROM turn_captures WHERE started_at>=?1"),
        [since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
    // Every turn that is not restorable, by the first reason that rules it out.
    let mut st = c.prepare(&format!(
        "SELECT {WHY_NOT}, COUNT(*)
           FROM turn_captures WHERE started_at>=?1 AND NOT {RESTORABLE} GROUP BY 1 ORDER BY 2 DESC"))?;
    let why: BTreeMap<String, i64> = st.query_map([since], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let first: Option<f64> = c.query_row("SELECT MIN(started_at) FROM turn_captures", [], |r| r.get(0))?;
    Ok(json!({
        "turns": turns, "workers": workers, "restorable": restorable, "restorable_with_every_file": whole,
        "restorable_with_the_checkout_to_itself": alone, "not_restorable": why,
        "store_bytes": used, "store_max_bytes": max_store_bytes(), "collecting_since": first,
        "stopped_because": no_room(used), "since_server_start": counters::snapshot(),
        "measured": true, "n_considered": turns,
    }))
}

#[derive(Deserialize, Default)]
struct Q {
    since_h: Option<f64>,
    worker: Option<String>,
    limit: Option<i64>,
}

fn read(state: &AppState, f: impl FnOnce(&Connection) -> rusqlite::Result<Value>) -> Response {
    match state.store.read().map_err(|e| e.to_string()).and_then(|c| f(&c).map_err(|e| e.to_string())) {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "measured": false, "why_unmeasured": e, "error": "the turn record could not be read"}))).into_response(),
    }
}

/// Counts only, so any caller of the API may ask.
async fn status(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let h = q.since_h.unwrap_or(24.0).clamp(0.0, 87_600.0);
    let used = store_used().await;
    read(&state, |c| {
        let mut v = readiness(c, crate::config::now_f64() - h * 3600.0, used)?;
        v["since_h"] = json!(h);
        Ok(v)
    })
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let restorable = r.get::<_, Option<bool>>("restorable")?.unwrap_or(false);
    Ok(json!({
        "id": r.get::<_, String>("id")?, "worker": r.get::<_, String>("worker")?, "provider": r.get::<_, String>("provider")?,
        "model": r.get::<_, String>("model")?, "conversation": r.get::<_, String>("conversation")?, "mid_turn": r.get::<_, bool>("mid_turn")?,
        "started_at": r.get::<_, f64>("started_at")?, "ended_at": r.get::<_, Option<f64>>("ended_at")?, "end_reason": r.get::<_, String>("end_reason")?,
        "work_dir": r.get::<_, String>("work_dir")?, "repo_root": r.get::<_, String>("repo_root")?,
        "world_state": r.get::<_, String>("world_state")?, "world": r.get::<_, String>("world")?, "world_at": r.get::<_, Option<f64>>("world_at")?,
        "left_out": r.get::<_, i64>("left_out")?, "shared_with": r.get::<_, i64>("shared_with")?,
        "end_world": r.get::<_, String>("end_world")?, "end_world_at": r.get::<_, Option<f64>>("end_world_at")?,
        "config": serde_json::from_str::<Value>(&r.get::<_, String>("config")?).unwrap_or(Value::Null), "note": r.get::<_, String>("note")?,
        "restorable": restorable, "why_not": if restorable { Value::Null } else { json!(r.get::<_, String>("why_not")?) },
    }))
}

fn load(c: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    c.query_row(&format!("SELECT *, {RESTORABLE} AS restorable, {WHY_NOT} AS why_not FROM turn_captures WHERE id=?1"), [id], row).optional()
}

async fn list(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<Q>) -> Response {
    let worker = match reader(&headers) {
        Ok(own) => own.or(q.worker),
        Err(r) => return *r,
    };
    read(&state, |c| {
        let mut st = c.prepare(&format!("SELECT *, {RESTORABLE} AS restorable, {WHY_NOT} AS why_not FROM turn_captures WHERE (?1 IS NULL OR worker=?1) ORDER BY started_at DESC LIMIT ?2"))?;
        let turns: Vec<Value> = st.query_map(params![worker, q.limit.unwrap_or(30).clamp(1, 1000)], row)?.collect::<Result<_, _>>()?;
        Ok(json!({"measured": true, "n_considered": turns.len(), "turns": turns}))
    })
}

// ── Opening one ──────────────────────────────────────────────────────────────

/// Whether a transcript record is the model answering. The conversation a turn
/// started from is everything before the first of these after its start.
fn is_reply(r: &Value) -> bool {
    match r["type"].as_str() {
        Some("assistant" | "api-request") => true,
        Some("response_item") => {
            let p = &r["payload"];
            matches!(p["type"].as_str(), Some("reasoning" | "function_call" | "custom_tool_call" | "local_shell_call"))
                || p["type"] == "message" && p["role"] == "assistant"
        }
        _ => false,
    }
}

fn cut(lines: impl Iterator<Item = std::io::Result<String>>, at: f64, mut keep: impl FnMut(&str) -> std::io::Result<()>) -> std::io::Result<(usize, bool)> {
    let mut n = 0;
    for l in lines {
        let l = l?;
        if let Ok(r) = serde_json::from_str::<Value>(&l) {
            let ts = r["timestamp"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp_millis() as f64 / 1000.0);
            if is_reply(&r) && ts.is_some_and(|t| t >= at) {
                return Ok((n, true));
            }
        }
        keep(&l)?;
        n += 1;
    }
    Ok((n, false))
}

/// The transcript of a conversation: the live file, else its archived copy.
fn transcript(c: &Connection, worker: &str, conv: &str) -> Option<PathBuf> {
    if conv.len() < 8 || !conv.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    if let Some(p) = sv::session_jsonl_path(worker).filter(|p| p.file_stem().is_some_and(|s| s == conv)) {
        return Some(p);
    }
    let (src, arch): (String, String) = c
        .query_row("SELECT source_path, archive_path FROM trace_archive WHERE kind='session' AND (conv_id=?1 OR provider='codex' AND conv_id LIKE '%'||?1) LIMIT 1",
            [conv], |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
    if Path::new(&src).is_file() {
        return Some(src.into());
    }
    if Path::new(&arch).is_file() {
        return Some(arch.into());
    }
    None
}

/// A conversation not archived yet (the archive waits for two quiet hours):
/// look where the providers write.
fn live_transcript(conv: &str) -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var("HOME").ok()?);
    let claude = std::fs::read_dir(home.join(".claude/projects")).into_iter().flatten().flatten()
        .map(|d| d.path().join(format!("{conv}.jsonl"))).find(|p| p.is_file());
    claude.or_else(|| {
        let mut stack = vec![home.join(".codex/sessions")];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(&format!("{conv}.jsonl"))) {
                    return Some(p);
                }
            }
        }
        None
    })
}

fn write_conversation(from: &Path, at: f64, to: &Path) -> std::io::Result<Value> {
    use std::io::{BufRead, Write};
    let f = std::fs::File::open(from)?;
    let read: Box<dyn std::io::Read> = if from.extension().is_some_and(|x| x == "gz") { Box::new(flate2::read::GzDecoder::new(f)) } else { Box::new(f) };
    let mut out = std::io::BufWriter::new(std::fs::File::create(to)?);
    let (n, found) = cut(std::io::BufReader::new(read).lines(), at, |l| writeln!(out, "{l}"))?;
    out.flush()?;
    Ok(json!({"from": from, "records": n, "ends_before_the_reply": found}))
}

fn drop_old_worlds(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a.as_secs() > OPENED_KEEP_S);
        if old && std::fs::remove_dir_all(e.path()).is_ok() {
            tracing::info!(path = %e.path().display(), verdict = "replay_world_expired", measured = true, n_considered = 1, "a rebuilt world was a week old and was removed");
        }
    }
}

/// `POST /api/replay/turns/{id}/open`: rebuild a turn's start in a new folder:
/// `workspace/`, `conversation.jsonl` (up to and including the message) and
/// `turn.json`. Nothing is started, and nothing outside the folder changes.
async fn open(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>) -> Response {
    let who = match reader(&headers) {
        Ok(w) => w,
        Err(r) => return *r,
    };
    let found = state.store.read().ok().and_then(|c| {
        let t = load(&c, &id).ok().flatten()?;
        let p = transcript(&c, t["worker"].as_str()?, t["conversation"].as_str()?);
        Some((t, p))
    });
    let Some((turn, path)) = found.filter(|(t, _)| who.as_deref().is_none_or(|w| t["worker"] == w)) else {
        return bad(StatusCode::NOT_FOUND, "no_such_turn", format!("no turn {id} that you may open"));
    };
    let world = turn["world"].as_str().unwrap_or("").to_string();
    if world.is_empty() {
        return bad(StatusCode::CONFLICT, "no_files", format!("this turn's files were not kept: {}", turn["world_state"].as_str().unwrap_or("")));
    }
    let (at, t2) = (turn["started_at"].as_f64().unwrap_or(0.0), turn.clone());
    let made = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let store = ReplayStore::at_home();
        let worlds = store.dir.join("opened");
        drop_old_worlds(&worlds);
        let dir = worlds.join(format!("{}-{}", t2["id"].as_str().unwrap_or("turn"), &ulid::Ulid::new().to_string()[20..]));
        std::fs::create_dir_all(&dir)?;
        let build = || -> anyhow::Result<Value> {
            let files = store.materialize(&world, &dir.join("workspace"))?;
            let path = path.or_else(|| live_transcript(t2["conversation"].as_str().filter(|c| c.len() >= 8)?));
            let conversation = match path {
                Some(p) => write_conversation(&p, at, &dir.join("conversation.jsonl"))?,
                None => json!({"missing": "no transcript was found for this conversation"}),
            };
            let out = json!({"dir": dir, "turn": t2, "files": files, "conversation": conversation,
                "not_restored": ["ignored files such as installed packages", "running programs", "the state of outside services", "credentials"]});
            std::fs::write(dir.join("turn.json"), serde_json::to_vec_pretty(&out)?)?;
            Ok(out)
        };
        build().inspect_err(|_| {
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(error = %e, path = %dir.display(), verdict = "replay_partial_copy_left", "a partly built copy could not be removed");
                }
            }
        })
    }).await;
    match made.map_err(anyhow::Error::from).and_then(|r| r) {
        Ok(mut v) => {
            tracing::info!(turn = %id, by = who.as_deref().unwrap_or("owner"), verdict = "replay_opened", measured = true, n_considered = 1, "a turn's start was rebuilt");
            v["ok"] = json!(true);
            Json(v).into_response()
        }
        Err(e) => {
            tracing::warn!(turn = %id, error = %e, verdict = "replay_open_failed", measured = true, n_considered = 1, "a turn's start could not be rebuilt");
            bad(StatusCode::INTERNAL_SERVER_ERROR, "open_failed", e.to_string())
        }
    }
}

// ── Forgetting ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct Forget {
    turn: Option<String>,
    worker: Option<String>,
}

/// `POST /api/replay/forget {turn}` or `{worker}`: the owner deletes the
/// records and every file nothing else needs, opened copies included. The
/// conversation is the provider's and the trace archive's; it stays.
async fn forget(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Forget>) -> Response {
    if !matches!(super::human_proof::proven(&headers), Some(super::human_proof::Proven::Owner)) {
        return bad(StatusCode::FORBIDDEN, "owner_only", "only the owner deletes captured turns");
    }
    let (turn, worker) = (b.turn.unwrap_or_default(), b.worker.unwrap_or_default());
    if turn.is_empty() == worker.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "name_one", "name one turn or one worker");
    }
    let _alone = GATE.write().await;
    let r = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let ids: Vec<String> = {
            let c = state.store.read()?;
            let mut st = c.prepare("SELECT id FROM turn_captures WHERE id=?1 OR (?2<>'' AND worker=?2)")?;
            let v = st.query_map(params![turn, worker], |r| r.get(0))?.collect::<Result<_, _>>()?;
            v
        };
        let store = ReplayStore::at_home();
        // Opened copies first: if this stops half way, the rows still name
        // what is left, and asking again finishes the job.
        for e in std::fs::read_dir(store.dir.join("opened")).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if ids.iter().any(|i| n.starts_with(i.as_str())) {
                std::fs::remove_dir_all(e.path())?;
            }
        }
        state.store.write(move |c| {
            c.execute("DELETE FROM turn_captures WHERE id=?1 OR (?2<>'' AND worker=?2)", params![turn, worker])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })?;
        let keep: HashSet<String> = {
            let c = state.store.read()?;
            let mut st = c.prepare("SELECT world FROM turn_captures WHERE world<>'' UNION SELECT end_world FROM turn_captures WHERE end_world<>''")?;
            let v = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            v
        };
        let (files, bytes) = store.sweep(&keep)?;
        EPOCH.fetch_add(1, Ordering::SeqCst);
        tracing::warn!(turns = ids.len(), files, bytes, verdict = "replay_forgotten", measured = true, n_considered = ids.len(), "the owner deleted captured turns");
        Ok(json!({"ok": true, "turns": ids.len(), "files": files, "bytes": bytes, "measured": true, "n_considered": ids.len(),
            "still_kept": "the conversation itself, in the provider's own files and the trace archive"}))
    }).await;
    match r.map_err(anyhow::Error::from).and_then(|r| r) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, "forget_failed", e.to_string()),
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/replay", get(status))
        .route("/api/replay/turns", get(list))
        .route("/api/replay/turns/{id}/open", post(open))
        .route("/api/replay/forget", post(forget))
}

mod counters {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    static C: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
    pub fn bump(key: &str) {
        *C.lock().unwrap_or_else(|e| e.into_inner()).entry(key.to_string()).or_default() += 1;
    }
    pub fn snapshot() -> BTreeMap<String, u64> {
        C.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[cfg(test)]
#[path = "turn_capture_tests.rs"]
mod tests;
