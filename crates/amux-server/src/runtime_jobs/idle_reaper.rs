//! Stop workers that have been idle for a while, and, when the host is short
//! of memory, the longest-idle ones first (owner, 2026-12-20).
//!
//! OPT-IN. `AMUX_IDLE_STOP_MIN` defaults to 0, so this job stops nothing until
//! the owner turns it on for a worker, a group or everywhere (Scope tab). The
//! memory arm only reaches workers whose limit is on. The owner's standing rule
//! is that only he stops workers; turning the switch on is how he says so. The
//! owner's own "stop idle workers" choice on a refused start ([`offer`],
//! `POST /api/idle-workers/stop`) is his act and works with the switch off.
//!
//! An idle Claude worker holds its CLI and MCP servers (median 131 MiB, range
//! 87-403, on 25 idle workers measured 2026-12-20) plus two tmux descriptors,
//! for nothing. Stopping it loses neither: the conversation is on disk and the
//! next start resumes it.
//!
//! IDLE STOP IS NOT PAUSE, STOP OR ARCHIVE. Those three are the owner's word
//! and hold against automation. This one is amux's housekeeping, so it records
//! `session.stopped` with source [`SOURCE`], never `api-stop`: a message, a
//! schedule, board work or Start brings the worker back, and the worker stays
//! in the normal list. It changes no card, schedule or lifecycle flag.
//!
//! NOTHING IS STOPPED ON A GUESS. A candidate needs a measured idle turn
//! boundary (`turn_boundary_status`, the predicate that gates automated
//! delivery) and no [`holds`]. Everything is measured again under the worker's
//! send and lifecycle locks immediately before the stop.
//!
//! MEMORY IS NOT "PERCENT USED" AS TOP REPORTS IT. macOS fills RAM with cache:
//! 8,621 samples on the owner's Mac averaged 96.5% used while the kernel said
//! `normal`. The trigger is `health::mem_unavailable_pct` (what the kernel says
//! it cannot free) or the admission check that refuses new workers.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::api::health::{self, Admission};
use crate::api::sessions_legacy::FleetSignals;
use crate::api::{session_verbs as sv, AppState};
use crate::environment::{resolve, Scope};

/// The `source` of the `session.stopped` event this job writes.
pub const SOURCE: &str = "idle-stop";
/// Workers stopped in one pass, so a bad reading cannot empty the fleet.
const MAX_PER_TICK: usize = 5;
const TICK: Duration = Duration::from_secs(60);
/// Reports and hooks need a moment after a server start before "idle" means
/// anything. It must also come before the system-jobs check calls a job that
/// never ticked stalled: at 180 s the job read "stalled" for 15 s after every
/// restart (live trial, 2026-12-22).
const FIRST_TICK: Duration = Duration::from_secs(120);

fn num(v: Option<String>, default: i64) -> i64 {
    v.and_then(|v| v.trim().parse::<i64>().ok()).filter(|n| *n >= 0).unwrap_or(default)
}

/// Minutes idle before this worker is stopped. 0 (the default): never stopped
/// automatically, by the idle arm or the memory arm.
pub fn idle_stop_min(name: &str) -> i64 {
    num(resolve(Scope::Lane(name), "AMUX_IDLE_STOP_MIN"), 0)
}
/// Percent of memory the kernel cannot free at which idle workers are stopped
/// early. 0 turns the pressure arm off. It only reaches workers whose
/// `AMUX_IDLE_STOP_MIN` is on.
pub fn mem_pct_limit() -> i64 {
    num(crate::environment::process("AMUX_IDLE_STOP_MEM_PCT"), 90)
}
/// Minutes idle before a worker may be stopped early for memory.
pub fn pressure_min() -> i64 {
    num(crate::environment::process("AMUX_IDLE_STOP_PRESSURE_MIN"), 5)
}

/// Why a worker is left running. `code` is the API's, `text` the owner's.
pub fn hold_text(code: &str) -> &'static str {
    match code {
        "orchestrator" => "it is an orchestrator",
        "pinned" => "it is pinned",
        "isolated" => "it is isolated",
        "turned_off" => "idle stop is off for it",
        "not_idle" => "it is working or waiting on someone",
        "background_job" => "a background job is running",
        "task_lease" => "it holds a task lease",
        "queued_message" => "a message is queued for it",
        "browser_open" => "its browser is open",
        "being_viewed" => "it is open on a screen",
        "unsent_text" => "there is unsent text in its terminal",
        "wakeup_scheduled" => "it set itself a wake-up",
        "conversation_not_saved" => "its conversation could not be confirmed on disk",
        "busy_lock" => "a message or lifecycle change is in progress",
        _ => "its state could not be measured",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub name: String,
    pub idle_s: i64,
    pub limit_min: i64,
    pub holds: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Idle,
    Memory,
    /// The owner chose it from a refused start to make room. Recorded like a
    /// memory stop, because that is why it happened.
    Owner,
    /// Restarted out of the old tmux server (`crate::rmux`), which the owner asked for
    /// every worker: isolated, pinned and orchestrator ones too (MSG-166628). What
    /// protects work in hand still holds each of them.
    Move,
}
/// The stop reason of a worker on its way to rmux, kept until it has started there.
pub const MOVING: &str = "moving_to_rmux";
impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::Idle => "idle",
            Why::Memory | Why::Owner => "memory_pressure",
            Why::Move => MOVING,
        }
    }
}

/// May this worker be stopped now, and why? Pure.
pub fn verdict(c: &Candidate, pressure: bool, pressure_min: i64) -> Option<Why> {
    if !c.holds.is_empty() || c.limit_min <= 0 {
        return None;
    }
    if c.idle_s >= c.limit_min * 60 {
        return Some(Why::Idle);
    }
    (pressure && c.idle_s >= pressure_min * 60).then_some(Why::Memory)
}

/// May the owner stop this worker to make room? Every hold counts except the
/// switch being off, which governs automation only. Pure.
pub fn owner_may_stop(c: &Candidate, pressure_min: i64) -> bool {
    c.holds.iter().all(|h| *h == "turned_off") && c.idle_s >= pressure_min * 60
}

/// May this worker be restarted out of tmux? Who it is does not matter, only
/// whether something would be lost. Pure.
pub fn may_move(c: &Candidate, idle_min: i64) -> bool {
    c.holds.iter().all(|h| matches!(*h, "turned_off" | "isolated" | "pinned" | "orchestrator")) && c.idle_s >= idle_min * 60
}

/// What to stop, longest idle first. Pure; the caller re-measures memory after
/// each [`Why::Memory`] stop and quits once a new worker would fit.
pub fn plan(all: &[Candidate], pressure: bool, pressure_min: i64) -> Vec<(Candidate, Why)> {
    let mut out: Vec<_> = all
        .iter()
        .filter_map(|c| verdict(c, pressure, pressure_min).map(|w| (c.clone(), w)))
        .collect();
    out.sort_by(|(a, _), (b, _)| b.idle_s.cmp(&a.idle_s).then(a.name.cmp(&b.name)));
    out
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Memory {
    /// Could anything be read? False never counts as pressure.
    pub measured: bool,
    pub unavailable_pct: Option<f64>,
    pub admission: Admission,
    pub pressure: &'static str,
    pub swap_used_mb: Option<f64>,
}
impl Memory {
    pub fn read() -> Self {
        let m = health::mem_health();
        let pct = health::mem_unavailable_pct();
        Memory {
            measured: pct.is_some() || m.pressure_level.is_some(),
            unavailable_pct: pct,
            admission: health::admission(),
            pressure: m.pressure,
            swap_used_mb: m.swap_used_mb,
        }
    }
    pub fn short(&self, limit_pct: i64) -> bool {
        limit_pct > 0
            && (self.admission == Admission::Deny
                || self.unavailable_pct.is_some_and(|p| p >= limit_pct as f64))
    }
}

/// Is `name` an orchestrator? The boundary guard's rule: the worker's scoped
/// AMUX_ORCHESTRATOR wins (0 releases a listed one), then the registry's list.
pub fn is_orchestrator(name: &str) -> bool {
    if let Some(v) = resolve(Scope::Lane(name), "AMUX_ORCHESTRATOR") {
        return sv::env_flag_on(Some(&v));
    }
    crate::api::boundaries::load().0.iter().any(|b| {
        b.get("modal")
            .and_then(|m| m.get("orchestrators"))
            .and_then(|l| l.as_array())
            .is_some_and(|l| l.iter().any(|v| v.as_str() == Some(name)))
    })
}

/// When each worker was last seen held by something running. A background job
/// ending is activity, though the last turn report is older.
static LAST_BUSY: Mutex<Option<HashMap<String, i64>>> = Mutex::new(None);

fn busy_until(name: &str, busy_now: bool, now: i64) -> i64 {
    let mut g = LAST_BUSY.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    if busy_now {
        m.insert(name.to_string(), now);
    }
    m.get(name).copied().unwrap_or(0)
}

/// The newest sign of life: the applied idle report, this process's start, the
/// provider's own turn boundary, or when it was last held. The pane's last
/// paint stands in only when none of those exists.
pub fn idle_since(report_ts: f64, started: f64, codex_ts: f64, busy: i64, painted: i64) -> i64 {
    let known = (report_ts.max(started).max(codex_ts) as i64).max(busy);
    if known > 0 { known } else { painted }
}

/// Holds read from the database: a live task lease, a queued message.
fn db_holds(conn: &rusqlite::Connection, name: &str, now: i64) -> Result<Vec<&'static str>, rusqlite::Error> {
    let mut out = vec![];
    // A live lease only. A doing card with no lease is not work in hand: on
    // 2026-12-20 standing "Keep ..." cards, weeks old, held 13 of 22 workers.
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM issues WHERE status='doing' AND deleted IS NULL AND COALESCE(archived,0)=0 \
           AND lease_owner=?1 AND COALESCE(lease_expires_at,0) > ?2)",
        rusqlite::params![name, now],
        |r| r.get::<_, bool>(0),
    )? {
        out.push("task_lease");
    }
    if due_message(conn, name, now)? {
        out.push("queued_message");
    }
    Ok(out)
}

/// Is a message waiting that should be delivered now? A row scheduled for
/// later wakes the worker when it comes due.
fn due_message(conn: &rusqlite::Connection, name: &str, now: i64) -> Result<bool, rusqlite::Error> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM steering_queue WHERE session=?1 AND COALESCE(deliver_at,0) <= ?2)",
        rusqlite::params![name, now],
        |r| r.get(0),
    )
}

/// Wake-ups the CLI holds in memory (ScheduleWakeup, CronCreate) die with the
/// process, so a live one holds the worker. Reads tool calls made since this
/// process started. Lines are found by substring first: transcripts reach
/// hundreds of MB and almost none of them match.
pub fn wakeup_pending(transcript: impl std::io::BufRead, started: f64, now: f64) -> bool {
    let mut wake_at: f64 = 0.0;
    let mut crons: i64 = 0;
    for line in transcript.split(b'\n').map_while(Result::ok) {
        let Ok(line) = std::str::from_utf8(&line) else { continue };
        if !["\"ScheduleWakeup\"", "\"CronCreate\"", "\"CronDelete\""].iter().any(|t| line.contains(t)) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let ts = v["timestamp"]
            .as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map_or(0.0, |t| t.timestamp_millis() as f64 / 1000.0);
        if ts < started {
            continue;
        }
        for b in v["message"]["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use") {
            match b["name"].as_str() {
                Some("ScheduleWakeup") if b["input"]["stop"] == true => wake_at = 0.0,
                Some("ScheduleWakeup") => {
                    wake_at = ts + b["input"]["delaySeconds"].as_f64().unwrap_or(3600.0).clamp(60.0, 3600.0)
                }
                Some("CronCreate") => crons += 1,
                Some("CronDelete") => crons -= 1,
                _ => {}
            }
        }
    }
    // Two minutes' grace: a wake-up that just fired is about to start a turn.
    wake_at + 120.0 > now || crons > 0
}

/// Measure one worker. `None`: it has no process to stop.
fn measure(conn: &rusqlite::Connection, signals: &FleetSignals, name: &str) -> Option<Candidate> {
    // Shell commands have no agent turn boundary. Silence is not proof of idleness.
    if !signals.worker_running(name) || sv::worker_has_own_runtime(name) || crate::api::worker_exec::is_shell(name) {
        return None;
    }
    let cfg = sv::parse_env(name);
    // An attached iTerm2 pane is the owner's process, so there is none to stop.
    if cfg.get(crate::api::iterm2::ENV_KEY).is_some_and(|id| !id.trim().is_empty()) {
        return None;
    }
    let now = signals.now as i64;
    let limit_min = idle_stop_min(name);
    let mut holds = vec![];
    if is_orchestrator(name) {
        holds.push("orchestrator");
    }
    if cfg.get("CC_PINNED") == Some("1") {
        holds.push("pinned");
    }
    // Isolated workers are outside amux's automation in both directions (A9).
    if sv::session_is_isolated(name) {
        holds.push("isolated");
    }
    if limit_min == 0 {
        holds.push("turned_off");
    }
    let standing = holds.len();
    if signals.turn_boundary_status(name).as_deref() != Some("idle") {
        holds.push("not_idle");
    }
    // Watch loops count: Claude is told when one ends, and that dies with it.
    if signals.background_jobs.get(name).is_some_and(|j| !j.is_empty())
        || signals.claude_waiting_shells.contains(name)
        || signals.provider_child_activity.contains(name)
    {
        holds.push("background_job");
    }
    match db_holds(conn, name, now) {
        Ok(h) => holds.extend(h),
        Err(_) => holds.push("unmeasured"),
    }
    if crate::integrations::browser::running_all().iter().any(|b| b.1 == name) {
        holds.push("browser_open");
    }
    if crate::runtime_jobs::pane_size::lease_is_fresh(name) {
        holds.push("being_viewed");
    }
    let busy = busy_until(name, holds.len() > standing, now);
    let rep = &signals.reports[name];
    let report_ts = if rep["state"] == "idle" { rep["ts"].as_f64().unwrap_or(0.0) } else { 0.0 };
    let since = idle_since(
        report_ts,
        signals.started.get(name).copied().unwrap_or(0.0),
        signals.codex_turns.get(name).map_or(0.0, |c| c.ts),
        busy,
        signals.activity.get(&format!("amux-{name}")).copied().unwrap_or(now),
    );
    Some(Candidate { name: name.into(), idle_s: (now - since).max(0), limit_min, holds })
}

/// Every running worker, measured. `None`: the fleet could not be read.
pub async fn survey(state: &AppState) -> Option<Vec<Candidate>> {
    let signals = sv::boundary_signals(state, None).await?;
    let store = state.store.clone();
    crate::db::interactions::spawn_blocking(move || {
        let conn = store.read().ok()?;
        Some(sv::all_lane_names().iter().filter_map(|n| measure(&conn, &signals, n)).collect())
    })
    .await
    .ok()
    .flatten()
}

/// Stop one worker after measuring it again under its locks. `Err` carries the
/// hold code (or the failure) that kept it running.
pub async fn stop_one(state: &AppState, name: &str, why: Why, pressure_min: i64) -> Result<i64, String> {
    let locks = [sv::lane_send_lock(name), sv::session_send_lock(name), sv::session_op_lock(name)];
    let mut held = vec![];
    for l in &locks {
        held.push(l.try_lock().map_err(|_| "busy_lock".to_string())?);
    }
    let signals = sv::boundary_signals(state, Some(name)).await.ok_or("unmeasured")?;
    let (store, n) = (state.store.clone(), name.to_string());
    let idle_s = crate::db::interactions::spawn_blocking(move || -> Result<i64, String> {
        let conn = store.read().map_err(|_| "unmeasured")?;
        let c = measure(&conn, &signals, &n).ok_or("not_idle")?;
        drop(conn);
        if why == Why::Move {
            if !may_move(&c, pressure_min) {
                let kept = c.holds.iter().find(|h| !matches!(**h, "turned_off" | "isolated" | "pinned" | "orchestrator"));
                return Err(kept.unwrap_or(&"not_idle").to_string());
            }
        } else if why == Why::Owner {
            if let Some(h) = c.holds.iter().find(|h| **h != "turned_off") {
                return Err(h.to_string());
            }
            owner_may_stop(&c, pressure_min).then_some(()).ok_or("not_idle")?;
        } else {
            if let Some(h) = c.holds.first() {
                return Err(h.to_string());
            }
            verdict(&c, why == Why::Memory, pressure_min).ok_or("not_idle")?;
        }
        // The two costly checks, only for a worker about to be stopped.
        let started = signals.started.get(&n).copied().unwrap_or(0.0);
        let reported = signals.reports[&n]["session_id"].as_str().unwrap_or("").to_string();
        let transcript = sv::conversation_saved(&n, &reported).map_err(str::to_string)?;
        if let Some(f) = transcript.and_then(|p| std::fs::File::open(p).ok()) {
            if wakeup_pending(std::io::BufReader::new(f), started, signals.now) {
                return Err("wakeup_scheduled".into());
            }
        }
        Ok(c.idle_s)
    })
    .await
    .map_err(|_| "unmeasured".to_string())??;
    if sv::terminal_in_use(name).await {
        return Err("being_viewed".into());
    }
    if sv::composer_state(&sv::tmux_capture_live_frame(name).await).typed().is_some() {
        return Err("unsent_text".into());
    }
    sv::stop_idle_locked(state, name, why.as_str(), idle_s).await.map_err(|e| e.to_string())?;
    Ok(idle_s)
}

/// Start idle-stopped workers that have a message due. A direct send already
/// boots a stopped worker; rows queued by callbacks and the board do not, and
/// before this job such a worker would have been running to receive them.
async fn wake_for_messages(state: &AppState) -> usize {
    let now = chrono::Utc::now().timestamp();
    let due: Vec<String> = {
        let Ok(conn) = state.store.read() else { return 0 };
        sv::all_lane_names()
            .into_iter()
            .filter(|n| sv::idle_stopped_at(n) > 0 && due_message(&conn, n, now).unwrap_or(false))
            .collect()
    };
    let mut woken = 0;
    for name in due {
        if health::admission() == Admission::Deny {
            tracing::warn!(session = %name, measured = true, n_considered = 1, verdict = "idle_wake_deferred_memory",
                "an idle-stopped worker has a message due, but the host is out of memory; retried next pass");
            break;
        }
        let (ok, detail) = sv::start_session_as("idle-wake", state, &name, "", false).await;
        tracing::info!(session = %name, ok, %detail, measured = true, n_considered = 1,
            verdict = if ok { "idle_worker_woken" } else { "idle_worker_wake_failed" }, "a due message woke an idle-stopped worker");
        woken += ok as usize;
    }
    woken
}

/// The model a worker was told to run and is not running, when it is time to try again.
/// Pure. `c.at` is the last try, so a worker is not typed at every pass.
fn model_due(row: &Value, now: i64, tries: u32) -> Option<String> {
    let c = &row["model_change"];
    let (want, active) = (c["model"].as_str()?, row["active_model"].as_str().unwrap_or(""));
    let waits = matches!(c["state"].as_str(), Some("turn_end" | "failed")) && !c["why"].as_str().unwrap_or("").contains("not found");
    let since = now - c["at"].as_i64().unwrap_or(now);
    (row["running"] == true && row["provider"] == "claude" && c["provider"] == "claude" && waits && !want.is_empty() && !active.is_empty()
        && !crate::api::sessions_legacy::model_matches(active, want) && since >= 90 * i64::from(1u32 << tries.min(4)))
        .then(|| want.to_string())
}

/// Switches of model that did not take: tried again on each idle worker. One with nothing
/// in hand may be restarted for it, from the second try.
async fn finish_model_changes(state: &AppState, all: &[Candidate]) {
    static TRIES: Mutex<Option<HashMap<String, (String, u32)>>> = Mutex::new(None);
    let Ok(rows) = crate::api::sessions_legacy::legacy_sessions_values(state.store.clone()).await else { return };
    let now = chrono::Utc::now().timestamp();
    for row in rows.iter().filter(|r| r["model_change"].is_object()) {
        let name = row["name"].as_str().unwrap_or("");
        let want = row["model_change"]["model"].as_str().unwrap_or("").to_string();
        let tries = TRIES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).get(name).filter(|(m, _)| *m == want).map_or(0, |t| t.1);
        let Some(want) = model_due(row, now, tries) else { continue };
        let Some(c) = all.iter().find(|c| c.name == name && !c.holds.iter().any(|h| matches!(*h, "not_idle" | "queued_message" | "unmeasured"))) else { continue };
        let restart = tries > 0 && may_move(c, 2);
        let said = sv::retry_model_change(state, name, &want, restart).await;
        if said != "unsent_text" {
            TRIES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(name.to_string(), (want.clone(), tries + 1));
        }
        tracing::info!(session = name, model = %want, said, tries = tries + 1, restart, measured = true, n_considered = 1,
            verdict = "model_change_retried", "a model switch that had not taken effect was tried again");
    }
}

/// One pass: wake what has mail, stop what is past its limit, then, short of
/// memory, stop the longest idle one at a time until a new worker would fit.
pub async fn tick(state: &AppState) -> usize {
    wake_for_messages(state).await;
    let Some(all) = survey(state).await else {
        tracing::warn!(measured = false, n_considered = 0, verdict = "idle_survey_unmeasured",
            "could not read the fleet; no idle worker was stopped");
        return 0;
    };
    finish_model_changes(state, &all).await;
    let (pct, p_min) = (mem_pct_limit(), pressure_min());
    let before = Memory::read();
    let mut stopped = 0;
    let planned = plan(&all, before.short(pct), p_min);
    for (c, why) in &planned {
        if stopped >= MAX_PER_TICK {
            break;
        }
        if *why == Why::Memory && !Memory::read().short(pct) {
            break;
        }
        match stop_one(state, &c.name, *why, p_min).await {
            Ok(_) => {
                stopped += 1;
                // Let the kernel take the pages back before the next reading.
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(hold) => tracing::info!(session = %c.name, %hold, idle_s = c.idle_s, measured = true, n_considered = 1,
                verdict = "idle_stop_held", "an idle worker was left running at the last check"),
        }
    }
    let short = Memory::read();
    if short.short(pct) {
        tracing::warn!(stopped, unavailable_pct = ?short.unavailable_pct, swap_used_mb = ?short.swap_used_mb,
            measured = true, n_considered = all.len(), verdict = "idle_stop_memory_still_short",
            "still short of memory after stopping the idle workers that could be stopped");
    } else if stopped > 0 {
        tracing::info!(stopped, measured = true, n_considered = all.len(), verdict = "idle_stop_pass", "idle workers stopped");
    }
    stopped
}

/// The workers the owner could stop to make room, longest idle first. The
/// idle-stop switch does not limit this: the owner is choosing.
pub async fn offer(state: &AppState) -> Vec<Candidate> {
    offer_from(survey(state).await.unwrap_or_default(), pressure_min())
}

fn offer_from(mut all: Vec<Candidate>, pressure_min: i64) -> Vec<Candidate> {
    all.retain(|c| owner_may_stop(c, pressure_min));
    all.sort_by(|a, b| b.idle_s.cmp(&a.idle_s).then(a.name.cmp(&b.name)));
    all
}

pub fn candidate_json(c: &Candidate) -> Value {
    json!({"name": c.name, "idle_s": c.idle_s, "limit_min": c.limit_min, "holds":
        c.holds.iter().map(|h| json!({"code": h, "text": hold_text(h)})).collect::<Vec<_>>()})
}

pub fn spawn(state: AppState) {
    let h = tokio::spawn(async move {
        let mut t = tokio::time::interval_at(tokio::time::Instant::now() + FIRST_TICK, TICK);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            t.tick().await;
            let id = crate::runtime_jobs::registry::ids::IDLE_REAPER;
            crate::runtime_jobs::registry::tick_start(id);
            tick(&state).await;
            crate::runtime_jobs::registry::tick_end(id);
        }
    });
    crate::runtime_jobs::registry::adopt(crate::runtime_jobs::registry::ids::IDLE_REAPER, Some(TICK), &h);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_pass_comes_before_the_job_reads_stalled() {
        let budget = crate::runtime_jobs::registry::stall_after_s(TICK.as_secs_f64());
        assert!(FIRST_TICK.as_secs_f64() + 15.0 < budget, "first pass {FIRST_TICK:?}, stalled after {budget} s");
    }

    #[test]
    fn a_move_takes_every_kind_of_worker_and_none_with_work_in_hand() {
        for h in ["turned_off", "isolated", "pinned", "orchestrator"] {
            assert!(may_move(&c("a", 5, &[h]), 5), "{h}");
        }
        for h in ["not_idle", "background_job", "task_lease", "queued_message", "browser_open", "being_viewed", "unmeasured"] {
            assert!(!may_move(&c("a", 9999, &["isolated", h]), 5), "{h}");
        }
        assert!(!may_move(&c("a", 4, &[]), 5));
    }

    #[test]
    fn a_model_switch_is_tried_until_the_worker_runs_it() {
        let row = |state: &str, why: &str, active: &str| json!({"name": "a", "running": true, "provider": "claude", "active_model": active,
            "model_change": {"model": "claude-opus-5-6", "provider": "claude", "state": state, "why": why, "at": 1000}});
        let due = |r: &Value, now, tries| model_due(r, now, tries).is_some();
        for (s, why) in [("turn_end", "the worker is mid-turn"), ("failed", "composer could not be cleared before pasting (C-u ineffective)")] {
            assert!(due(&row(s, why, "claude-opus-5-5"), 1090, 0), "{s}");
            assert!(!due(&row(s, why, "claude-opus-5-5"), 1090, 1), "later each time");
            assert!(due(&row(s, why, "claude-opus-5-5"), 1000 + 90 * 16, 9), "and never given up");
            assert!(!due(&row(s, why, "claude-opus-5-6"), 9000, 0), "it runs it");
        }
        assert!(!due(&row("refused", "", "claude-opus-5-5"), 9000, 0));
        assert!(!due(&row("failed", "Model 'x' not found", "claude-opus-5-5"), 9000, 0), "the agent has no such model");
        assert!(!due(&row("turn_end", "", ""), 9000, 0), "what it runs is not known");
    }

    fn c(name: &str, idle_min: i64, holds: &[&'static str]) -> Candidate {
        Candidate { name: name.into(), idle_s: idle_min * 60, limit_min: 30, holds: holds.to_vec() }
    }
    fn names(p: &[(Candidate, Why)]) -> Vec<(&str, Why)> {
        p.iter().map(|(c, w)| (c.name.as_str(), *w)).collect()
    }

    #[test]
    fn a_worker_is_stopped_at_its_limit_and_not_a_second_before() {
        let mut w = c("a", 30, &[]);
        assert_eq!(verdict(&w, false, 5), Some(Why::Idle));
        w.idle_s -= 1;
        assert_eq!(verdict(&w, false, 5), None);
        w.limit_min = 0;
        w.idle_s = 1_000_000;
        assert_eq!(verdict(&w, true, 5), None, "0 turns both arms off");
    }

    #[test]
    fn every_hold_keeps_a_worker_however_long_it_has_been_idle() {
        for h in ["orchestrator", "pinned", "isolated", "not_idle", "background_job", "task_lease", "queued_message",
            "browser_open", "being_viewed", "unmeasured"] {
            assert_eq!(verdict(&c("a", 9999, &[h]), true, 5), None, "{h}");
        }
    }

    #[test]
    fn memory_pressure_takes_the_longest_idle_first_and_spares_the_recent() {
        let all = [c("recent", 2, &[]), c("ten", 10, &[]), c("twenty", 20, &[]), c("pinned", 900, &["pinned"])];
        assert_eq!(names(&plan(&all, false, 5)), vec![], "nothing is past 30 minutes");
        assert_eq!(names(&plan(&all, true, 5)), vec![("twenty", Why::Memory), ("ten", Why::Memory)]);
    }

    #[test]
    fn pressure_is_the_threshold_or_a_refused_start_and_never_an_unread_gauge() {
        let m = |pct, admission| Memory { measured: true, unavailable_pct: pct, admission, pressure: "normal", swap_used_mb: None };
        assert!(m(Some(90.0), Admission::Allow).short(90));
        assert!(!m(Some(89.9), Admission::Strained).short(90));
        assert!(m(None, Admission::Deny).short(90));
        assert!(!m(None, Admission::Allow).short(90), "unread is not pressure");
        assert!(!m(Some(99.0), Admission::Deny).short(0), "0 turns the arm off");
    }

    #[test]
    fn idle_counts_from_the_newest_sign_of_life() {
        assert_eq!(idle_since(100.0, 50.0, 0.0, 0, 900), 100, "a repaint is not activity");
        assert_eq!(idle_since(100.0, 200.0, 0.0, 0, 0), 200, "a restart resets it");
        assert_eq!(idle_since(100.0, 50.0, 0.0, 300, 0), 300, "a job that just ended resets it");
        assert_eq!(idle_since(0.0, 0.0, 0.0, 0, 900), 900, "paint only when nothing else is known");
    }

    #[test]
    fn a_job_ending_restarts_the_clock() {
        assert_eq!(busy_until("busy-probe", false, 10), 0);
        assert_eq!(busy_until("busy-probe", true, 20), 20);
        assert_eq!(busy_until("busy-probe", false, 30), 20);
    }

    #[test]
    fn a_pending_self_wakeup_holds_the_worker() {
        let call = |ts: &str, name: &str, input: Value| {
            json!({"timestamp": ts, "message": {"content": [{"type": "tool_use", "name": name, "input": input}]}}).to_string()
        };
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-20T10:00:00Z").unwrap().timestamp() as f64;
        let at = "2026-12-20T10:00:00Z";
        let set = call(at, "ScheduleWakeup", json!({"delaySeconds": 1800}));
        let pending = |body: &str, started: f64, now: f64| wakeup_pending(body.as_bytes(), started, now);
        assert!(pending(&set, t0 - 5.0, t0 + 1700.0));
        assert!(!pending(&set, t0 - 5.0, t0 + 2000.0), "it fired");
        assert!(!pending(&set, t0 + 5.0, t0 + 60.0), "set by the process before this one");
        let stopped = format!("{set}\n{}", call(at, "ScheduleWakeup", json!({"stop": true})));
        assert!(!pending(&stopped, t0 - 5.0, t0 + 200.0));
        let cron = call(at, "CronCreate", json!({"cron": "* * * * *"}));
        assert!(pending(&cron, t0 - 5.0, t0 + 90_000.0));
        assert!(!pending(&format!("{cron}\n{}", call(at, "CronDelete", json!({"id": "x"}))), t0 - 5.0, t0 + 90_000.0));
        assert!(!pending("{\"text\":\"mentions \\\"ScheduleWakeup\\\"\"}", 0.0, t0));
    }

    #[test]
    fn a_task_lease_and_a_due_message_hold_and_expired_or_future_ones_do_not() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE issues(session TEXT,status TEXT,deleted INTEGER,archived INTEGER,lease_owner TEXT,lease_expires_at INTEGER);
             CREATE TABLE steering_queue(session TEXT,deliver_at REAL);
             INSERT INTO issues VALUES('live','doing',NULL,0,'live',2000),('old','doing',NULL,0,'old',500),
               ('legacy','doing',NULL,0,NULL,NULL),('done','done',NULL,0,'done',2000),('arch','doing',NULL,1,'arch',2000);
             INSERT INTO steering_queue VALUES('mail',0),('later',5000);",
        )
        .unwrap();
        let h = |n: &str| db_holds(&conn, n, 1000).unwrap();
        assert_eq!(h("live"), ["task_lease"]);
        assert!(h("legacy").is_empty(), "a doing card with no lease does not keep its worker running");
        assert!(h("old").is_empty() && h("done").is_empty() && h("arch").is_empty());
        assert_eq!(h("mail"), ["queued_message"]);
        assert!(h("later").is_empty());
    }

    #[test]
    fn an_orchestrator_is_the_list_or_the_scoped_switch_and_the_switch_wins() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let env = |n: &str, t: &str| std::fs::write(home.path().join(format!("sessions/{n}.env")), t).unwrap();
        env("plain", "CC_DIR=/tmp\n");
        env("flagged", "AMUX_ORCHESTRATOR=1\n");
        env("amux-helper", "AMUX_ORCHESTRATOR=0\n");
        assert!(!is_orchestrator("plain"));
        assert!(is_orchestrator("flagged"));
        assert!(is_orchestrator("mxp-gs12"), "listed in boundaries.toml");
        assert!(!is_orchestrator("amux-helper"), "0 releases a listed worker");
    }

    #[test]
    fn idle_stop_is_off_unless_the_worker_or_its_scope_turns_it_on() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::write(home.path().join("sessions/a.env"), "CC_DIR=/tmp\n").unwrap();
        std::fs::write(home.path().join("sessions/b.env"), "AMUX_IDLE_STOP_MIN=30\n").unwrap();
        assert_eq!((idle_stop_min("a"), idle_stop_min("b")), (0, 30));
    }

    #[test]
    fn with_the_switch_off_neither_arm_stops_but_the_owner_may() {
        let off = |name: &str, idle_min: i64| Candidate { name: name.into(), idle_s: idle_min * 60, limit_min: 0, holds: vec!["turned_off"] };
        let all = [off("long", 900), off("ten", 10), off("recent", 2)];
        assert_eq!(names(&plan(&all, true, 5)), vec![], "memory pressure stops nothing while the switch is off");
        let offered: Vec<_> = offer_from(all.to_vec(), 5).into_iter().map(|c| c.name).collect();
        assert_eq!(offered, ["long", "ten"], "the owner is offered the idle ones, longest first");
        let mut held = off("held", 900);
        held.holds.push("task_lease");
        assert!(!owner_may_stop(&held, 5), "any other hold still keeps it");
    }
}
