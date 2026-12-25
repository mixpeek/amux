//! Background operations: the one way amux runs, retries and shows work that
//! outlives the request that asked for it (docs/design/background-operations.md).
//!
//! Before this each feature kept its own: an app install lived in two in-memory
//! maps and was forgotten by a restart, a model download ended when its tab
//! closed, and a box being created was killed by a page reload. None of them
//! retried, and each had its own poller or none.
//!
//! - [`start`] runs a kind from [`KINDS`]: a durable row, bounded retries with
//!   backoff, a time limit, cancel, and recovery after a restart.
//! - [`report`] is for a subsystem that already has a durable job of its own
//!   (a notebook run, a folder move): it says where the job is, and the same
//!   row, room and panel show it.
//! - Every change goes to the `ops:all` room (api/rt.rs), so each open page and
//!   device sees it at once. `GET /api/ops` is the state a page joins with.
//!
//! A kind retries by itself only when running it twice is harmless. One that
//! spends money or cannot tell whether it happened has `attempts: 1` and
//! `Restart::Fail`: it stops, says so, and a person decides.
//!
//! `scripts/async-audit.mjs --check` refuses a new detached task in the API that
//! neither comes through here nor says why it does not.

use super::{AppState, rt};
use crate::db::{interactions, SharedStore, WriteOutcome};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const ROOM: &str = "ops:all";

/// Why an attempt ended without a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fail {
    /// Worth trying again by itself: a network error, a busy service.
    Retry(String),
    /// The same attempt would fail the same way.
    Final(String),
}

/// What happens to an operation a restart cut off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    /// Run it again; it counts as an attempt.
    Rerun,
    /// Its subsystem resumes the job itself and reports again.
    Reported,
    /// It ends as failed, saying the server restarted.
    Fail,
}

pub type Work = Pin<Box<dyn Future<Output = Result<Value, Fail>> + Send>>;

pub struct Kind {
    pub id: &'static str,
    /// Tries in all, the first one included.
    pub attempts: i64,
    pub limit: Duration,
    pub restart: Restart,
    /// What runs it. None: only its subsystem can, so the panel offers no Retry.
    pub run: Option<fn(Ctx) -> Work>,
    /// Said with the error when it is not simply safe to press Retry.
    pub caution: &'static str,
}

const fn reported(id: &'static str, restart: Restart) -> Kind {
    Kind { id, attempts: 1, limit: Duration::from_secs(0), restart, run: None, caution: "" }
}

pub static KINDS: &[Kind] = &[
    Kind { id: "tool.install", attempts: 3, limit: Duration::from_secs(45 * 60), restart: Restart::Rerun,
        run: Some(super::tools::run_install), caution: "" },
    Kind { id: "model.pull", attempts: 5, limit: Duration::from_secs(6 * 3600), restart: Restart::Rerun,
        run: Some(super::models::run_pull), caution: "" },
    Kind { id: "model.install", attempts: 3, limit: Duration::from_secs(30 * 60), restart: Restart::Rerun,
        run: Some(super::models::run_install), caution: "" },
    // A box costs money and half of one may exist: never made twice by itself.
    Kind { id: "box.up", attempts: 1, limit: Duration::from_secs(300), restart: Restart::Fail,
        run: Some(super::boxes::run_up), caution: "Check the Boxes list before you retry: it may have started." },
    // Ending a box that has ended is harmless, and one left running costs money.
    Kind { id: "box.down", attempts: 4, limit: Duration::from_secs(300), restart: Restart::Rerun,
        run: Some(super::boxes::run_down), caution: "The box may still be running." },
    // boot resumes these from the worker's own meta (resume_interrupted_starts).
    Kind { id: "worker.start", attempts: 1, limit: Duration::from_secs(600), restart: Restart::Reported,
        run: Some(super::session_verbs::run_start_op), caution: "" },
    reported("worker.stop", Restart::Fail),
    reported("notebook.run", Restart::Reported),
    reported("storage.scan", Restart::Fail),
    reported("storage.move", Restart::Reported),
    reported("media.prepare", Restart::Fail),
    reported("notetaker.call", Restart::Fail),
    reported("social.publish", Restart::Reported),
    reported("outbound.send", Restart::Reported),
    #[cfg(test)]
    Kind { id: "test.op", attempts: 3, limit: Duration::from_secs(30), restart: Restart::Rerun, run: Some(tests::run_test), caution: "" },
];

pub fn kind(id: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.id == id)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/ops", get(list))
        .route("/api/ops/{id}", get(one))
        .route("/api/ops/{id}/{action}", post(act))
        .route("/api/debug/ops", get(debug))
}

// ── The row ─────────────────────────────────────────────────────────────────

const COLS: &str = "id,kind,key,title,open,phase,note,done,total,attempt,max_attempts,next_attempt_at,error,result,actor,interaction_id,created_at,updated_at,finished_at";

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn row_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let kind_id: String = r.get(1)?;
    let phase: String = r.get(5)?;
    let finished: Option<i64> = r.get(18)?;
    let k = kind(&kind_id);
    let ended_badly = matches!(phase.as_str(), "failed" | "cancelled");
    Ok(json!({
        "id": r.get::<_, String>(0)?, "kind": kind_id, "key": r.get::<_, String>(2)?,
        "title": r.get::<_, String>(3)?, "open": r.get::<_, String>(4)?, "phase": phase,
        "note": r.get::<_, String>(6)?, "done": r.get::<_, Option<i64>>(7)?, "total": r.get::<_, Option<i64>>(8)?,
        "attempt": r.get::<_, i64>(9)?, "max_attempts": r.get::<_, i64>(10)?,
        "next_attempt_at": r.get::<_, Option<i64>>(11)?, "error": r.get::<_, Option<String>>(12)?,
        "result": r.get::<_, Option<String>>(13)?.and_then(|t| serde_json::from_str::<Value>(&t).ok()),
        "actor": r.get::<_, String>(14)?, "interaction_id": r.get::<_, Option<String>>(15)?,
        "created_at": r.get::<_, i64>(16)?, "updated_at": r.get::<_, i64>(17)?, "finished_at": finished,
        "can_retry": ended_badly && k.is_some_and(|k| k.run.is_some()),
        "can_cancel": finished.is_none() && k.is_some_and(|k| k.run.is_some() && k.restart != Restart::Reported),
        "caution": if ended_badly { k.map(|k| k.caution).unwrap_or("") } else { "" },
    }))
}

fn read(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    conn.query_row(&format!("SELECT {COLS} FROM _amux_ops WHERE id=?1"), [id], row_json).optional()
}

fn live(conn: &rusqlite::Connection, kind: &str, key: &str) -> rusqlite::Result<Option<Value>> {
    conn.query_row(&format!("SELECT {COLS} FROM _amux_ops WHERE kind=?1 AND key=?2 AND finished_at IS NULL"), [kind, key], row_json).optional()
}

/// The newest operation of `kind` per key, for a view that shows it in place.
pub fn latest(conn: &rusqlite::Connection, kind: &str) -> rusqlite::Result<HashMap<String, Value>> {
    let mut st = conn.prepare(&format!("SELECT {COLS} FROM _amux_ops WHERE kind=?1 ORDER BY created_at, id"))?;
    let rows = st.query_map([kind], row_json)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().map(|v| (v["key"].as_str().unwrap_or("").to_string(), v)).collect())
}

pub fn is_live(op: &Value) -> bool {
    op["finished_at"].is_null()
}

/// Everyone who has amux open sees the row as it is now.
fn publish(op: &Value) {
    let id = op["id"].as_str().unwrap_or("");
    rt::server_state(ROOM, &format!("op:{id}"), op.clone());
}

/// The press that started it learns how it ended, so its receipt does not stay
/// "running" and then read "Outcome unknown".
fn settle_receipt(conn: &rusqlite::Connection, op: &Value) -> rusqlite::Result<()> {
    let (Some(id), Some(phase)) = (op["interaction_id"].as_str(), op["phase"].as_str()) else { return Ok(()) };
    if is_live(op) {
        return Ok(());
    }
    let phase = if phase == "cancelled" { "refused" } else { phase };
    conn.execute("UPDATE _amux_interactions SET phase=?2, updated_at=?3 WHERE id=?1", params![id, phase, now_ms()])?;
    Ok(())
}

/// Write to one row on the writer thread, then publish what it became. `f`
/// returns how many rows it changed; none means the row moved on without it.
async fn change<F>(store: &SharedStore, id: &str, f: F) -> anyhow::Result<Option<Value>>
where
    F: FnOnce(&rusqlite::Connection, &str) -> rusqlite::Result<usize> + Send + 'static,
{
    let out: Arc<Mutex<Option<Value>>> = Arc::default();
    let (slot, id) = (out.clone(), id.to_string());
    store.write_async(move |conn| {
        if f(conn, &id)? > 0 {
            if let Some(op) = read(conn, &id)? {
                settle_receipt(conn, &op)?;
                *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(op);
            }
        }
        Ok(WriteOutcome { applied: false, events: vec![] })
    }).await?;
    let op = out.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(op) = &op {
        publish(op);
    }
    Ok(op)
}

// ── Running one ─────────────────────────────────────────────────────────────

/// What a running attempt knows and how it says where it is.
#[derive(Clone)]
pub struct Ctx {
    pub state: AppState,
    pub id: String,
    pub key: String,
    pub params: Value,
    pub attempt: i64,
    said: Arc<Mutex<Option<Instant>>>,
}

impl Ctx {
    /// How far it is. Call as often as is convenient: a row is written and sent
    /// at most once a second, and a lost one is replaced by the next.
    pub async fn progress(&self, done: Option<i64>, total: Option<i64>, note: &str) {
        {
            let mut said = self.said.lock().unwrap_or_else(|p| p.into_inner());
            if said.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                return;
            }
            *said = Some(Instant::now());
        }
        let note = clip(note, 200);
        let r = change(&self.state.store, &self.id, move |c, id| c.execute(
            "UPDATE _amux_ops SET done=?2, total=?3, note=?4, updated_at=?5 WHERE id=?1 AND phase='running'",
            params![id, done, total, note, now_ms()])).await;
        if let Err(e) = r {
            tracing::warn!(op = %self.id, error = %e, measured = true, n_considered = 1, verdict = "op_progress_unwritten",
                "a background operation's progress could not be saved; it goes on");
        }
    }
}

fn clip(s: &str, n: usize) -> String {
    s.trim().chars().take(n).collect()
}

pub struct Spec<'a> {
    pub kind: &'static str,
    pub key: &'a str,
    pub title: String,
    pub open: &'a str,
    pub params: Value,
}

/// Start an operation, or join the one already running for the same key.
/// Returns its row and whether it was joined.
pub async fn start(state: &AppState, spec: Spec<'_>) -> anyhow::Result<(Value, bool)> {
    let k = kind(spec.kind).ok_or_else(|| anyhow::anyhow!("no background operation kind {}", spec.kind))?;
    anyhow::ensure!(k.run.is_some(), "{} is reported by its own job and cannot be started here", k.id);
    let id = ulid::Ulid::new().to_string();
    let (key, title, open) = (spec.key.to_string(), clip(&spec.title, 200), spec.open.to_string());
    let (params_text, actor, press) = (spec.params.to_string(), who(), interactions::current_id());
    let out: Arc<Mutex<Option<(Value, bool)>>> = Arc::default();
    let slot = out.clone();
    state.store.write_async(move |conn| {
        let found = live(conn, k.id, &key)?;
        let joined = found.is_some();
        let op = match found {
            Some(op) => op,
            None => {
                conn.execute("INSERT INTO _amux_ops (id,kind,key,title,open,params,phase,max_attempts,actor,interaction_id,created_at,updated_at)
                    VALUES (?1,?2,?3,?4,?5,?6,'queued',?7,?8,?9,?10,?10)",
                    params![id, k.id, key, title, open, params_text, k.attempts, actor, press, now_ms()])?;
                read(conn, &id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?
            }
        };
        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some((op, joined));
        Ok(WriteOutcome { applied: false, events: vec![] })
    }).await?;
    let (op, joined) = out.lock().unwrap_or_else(|p| p.into_inner()).take().ok_or_else(|| anyhow::anyhow!("the operation was not recorded"))?;
    if !joined {
        publish(&op);
        launch(state, op["id"].as_str().unwrap_or(""));
    }
    Ok((op, joined))
}

/// The 202 every route that starts one answers with.
pub fn accepted(op: &Value, joined: bool) -> Response {
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "phase": "running", "joined": joined, "op": op}))).into_response()
}

/// [`start`], answered.
pub async fn start_response(state: &AppState, spec: Spec<'_>) -> Response {
    match start(state, spec).await {
        Ok((op, joined)) => accepted(&op, joined),
        Err(e) => {
            tracing::warn!(error = %e, measured = true, n_considered = 1, verdict = "op_not_started", "a background operation could not be recorded, so it was not started");
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "error": format!("not started: {e}")}))).into_response()
        }
    }
}

fn who() -> String {
    interactions::current_actor().unwrap_or_else(|| super::attribution::origin()["by"].as_str().unwrap_or("anonymous").to_string())
}

/// Operations running in this process, and how to stop each.
static RUNNING: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Notify>>>> = LazyLock::new(Default::default);

fn running() -> std::sync::MutexGuard<'static, HashMap<String, Arc<tokio::sync::Notify>>> {
    RUNNING.lock().unwrap_or_else(|p| p.into_inner())
}

fn launch(state: &AppState, id: &str) {
    let stop = Arc::new(tokio::sync::Notify::new());
    if running().insert(id.to_string(), stop.clone()).is_some() {
        tracing::warn!(op = %id, measured = true, n_considered = 1, verdict = "op_launched_twice", "a background operation was launched while it was running");
    }
    let (state, id) = (state.clone(), id.to_string());
    interactions::spawn(async move {
        if let Err(e) = drive(&state, &id, &stop).await {
            // The database would not take the outcome: recovery reads the row at the next boot.
            tracing::error!(op = %id, error = %e, measured = true, n_considered = 1, verdict = "op_outcome_unwritten",
                "a background operation ended and its outcome could not be saved");
        }
        running().remove(&id);
    });
}

/// 5 s, 20 s, 80 s, then 5 minutes, each up to a fifth longer so that failures
/// which started together do not return together.
pub fn backoff(attempt: i64, spread: f64) -> Duration {
    let base = (5.0 * 4f64.powi((attempt - 1).clamp(0, 8) as i32)).min(300.0);
    Duration::from_secs_f64(base * (1.0 + 0.2 * spread.clamp(0.0, 1.0)))
}

async fn drive(state: &AppState, id: &str, stop: &tokio::sync::Notify) -> anyhow::Result<()> {
    use futures::FutureExt;
    let store = &state.store;
    loop {
        let Some(op) = change(store, id, |c, id| c.execute(
            "UPDATE _amux_ops SET phase='running', attempt=attempt+1, next_attempt_at=NULL, note='', done=NULL, total=NULL, updated_at=?2
             WHERE id=?1 AND finished_at IS NULL", params![id, now_ms()])).await? else { return Ok(()) };
        let (kind_id, key) = (op["kind"].as_str().unwrap_or("").to_string(), op["key"].as_str().unwrap_or("").to_string());
        let (attempt, max) = (op["attempt"].as_i64().unwrap_or(1), op["max_attempts"].as_i64().unwrap_or(1));
        let oid = id.to_string();
        let text: String = store.read_async(move |c| Ok(c.query_row("SELECT params FROM _amux_ops WHERE id=?1", [&oid], |r| r.get(0))?)).await?;
        let Some((k, run)) = kind(&kind_id).and_then(|k| Some((k, k.run?))) else { anyhow::bail!("nothing runs {kind_id}") };
        let started = Instant::now();
        let ctx = Ctx { state: state.clone(), id: id.to_string(), key: key.clone(), attempt, said: Arc::default(),
            params: serde_json::from_str(&text).unwrap_or(Value::Null) };
        // Dropping the attempt's future ends it: its child processes are kill_on_drop.
        let ended = tokio::select! {
            r = tokio::time::timeout(k.limit, std::panic::AssertUnwindSafe(async move { run(ctx).await }).catch_unwind()) => Some(match r {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(Fail::Final("amux hit a bug running this; it is in the server log".into())),
                Err(_) => Err(Fail::Retry(format!("stopped after {} minutes", k.limit.as_secs().div_ceil(60)))),
            }),
            _ = stop.notified() => None,
        };
        let took_ms = started.elapsed().as_millis() as u64;
        let (phase, error, result) = match ended {
            None => ("cancelled", None, None),
            Some(Ok(v)) => ("applied", None, Some(v.to_string())),
            Some(Err(Fail::Retry(why))) if attempt < max => {
                let wait = backoff(attempt, f64::from(chrono::Utc::now().timestamp_subsec_micros() % 1000) / 1000.0);
                #[cfg(test)]
                let wait = wait / 500;
                let why = clip(&why, 500);
                tracing::warn!(op = %id, kind = %kind_id, key = %key, attempt, max, wait_ms = wait.as_millis() as u64, error = %why,
                    measured = true, n_considered = 1, verdict = "op_retrying", "a background operation failed and will be tried again");
                let at = now_ms() + wait.as_millis() as i64;
                change(store, id, move |c, id| c.execute(
                    "UPDATE _amux_ops SET phase='waiting', error=?2, next_attempt_at=?3, updated_at=?4 WHERE id=?1 AND finished_at IS NULL",
                    params![id, why, at, now_ms()])).await?;
                tokio::select! {
                    _ = tokio::time::sleep(wait) => continue,
                    _ = stop.notified() => ("cancelled", None, None),
                }
            }
            Some(Err(Fail::Retry(why) | Fail::Final(why))) => ("failed", Some(clip(&why, 500)), None),
        };
        match &error {
            Some(why) => tracing::warn!(op = %id, kind = %kind_id, key = %key, attempt, took_ms, error = %why, measured = true, n_considered = 1,
                verdict = "op_failed", "a background operation failed"),
            None => tracing::info!(op = %id, kind = %kind_id, key = %key, attempt, took_ms, phase, measured = true, n_considered = 1,
                verdict = "op_ended", "a background operation ended"),
        }
        change(store, id, move |c, id| c.execute(
            "UPDATE _amux_ops SET phase=?2, error=?3, result=?4, note='', next_attempt_at=NULL, updated_at=?5, finished_at=?5 WHERE id=?1 AND finished_at IS NULL",
            params![id, phase, error, result, now_ms()])).await?;
        return Ok(());
    }
}

// ── Reported by a job of its own ────────────────────────────────────────────

pub enum Now<'a> {
    Running { done: Option<i64>, total: Option<i64>, note: &'a str },
    Done(&'a str),
    Failed(&'a str),
    Cancelled,
}

/// Say where a job amux runs elsewhere is. Opens a row the first time, and ends
/// it on Done, Failed or Cancelled. Never fails the job: a write that does not
/// land is logged. Blocks on the writer, so async code uses [`report_soon`].
pub fn report(store: &SharedStore, kind_id: &'static str, key: &str, title: &str, open: &str, now: Now<'_>) {
    let Some(k) = kind(kind_id) else {
        tracing::error!(kind = kind_id, measured = true, n_considered = 1, verdict = "op_kind_unknown", "a job reported a kind that ops::KINDS does not list");
        return;
    };
    let (phase, note, done, total, error) = match now {
        Now::Running { done, total, note } => ("running", clip(note, 200), done, total, None),
        Now::Done(note) => ("applied", clip(note, 200), None, None, None),
        Now::Failed(why) => ("failed", String::new(), None, None, Some(clip(why, 500))),
        Now::Cancelled => ("cancelled", String::new(), None, None, None),
    };
    let (key, title, open, actor, press) = (key.to_string(), clip(title, 200), open.to_string(), who(), interactions::current_id());
    let id = ulid::Ulid::new().to_string();
    let out: Arc<Mutex<Option<Value>>> = Arc::default();
    let slot = out.clone();
    let wrote = store.write(move |conn| {
        let at = now_ms();
        let id = match live(conn, k.id, &key)? {
            Some(op) => op["id"].as_str().unwrap_or("").to_string(),
            None => {
                conn.execute("INSERT INTO _amux_ops (id,kind,key,title,open,phase,attempt,actor,interaction_id,created_at,updated_at)
                    VALUES (?1,?2,?3,?4,?5,'running',1,?6,?7,?8,?8)", params![id, k.id, key, title, open, actor, press, at])?;
                id
            }
        };
        let ended = (phase != "running").then_some(at);
        conn.execute("UPDATE _amux_ops SET phase=?2, note=?3, done=?4, total=?5, error=?6, updated_at=?7, finished_at=?8 WHERE id=?1",
            params![id, phase, note, done, total, error, at, ended])?;
        if let Some(op) = read(conn, &id)? {
            settle_receipt(conn, &op)?;
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(op);
        }
        Ok(WriteOutcome { applied: false, events: vec![] })
    });
    if let Err(e) = wrote {
        tracing::warn!(kind = kind_id, error = %e, measured = true, n_considered = 1, verdict = "op_report_unwritten",
            "a job's progress could not be recorded; the job goes on");
    }
    let op = out.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(op) = op {
        publish(&op);
    }
}

/// [`report`] from async code.
pub async fn report_soon(store: &SharedStore, kind_id: &'static str, key: &str, title: &str, open: &str, now: Now<'_>) {
    let store = store.clone();
    let (key, title, open) = (key.to_string(), title.to_string(), open.to_string());
    type Said = (u8, Option<i64>, Option<i64>, String);
    let (tag, done, total, text): Said = match now {
        Now::Running { done, total, note } => (0, done, total, note.into()),
        Now::Done(n) => (1, None, None, n.into()),
        Now::Failed(w) => (2, None, None, w.into()),
        Now::Cancelled => (3, None, None, String::new()),
    };
    let r = interactions::spawn_blocking(move || {
        let now = match tag {
            0 => Now::Running { done, total, note: &text },
            1 => Now::Done(&text),
            2 => Now::Failed(&text),
            _ => Now::Cancelled,
        };
        report(&store, kind_id, &key, &title, &open, now);
    }).await;
    if let Err(e) = r {
        tracing::warn!(kind = kind_id, error = %e, measured = true, n_considered = 1, verdict = "op_report_unwritten", "a job's progress could not be recorded");
    }
}

// ── After a restart ─────────────────────────────────────────────────────────

const CUT_OFF: &str = "The server restarted while this was running.";
/// Finished rows kept: a day of successes, two weeks of failures.
const KEEP_OK_MS: i64 = 24 * 3600 * 1000;
const KEEP_BAD_MS: i64 = 14 * 24 * 3600 * 1000;

/// At boot, before anything new starts: rows with no end belong to the last
/// process. Each does what its kind says. Returns (run again, ended).
pub async fn recover(state: &AppState) -> anyhow::Result<(usize, usize)> {
    let again: Arc<Mutex<Vec<String>>> = Arc::default();
    let ended: Arc<Mutex<usize>> = Arc::default();
    let (a, n) = (again.clone(), ended.clone());
    // Requests may already be arriving: only what the last process left.
    let booted = now_ms() - state.started.elapsed().as_millis() as i64;
    state.store.write_async(move |conn| {
        let at = now_ms();
        let rows: Vec<(String, String, i64, i64)> = conn.prepare("SELECT id,kind,attempt,max_attempts FROM _amux_ops WHERE finished_at IS NULL AND created_at < ?1")?
            .query_map([booted], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
        for (id, kind_id, attempt, max) in rows {
            let how = kind(&kind_id).map_or(Restart::Fail, |k| k.restart);
            // A deploy restarts the server on every land, so being cut off is not a
            // failure of the work: it earns one more try, ten at most in case the
            // work is what brings the server down.
            let budget = max + 1;
            if how == Restart::Rerun && budget <= kind(&kind_id).map_or(0, |k| k.attempts) + 10 {
                if attempt > 0 {
                    conn.execute("UPDATE _amux_ops SET max_attempts=?2 WHERE id=?1", params![id, budget])?;
                }
                a.lock().unwrap_or_else(|p| p.into_inner()).push(id);
                continue;
            }
            // Its subsystem opens a new row when it resumes; this one is over, not failed.
            let (phase, error) = if how == Restart::Reported { ("cancelled", None) } else { ("failed", Some(CUT_OFF)) };
            conn.execute("UPDATE _amux_ops SET phase=?2, error=?3, note='', next_attempt_at=NULL, updated_at=?4, finished_at=?4 WHERE id=?1",
                params![id, phase, error, at])?;
            if let Some(op) = read(conn, &id)? {
                settle_receipt(conn, &op)?;
            }
            *n.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        }
        conn.execute("DELETE FROM _amux_ops WHERE finished_at < CASE WHEN phase='applied' THEN ?1 ELSE ?2 END", params![at - KEEP_OK_MS, at - KEEP_BAD_MS])?;
        Ok(WriteOutcome { applied: false, events: vec![] })
    }).await?;
    let again = std::mem::take(&mut *again.lock().unwrap_or_else(|p| p.into_inner()));
    let ended = *ended.lock().unwrap_or_else(|p| p.into_inner());
    for id in &again {
        launch(state, id);
    }
    tracing::info!(resumed = again.len(), ended, measured = true, n_considered = again.len() + ended, verdict = "ops_recovered",
        "background operations the last server left unfinished");
    Ok((again.len(), ended))
}

// ── Routes ──────────────────────────────────────────────────────────────────

fn refuse(code: StatusCode, why: &str) -> Response {
    (code, Json(json!({"ok": false, "error": why}))).into_response()
}

/// Whether this caller sees everyone's operations or only their own.
fn sees_all(headers: &HeaderMap) -> bool {
    super::org::local_member_scope(headers).is_none_or(|s| s.is_global())
}

#[derive(serde::Deserialize)]
struct ListQ {
    limit: Option<i64>,
}

/// Every operation still going, then the newest finished ones.
async fn list(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<ListQ>) -> Response {
    let mine = (!sees_all(&headers)).then(who);
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let r = state.store.read_async(move |c| {
        let mut st = c.prepare(&format!("SELECT {COLS} FROM _amux_ops WHERE ?1 IS NULL OR actor=?1 ORDER BY finished_at IS NOT NULL, updated_at DESC LIMIT ?2"))?;
        let rows = st.query_map(params![mine, limit], row_json)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }).await;
    match r {
        Ok(ops) => Json(json!({"measured": true, "n_considered": ops.len(), "ops": ops})).into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"measured": false, "n_considered": 0, "ops": [], "why_unmeasured": e.to_string(), "error": e.to_string()}))).into_response(),
    }
}

async fn find(state: &AppState, headers: &HeaderMap, id: &str) -> Result<Value, Box<Response>> {
    let oid = id.to_string();
    let op = state.store.read_async(move |c| Ok(read(&c, &oid)?)).await
        .map_err(|e| Box::new(refuse(StatusCode::SERVICE_UNAVAILABLE, &e.to_string())))?;
    op.filter(|op| sees_all(headers) || op["actor"] == who().as_str())
        .ok_or_else(|| Box::new(refuse(StatusCode::NOT_FOUND, "no such operation")))
}

async fn one(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    match find(&state, &headers, &id).await {
        Ok(op) => Json(json!({"ok": true, "op": op})).into_response(),
        Err(r) => *r,
    }
}

/// `retry` a failed one from its own parameters, or `cancel` one that is going.
/// The owner may do either to any; anyone else, to what they started.
async fn act(State(state): State<AppState>, headers: HeaderMap, Path((id, action)): Path<(String, String)>) -> Response {
    let op = match find(&state, &headers, &id).await {
        Ok(op) => op,
        Err(r) => return *r,
    };
    if !super::standing_approvals::is_owner_request(&headers) && op["actor"] != who().as_str() {
        return refuse(StatusCode::FORBIDDEN, "only the owner or whoever started this can change it");
    }
    match action.as_str() {
        "cancel" => {
            if op["can_cancel"] != true {
                return refuse(StatusCode::CONFLICT, "this one cannot be cancelled here");
            }
            let Some(stop) = running().get(&id).cloned() else {
                return refuse(StatusCode::CONFLICT, "it is not running on this server any more");
            };
            stop.notify_one();
            Json(json!({"ok": true, "applied": true})).into_response()
        }
        "retry" => {
            if op["can_retry"] != true {
                return refuse(StatusCode::CONFLICT, "this one cannot be retried here");
            }
            if running().contains_key(&id) {
                return refuse(StatusCode::CONFLICT, "it is still ending; try again in a moment");
            }
            // A UNIQUE refusal means a newer operation is doing the same thing.
            let press = interactions::current_id();
            let tries = op["kind"].as_str().and_then(kind).map_or(1, |k| k.attempts);
            let again = change(&state.store, &id, move |c, id| c.execute(
                "UPDATE OR IGNORE _amux_ops SET phase='queued', attempt=0, max_attempts=?4, error=NULL, result=NULL, finished_at=NULL, updated_at=?2, interaction_id=?3
                 WHERE id=?1 AND finished_at IS NOT NULL", params![id, now_ms(), press, tries])).await;
            match again {
                Ok(Some(op)) => {
                    launch(&state, &id);
                    accepted(&op, false)
                }
                Ok(None) => refuse(StatusCode::CONFLICT, "it is already running"),
                Err(e) => refuse(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
            }
        }
        _ => refuse(StatusCode::NOT_FOUND, "retry or cancel"),
    }
}

/// Per kind over what is kept: how many, how many failed, how many needed a retry.
async fn debug(State(state): State<AppState>) -> Response {
    let r = state.store.read_async(|c| {
        let mut st = c.prepare("SELECT kind, COUNT(*), SUM(finished_at IS NULL), SUM(phase='failed'), SUM(attempt>1), MAX(finished_at-created_at) FROM _amux_ops GROUP BY kind ORDER BY kind")?;
        let rows = st.query_map([], |r| Ok(json!({"kind": r.get::<_, String>(0)?, "n": r.get::<_, i64>(1)?, "live": r.get::<_, i64>(2)?,
            "failed": r.get::<_, i64>(3)?, "retried": r.get::<_, i64>(4)?, "longest_ms": r.get::<_, Option<i64>>(5)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }).await;
    match r {
        Ok(kinds) => {
            let n: i64 = kinds.iter().filter_map(|k| k["n"].as_i64()).sum();
            Json(json!({"measured": true, "n_considered": n, "running_here": running().len(), "kinds": kinds})).into_response()
        }
        Err(e) => Json(json!({"measured": false, "n_considered": 0, "why_unmeasured": e.to_string()})).into_response(),
    }
}

#[cfg(test)]
#[path = "ops_tests.rs"]
mod tests;
