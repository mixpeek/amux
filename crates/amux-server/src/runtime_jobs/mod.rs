//! Runtime jobs (Phase 3, RR-0058..RR-0062): two DELIBERATELY separate kinds
//! of "run something later".
//!
//! # DurableSchedule vs PeriodicTask — why two types
//!
//! The plan is explicit ("these are different things with different
//! semantics") and the separation is type-level on purpose:
//!
//! - [`scheduler::DurableSchedule`] is USER data. It is DB-backed (the live
//!   `schedules` table the Python server also reads/writes), survives
//!   restarts, has run history (`schedule_runs` with a `source` field), an
//!   audit trail (`schedule_audit` with X-Amux-Session attribution),
//!   missed-run policy, and timezone semantics. Losing one is losing a
//!   user's intent; every mutation must be attributable.
//! - [`PeriodicTask`] is INTERNAL plumbing. In-memory only, no run history,
//!   no audit, gone on restart by design. It exists so maintenance loops
//!   (rot sweeps, cache refresh, heartbeats) never masquerade as user
//!   schedules — the 451-folds/journal-card lesson generalized: if internal
//!   ticks were rows in `schedules`, the user's schedule list would
//!   accumulate machinery it can neither own nor delete (ethos rule 8), and
//!   every internal tick would demand fake audit attribution (ethos rule 3).
//!
//! There is intentionally NO conversion between the two. A `PeriodicTask`
//! cannot be persisted; a `DurableSchedule` cannot be constructed without a
//! DB row. If you find yourself wanting a hybrid, one of the two lists above
//! tells you which properties your job actually needs.
//!
//! # Firing and shadow mode
//!
//! The Python server that once owned schedule firing is gone (792ce1f), so
//! the Rust firing loop is ON by default. `AMUX_RS_SCHEDULER=0` (or
//! `false`/`off`/`no`) selects SHADOW MODE:
//!
//! - In shadow mode [`scheduler::run_scheduler`] still computes next-run
//!   times and, for every schedule that comes due, records what it WOULD
//!   have fired as an `_amux_state_events` row with entity type
//!   `Other("schedule_shadow")` — one event per (schedule, occurrence),
//!   deduped in memory. It touches NEITHER `schedules` nor `schedule_runs`.
//! - The CRUD API (`api::schedules`) is always live — creates, edits,
//!   deletes and audit rows are shared state both servers agree on. The ONE
//!   exception is run-now: with firing disabled it answers 409
//!   `{"error":"rust scheduler is in shadow mode","enable":"AMUX_RS_SCHEDULER=1"}`
//!   instead of silently recording a run that delivered nothing (ethos rule
//!   3: the honest refusal beats the quiet lie).

pub mod autofix;
pub mod board_drain;
pub mod pickup_admission;
pub mod board_drive;
pub mod board_hygiene;
pub mod browser_login_sync;
pub mod connector_maintenance;
pub mod social_metrics;
pub mod social_publish;
pub mod browser_reaper;
pub mod search_ingest;
pub mod computer_reaper;
pub mod zombie_reaper;
pub mod capture_reconcile;
pub mod cdc_poller;
pub mod codex_ledger;
pub mod commit_mention_notes;
pub mod context_health;
pub mod subscription_relaunch;
pub mod converse_retention;
pub mod versions_sweep;
pub mod converse_sidecars;
pub mod contract_watch;
pub mod land_queue;
pub mod deploy_wake;
pub mod land_recover;
pub mod memory_dream;
pub mod disk_watch;
pub mod decision_digest;
pub mod directive;
pub mod digest_clock;
pub mod email_approval_digest;
pub mod email_scheduled_send;
pub mod needs_input_auto;
pub(crate) mod executor;
pub mod gemini_ledger;
pub mod heartbeat;
pub mod goal_check;
pub mod goal_keeper;
pub mod task_titles;
pub mod desc_refresh;
pub mod pipeline_box;
pub mod pipeline_rollout;
pub mod pipeline_watch;
pub mod release_keeper;
pub mod request_rollup;
pub mod email_events;
pub mod email_ledger_events;
pub mod linkedin_events;
pub mod conversation_schedule;
pub mod crm_sender;
pub mod outbound_sender;
pub mod crm_watch;
pub mod event_dispatch;
pub mod host_guard;
pub mod host_profile;
pub mod idle_reaper;
pub mod process_starts;
pub mod clipboard;
pub mod host_metrics;
mod log_retention;
pub mod mac_health;
mod memory_consumers;
pub mod message_capture;
pub mod model_catalog_refresh;
pub mod pane_size;
pub mod worktree_hygiene;
mod poll_watch;
/// The live registry of the jobs below — see [`registry`] for why it is
/// derived from the spawn sites rather than declared alongside them.
pub mod receipts;
pub mod recordings_transcribe;
pub mod recordings_live;
pub mod registry;
pub mod scheduler;
pub mod shell_detached;
pub mod schedule_failure;
pub mod schedule_wake;
/// Owner card for queued messages held behind a composer draft (called from
/// the steering loop, not a periodic job of its own).
pub mod draft_hold;
pub mod group_expiry;
pub mod schedule_check;
pub mod schedule_lifecycle;
pub mod episodes;
pub mod star_share;
pub mod status_history;
pub mod storage;
pub mod trace_archive;
pub mod ledger_checkpoint;
pub mod ledger_rollup;
pub mod tailnet_watch;
pub mod tools_sync;
pub mod telegram_poll;
pub mod token_ledger;
pub mod tunnel;
pub mod turn_pace;
pub mod worker_resources;

pub use scheduler::{
    firing_enabled, run_scheduler, scheduler_tick, DueRuns, DurableSchedule, ExprParseError,
    MissedRunPolicy, RetryPolicy, ScheduleExpr, TickReport, SCHEDULER_TICK_SECS,
};

use std::time::Duration;
use tokio::time::MissedTickBehavior;

// STARTUP STAGGER (hog RCA 20261129-140149, the desktop lane's Mac-cleanup
// escalation). Every deploy restarts the server in place, and every startup
// job used to run its first pass at once: about 90 s at up to 400% CPU, which
// the hourly hog tick read as a runaway process. These jobs are not needed at
// boot, so their first pass waits, spread over minutes. Later passes keep
// their own interval. AMUX_BOOT_STAGGER=0 turns it off; a manual run (the
// registry's trigger) is never held.
const BOOT_STAGGER: &[(&str, u64)] = &[
    // The invariant monitor's section 1a route window (route-shape scoring).
    (BOOT_ROUTE_WINDOW, 120),
    // Status history's PRUNE only: its tick is the live status heartbeat and
    // replays native-status events, so the tick itself runs from boot (holding
    // it reddened restart_persistence on 82ed8066d: no status for 3 minutes).
    (BOOT_STATUS_PRUNE, 180),
    // The Codex rollout scan inside the token ledger's tick.
    (BOOT_CODEX_LEDGER, 240),
    // The storage sweep, which runs log retention and its reference scan.
    ("storage", 300),
    // Optional tools (AMUX_TOOLS): the first sync waits about two minutes after a
    // start, in a slot of its own.
    ("tools-sync", 150),
];
pub(crate) const BOOT_ROUTE_WINDOW: &str = "route-window";
pub(crate) const BOOT_CODEX_LEDGER: &str = "codex-ledger";
pub(crate) const BOOT_STATUS_PRUNE: &str = "status-history-prune";

fn boot_instant() -> std::time::Instant {
    static BOOT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *BOOT.get_or_init(std::time::Instant::now)
}

/// Start the stagger's clock. Called once at startup, before any job spawns,
/// so the delays count from the process start rather than from first use.
pub fn mark_boot() {
    boot_instant();
}

/// How much longer `name`'s first pass waits, given the time since start.
/// Pure, so the table and the switch are testable without the process env.
pub(crate) fn boot_hold_at<F: Fn(&str) -> Option<String>>(name: &str, since_boot: Duration, get: F) -> Option<Duration> {
    if get("AMUX_BOOT_STAGGER").as_deref().map(str::trim) == Some("0") {
        return None;
    }
    let secs = BOOT_STAGGER.iter().find(|(n, _)| *n == name)?.1;
    Duration::from_secs(secs).checked_sub(since_boot).filter(|d| !d.is_zero())
}

/// `Some(remaining)` while `name`'s first pass is held after a restart. The
/// first hold of each name is logged (verdict=startup_job_staggered), so a
/// sweep can see which jobs waited and for how long.
pub(crate) fn boot_hold(name: &str) -> Option<Duration> {
    let hold = boot_hold_at(name, boot_instant().elapsed(), |k| std::env::var(k).ok())?;
    static LOGGED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut logged = LOGGED.lock().unwrap_or_else(|p| p.into_inner());
    if !logged.iter().any(|n| n == name) {
        logged.push(name.to_string());
        tracing::info!(job = name, hold_s = hold.as_secs(), measured = true, n_considered = BOOT_STAGGER.len(),
            verdict = "startup_job_staggered",
            "a startup job's first pass waits after the restart, so the boot warm-up does not run all at once");
    }
    Some(hold)
}

/// An internal, ephemeral periodic job. See the module docs for why this is
/// a different type from [`scheduler::DurableSchedule`] and must stay one:
/// no persistence, no history, no audit — by design, not by omission.
///
/// Each task runs on a spawned Tokio task on the maintenance runtime, driven
/// by `tokio::time::interval`. Synchronous polls can delay other maintenance
/// jobs but cannot occupy HTTP runtime threads. A run that overshoots its interval delays only
/// its own next tick (`MissedTickBehavior::Delay` — no catch-up burst),
/// mirroring the Python registry's `_running` skip guard.
pub struct PeriodicTask {
    name: String,
    interval: Duration,
    handle: tokio::task::JoinHandle<()>,
}

impl PeriodicTask {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// True once the driving task has exited (only via `abort`; the loop
    /// itself never returns).
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }

    /// Stop the task. Fire-and-forget tasks are NOT aborted on drop — an
    /// internal maintenance loop should outlive the handle that spawned it
    /// unless someone explicitly says stop.
    pub fn abort(&self) {
        self.handle.abort();
    }
}

/// Spawn an internal periodic job: `f` is invoked every `secs` seconds on a
/// dedicated tokio task (first invocation immediately, matching
/// `tokio::time::interval` and Python's job registry, whose jobs are due on
/// the first tick). Used by later phases for internal maintenance loops.
///
/// This is the ONLY constructor for [`PeriodicTask`] — there is no DB row
/// behind it and none is created; a job that needs history or attribution
/// belongs in `schedules` via the API instead.
pub fn spawn_periodic<F, Fut>(name: impl Into<String>, secs: u64, f: F) -> PeriodicTask
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    spawn_periodic_every(name, Duration::from_secs(secs.max(1)), f)
}

/// The per-job fleet-isolation opt-out variable for `name`: `AMUX_<NAME>_SECS`,
/// name uppercased with `-` turned into `_`. So the `pane_size` job is switched
/// by `AMUX_PANE_SIZE_SECS` and `ghost-rescue` by `AMUX_GHOST_RESCUE_SECS`.
/// Setting it to `0` disables that one loop; the global switches below disable
/// every loop at once.
/// `pub(crate)` so a job's own interval read can DERIVE this name instead of
/// spelling it a second time (AF-437). `board-drive` and `autofix` each had the
/// job name and the variable name written out independently, so a change to the
/// convention above would have moved the gate without moving the reader: the
/// same knob, split in two, with nothing red. Every other job already routes
/// its name through a `JOB` const.
pub(crate) fn per_job_disable_var(name: &str) -> String {
    format!("AMUX_{}_SECS", name.to_uppercase().replace('-', "_"))
}

/// Why this periodic job must NOT run, if it must not - the fleet-isolation
/// decision (AF-69), split from the env read (`get`) so it has a negative
/// control without touching process-global env, which cargo's parallel tests
/// share.
///
/// The hazard: some periodic jobs (`pane_size`) enumerate the
/// tmux fleet directly and take no `AppState`, so `AMUX_HOME` does not scope
/// them. A SECOND or TEST amux-server pointed at the production tmux socket would
/// therefore press Enter and resize panes in the real lanes. Two switches turn a
/// job off, both returning the exact switch string for the log and the registry:
///   - a GLOBAL isolation switch (`AMUX_ISOLATED=1` / `AMUX_NO_FLEET=1`) - the
///     one knob a dev/test server sets ONCE to opt the whole process out;
///   - a PER-JOB `AMUX_<NAME>_SECS=0` opt-out, to silence one loop.
///
/// `AMUX_ISOLATED_RUN` names the jobs a test server runs all the same (commas between):
/// only ones that stay inside its own home, as `terminal-recovery` does.
pub(crate) fn isolation_reason_with<F: Fn(&str) -> Option<String>>(
    name: &str,
    get: F,
) -> Option<String> {
    let wanted = get("AMUX_ISOLATED_RUN").is_some_and(|v| v.split(',').any(|j| j.trim() == name));
    for var in ["AMUX_ISOLATED", "AMUX_NO_FLEET"] {
        if !wanted && get(var).as_deref().map(str::trim) == Some("1") {
            return Some(format!("{var}=1"));
        }
    }
    let per_job = per_job_disable_var(name);
    if get(&per_job).as_deref().map(str::trim) == Some("0") {
        return Some(format!("{per_job}=0"));
    }
    None
}

/// [`isolation_reason_with`] against the live process environment.
pub(crate) fn fleet_isolation_reason(name: &str) -> Option<String> {
    isolation_reason_with(name, |k| std::env::var(k).ok())
}

/// [`spawn_periodic`] with a raw `Duration`, for sub-second internal ticks
/// (and for tests, which drive real ~tens-of-ms intervals — the workspace
/// tokio has no `test-util`, so there is no paused clock to lean on).
pub fn spawn_periodic_every<F, Fut>(
    name: impl Into<String>,
    interval: Duration,
    mut f: F,
) -> PeriodicTask
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let name = name.into();

    // FLEET ISOLATION (AF-69). REGISTER FIRST, THEN decide whether to spawn the
    // tick loop - the ordering is load-bearing. A job that returned before
    // registering would vanish from /api/system-jobs, turning a live
    // fleet-driving hazard into a silent skip (ethos rule 4; this is the exact
    // failure the registry's own docs cite). So a suppressed job is registered
    // inert-but-visible, marked `disabled` with the switch that stopped it, and
    // its body NEVER runs - which is the whole point: a second/test amux-server
    // must not press Enter or resize panes in the production tmux lanes.
    if let Some(reason) = fleet_isolation_reason(&name) {
        registry::register_disabled(&name, "periodic", Some(interval), reason.clone());
        // Two-fixes rule: the NEXT time a stray/test server is pointed at the
        // prod socket, its log names every fleet-driving loop it refused to run
        // and why - so a log sweep catches "a second server was about to drive
        // prod" without a human noticing first.
        tracing::info!(
            job = %name,
            switch = %reason,
            "periodic job suppressed: fleet isolation is on, this loop will NOT tick \
             (prevents a second/test amux-server driving the production tmux fleet, AF-69)"
        );
        // No loop to drive; the registry row above, not this handle, is what
        // makes the job visible. Kept as a completed handle so PeriodicTask's
        // shape is unchanged for callers.
        let handle = tokio::spawn(async {});
        return PeriodicTask {
            name,
            interval,
            handle,
        };
    }

    // VISIBILITY IS NOT OPTIONAL, and it is not the job's responsibility.
    // Because this is the ONLY constructor of a PeriodicTask, registering here
    // means every internal job — including ones written years from now by
    // someone who has never read `registry` — appears on
    // `GET /api/system-jobs` with a real interval and real tick timing. The
    // wrapper below brackets the job's own closure, so the tick timestamps are
    // recorded by the SPAWNER: a job cannot forget to report, and cannot
    // report a tick it did not run. See registry's docs for the three loops
    // that were dead for hours with nothing visible anywhere.
    registry::register(&name, "periodic", Some(interval), None);
    let job_id = name.clone();
    let hold = boot_hold(&name);
    let handle = executor::spawn_for(&name, async move {
        let mut tick = match hold {
            Some(d) => tokio::time::interval_at(tokio::time::Instant::now() + d, interval),
            None => tokio::time::interval(interval),
        };
        // Delay, not Burst: a run that overshoots must not be "paid back"
        // with a rapid-fire catch-up volley (the spin-catcher lesson — a
        // detector/maintainer must not amplify the load it exists to manage).
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // MANUAL TRIGGER (AMUX-4046). The owner: "make it so i can manually run a
        // system schedule right then and there so that i can test it."
        //
        // ONE seam for all 31 jobs. Because this is the only constructor of a
        // PeriodicTask, selecting the trigger HERE makes every periodic job
        // runnable on demand — including ones written years from now by
        // someone who never reads this. The same argument the registration
        // above already makes for visibility.
        //
        // The handle is cloned once, outside the loop: `notified()` must be
        // created from a live `Notify`, and re-fetching it per iteration would
        // race a trigger fired between the drop and the next lookup.
        let trigger = registry::trigger_handle(&job_id);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = trigger.notified() => {
                    // Say it was a person, not the clock. A tick that ran
                    // because someone pressed a button and one that ran on
                    // schedule are different facts, and a reader debugging a
                    // job needs to tell them apart.
                    tracing::info!(job = %job_id, "manual run requested");
                }
            }
            registry::tick_start(&job_id);
            if registry::guard_job(&job_id, async { poll_watch::watch(&job_id, f()).await }).await {
                registry::tick_end(&job_id);
            } else {
                let failures = registry::snapshot().iter().find(|j| j.id == job_id).map(|j| j.consecutive_failures).unwrap_or(1);
                tokio::time::sleep(registry::recovery_delay(interval, failures)).await;
            }
        }
    });
    registry::set_abort(&name, handle.abort_handle());
    PeriodicTask {
        name,
        interval,
        handle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_boot_staggered_job_waits_its_turn_and_the_switch_turns_it_off() {
        let env = |_: &str| None;
        let at = |name: &str, s: u64| boot_hold_at(name, Duration::from_secs(s), env);
        // Each named job waits a different time, so the first passes spread out.
        let holds: Vec<u64> = BOOT_STAGGER.iter().map(|(n, _)| at(n, 0).unwrap().as_secs()).collect();
        let mut distinct = holds.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), holds.len(), "two jobs share a slot: {holds:?}");
        assert_eq!(at(BOOT_STATUS_PRUNE, 100), Some(Duration::from_secs(80)));
        assert_eq!(at(BOOT_STATUS_PRUNE, 180), None, "the hold ends on time");
        // The status heartbeat itself is needed at boot.
        assert_eq!(at(registry::ids::STATUS_HISTORY, 0), None);
        assert_eq!(at("storage", 10), Some(Duration::from_secs(290)));
        assert_eq!(at(BOOT_CODEX_LEDGER, 0), Some(Duration::from_secs(240)));
        assert_eq!(at(BOOT_ROUTE_WINDOW, 0), Some(Duration::from_secs(120)));
        // A job that is needed at boot is never held.
        assert_eq!(at(registry::ids::TOKEN_LEDGER, 0), None);
        assert_eq!(at(registry::ids::INVARIANTS, 0), None);
        let off = |k: &str| (k == "AMUX_BOOT_STAGGER").then(|| "0".to_string());
        assert_eq!(boot_hold_at("storage", Duration::ZERO, off), None);
    }

    #[tokio::test]
    async fn a_held_periodic_job_first_runs_after_its_hold_not_at_spawn() {
        // The spawner applies the hold: a job named in the table does not tick
        // at spawn. "storage" is held 300 s from the test process's start.
        mark_boot();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        let held = spawn_periodic_every("storage", Duration::from_millis(20), move || {
            let c = c.clone();
            async move { c.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
        });
        let free_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let f = free_calls.clone();
        let free = spawn_periodic_every("boot-stagger-control", Duration::from_millis(20), move || {
            let f = f.clone();
            async move { f.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        held.abort();
        free.abort();
        assert!(free_calls.load(std::sync::atomic::Ordering::SeqCst) > 0, "the control job never ran, so this test cannot fail");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "the held job ran during its hold");
    }

    #[tokio::test]
    async fn periodic_consumer_recovers_constructor_and_poll_panics_without_losing_its_registry() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let job = spawn_periodic_every("supervision-periodic-test", Duration::from_millis(20), move || {
            let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert_ne!(n, 0, "injected constructor failure");
            async move { assert_ne!(n, 1, "injected poll failure"); }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if registry::snapshot().iter().any(|r| r.id == "supervision-periodic-test" && r.recoveries == 1) { break; }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        let row = registry::snapshot().into_iter().find(|r| r.id == "supervision-periodic-test").unwrap();
        assert_eq!((row.failures, row.consecutive_failures, row.recoveries), (2, 0, 1));
        assert!(!job.is_finished());
        job.abort();
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // Type separation is a compile-time property; this test documents it as
    // an executable statement rather than prose: PeriodicTask's public
    // surface has NO persistence/history/audit affordances to call, and
    // DurableSchedule (scheduler.rs) has no spawn affordance. If someone
    // adds a `PeriodicTask::persist` or `DurableSchedule::spawn`, this
    // comment is the tripwire explaining why review should bounce it.
    #[tokio::test]
    async fn periodic_task_exposes_only_ephemeral_surface() {
        let t = spawn_periodic("noop", 60, || async {});
        assert_eq!(t.name(), "noop");
        assert_eq!(t.interval(), Duration::from_secs(60));
        assert!(!t.is_finished());
        t.abort();
    }

    #[tokio::test]
    async fn ticks_at_interval() {
        let count = Arc::new(AtomicUsize::new(0));
        let c = count.clone();
        let t = spawn_periodic_every("fast", Duration::from_millis(25), move || {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let n = count.load(Ordering::SeqCst);
        // Immediate first tick + ~7 more; generous bounds for CI jitter.
        assert!((4..=12).contains(&n), "expected ~8 ticks in 200ms, got {n}");
        t.abort();
    }

    #[tokio::test]
    async fn slow_task_does_not_block_others() {
        let fast = Arc::new(AtomicUsize::new(0));
        let slow = Arc::new(AtomicUsize::new(0));
        let f = fast.clone();
        let tf = spawn_periodic_every("fast", Duration::from_millis(20), move || {
            let f = f.clone();
            async move {
                f.fetch_add(1, Ordering::SeqCst);
            }
        });
        let s = slow.clone();
        let ts = spawn_periodic_every("slow", Duration::from_millis(20), move || {
            let s = s.clone();
            async move {
                s.fetch_add(1, Ordering::SeqCst);
                // Far longer than everyone's interval: if tasks shared a
                // driver, this would starve "fast".
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
        tokio::time::sleep(Duration::from_millis(400)).await;
        let nf = fast.load(Ordering::SeqCst);
        let ns = slow.load(Ordering::SeqCst);
        assert!(
            nf >= 8,
            "fast task starved by slow one: {nf} ticks in 400ms"
        );
        assert!(
            (1..=2).contains(&ns),
            "slow task should be mid-first-run: {ns}"
        );
        tf.abort();
        ts.abort();
    }

    // ---- Fleet isolation (AF-69) ------------------------------------------

    /// NO JOB SPELLS ITS OWN GATE VARIABLE BY HAND (AF-437).
    ///
    /// `spawn_periodic` derives a job's fleet-isolation gate from the job NAME.
    /// A module that also reads that variable for its own interval, by literal,
    /// has written the same knob twice: change the convention above and the
    /// gate moves while the reader does not, splitting one switch in two with
    /// nothing red. `board-drive` and `autofix` both did this.
    ///
    /// Reads the SOURCE, because the defect is a spelling and there is no
    /// runtime symptom until the convention changes — which is exactly when
    /// nobody is looking for one. Scans the WHOLE file rather than stopping at
    /// `#[cfg(test)]`: the survey that found this originally scanned only up to
    /// the first test module and missed board_drive.rs, whose spawn call sits
    /// 5000 lines after its tests.
    #[test]
    fn no_job_hand_types_the_gate_variable_its_own_name_derives() {
        let files: &[(&str, &str)] = &[
            ("board_drive.rs", include_str!("board_drive.rs")),
            ("autofix.rs", include_str!("autofix.rs")),
            ("pane_size.rs", include_str!("pane_size.rs")),
            ("storage.rs", include_str!("storage.rs")),
            ("token_ledger.rs", include_str!("token_ledger.rs")),
            ("heartbeat.rs", include_str!("heartbeat.rs")),
            ("status_history.rs", include_str!("status_history.rs")),
            ("board_hygiene.rs", include_str!("board_hygiene.rs")),
            ("email_events.rs", include_str!("email_events.rs")),
            ("linkedin_events.rs", include_str!("linkedin_events.rs")),
            ("crm_sender.rs", include_str!("crm_sender.rs")),
        ];
        // The control first: this cell is worthless unless the literal it looks
        // for is one these files COULD contain, so prove the deriver produces
        // exactly that shape for a name each file actually uses.
        assert_eq!(per_job_disable_var("board-drive"), "AMUX_BOARD_DRIVE_SECS");
        assert_eq!(per_job_disable_var("autofix"), "AMUX_AUTOFIX_SECS");

        let mut offenders: Vec<String> = Vec::new();
        for (name, src) in files {
            if !src.contains("spawn_periodic") {
                continue;
            }
            let stem = name.trim_end_matches(".rs");
            let mut cands: Vec<String> = vec![
                per_job_disable_var(&stem.replace('_', "-")),
                per_job_disable_var(stem),
            ];
            cands.sort();
            cands.dedup();
            for cand in cands {
                if src.contains(&format!("\"{cand}\"")) {
                    offenders.push(format!("{name} hand-types {cand}"));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "these modules spell a gate variable their own job name already derives \
             (use `super::per_job_disable_var(JOB)`): {offenders:?}"
        );
    }

    #[test]
    fn per_job_disable_var_matches_the_documented_convention() {
        // The card's convention, verbatim: AMUX_<NAME>_SECS, name uppercased
        // with '-' turned into '_'. These two are the fleet-driving jobs AF-69
        // exists to keep a test server from running.
        assert_eq!(per_job_disable_var("pane_size"), "AMUX_PANE_SIZE_SECS");
        assert_eq!(
            per_job_disable_var("ghost-rescue"),
            "AMUX_GHOST_RESCUE_SECS"
        );
    }

    /// The isolation predicate WITH its negative controls, exercised without
    /// touching process-global env (which cargo's parallel tests share). A rule
    /// that returned Some for everything would silently disable the whole fleet;
    /// one that returned None for everything would be the AF-69 hazard shipped
    /// unguarded. So both directions are asserted for every switch.
    #[test]
    fn isolation_reason_reads_both_switches_with_negative_controls() {
        // Prod default: no switch set, so no job is suppressed.
        assert_eq!(isolation_reason_with("pane_size", |_| None), None);
        // One named job runs in a test server; the others, and its own switch, hold.
        let one = |k: &str| match k { "AMUX_ISOLATED" => Some("1".to_string()), "AMUX_ISOLATED_RUN" => Some("a, terminal-recovery".to_string()), _ => None };
        assert_eq!(isolation_reason_with("terminal-recovery", one), None);
        assert_eq!(isolation_reason_with("pane_size", one).as_deref(), Some("AMUX_ISOLATED=1"));
        let off = |k: &str| if k == "AMUX_TERMINAL_RECOVERY_SECS" { Some("0".to_string()) } else { one(k) };
        assert!(isolation_reason_with("terminal-recovery", off).is_some());

        // Global switches disable ANY job, and name themselves.
        let iso = |k: &str| (k == "AMUX_ISOLATED").then(|| "1".to_string());
        assert_eq!(
            isolation_reason_with("pane_size", iso).as_deref(),
            Some("AMUX_ISOLATED=1")
        );
        let nof = |k: &str| (k == "AMUX_NO_FLEET").then(|| "1".to_string());
        assert_eq!(
            isolation_reason_with("ghost-rescue", nof).as_deref(),
            Some("AMUX_NO_FLEET=1")
        );

        // Per-job opt-out: AMUX_<NAME>_SECS=0 disables that one loop.
        let per = |k: &str| (k == "AMUX_GHOST_RESCUE_SECS").then(|| "0".to_string());
        assert_eq!(
            isolation_reason_with("ghost-rescue", per).as_deref(),
            Some("AMUX_GHOST_RESCUE_SECS=0")
        );

        // NEGATIVE CONTROLS. A non-1 global value must NOT disable (AMUX_ISOLATED=0
        // is "off", not "on"), and a non-0 interval must NOT disable - otherwise
        // AMUX_BOARD_DRIVE_SECS=20 would silently kill a healthy loop.
        assert_eq!(
            isolation_reason_with("pane_size", |k| (k == "AMUX_ISOLATED")
                .then(|| "0".to_string())),
            None
        );
        assert_eq!(
            isolation_reason_with("board-drive", |k| {
                (k == "AMUX_BOARD_DRIVE_SECS").then(|| "20".to_string())
            }),
            None
        );
    }

    /// The end-to-end guarantee, with its negative control in the same test:
    /// a job whose isolation switch is set REGISTERS but its body NEVER ticks,
    /// while an un-switched job spawned the same way DOES tick (prod default
    /// unchanged). The counter is observed directly, so this asserts the loop's
    /// EFFECT, not merely that a flag was read. It also asserts the suppressed
    /// job stays visible in the registry, marked disabled with its reason - the
    /// card's sharpened requirement (inert, not invisible; ethos rule 4).
    #[tokio::test]
    async fn an_isolated_periodic_job_registers_but_never_ticks() {
        // NEGATIVE CONTROL - no switch set: the body must run.
        let live_ct = Arc::new(AtomicUsize::new(0));
        let c = live_ct.clone();
        let live = spawn_periodic_every("af69-live-probe", Duration::from_millis(20), move || {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
            }
        });
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            live_ct.load(Ordering::SeqCst) >= 2,
            "with no isolation switch the body must run (prod default unchanged)"
        );
        live.abort();

        // Now suppress via the PER-JOB opt-out. A UNIQUE job name is used on
        // purpose: setting its AMUX_<NAME>_SECS var affects nothing else, whereas
        // the process-global AMUX_ISOLATED would disable every other spawn test
        // racing this one. The isolated code path is identical for both switches
        // (isolation_reason_with covers the global case above).
        let name = "af69-isolated-probe";
        let var = per_job_disable_var(name); // AMUX_AF69_ISOLATED_PROBE_SECS
        std::env::set_var(&var, "0");

        let iso_ct = Arc::new(AtomicUsize::new(0));
        let c = iso_ct.clone();
        let iso = spawn_periodic_every(name, Duration::from_millis(20), move || {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
            }
        });
        tokio::time::sleep(Duration::from_millis(120)).await;

        // (1) The body did NOT run - the whole safety guarantee.
        assert_eq!(
            iso_ct.load(Ordering::SeqCst),
            0,
            "an isolated job's loop must never tick"
        );

        // (2) It is STILL registered and visible, marked disabled with its
        // reason - a suppressed fleet hazard must be inert, not invisible.
        let row = registry::snapshot()
            .into_iter()
            .find(|s| s.id == name)
            .expect("an isolated job must still appear in /api/system-jobs");
        assert_eq!(row.ticks, 0);
        assert_eq!(
            row.disabled_reason.as_deref(),
            Some("AMUX_AF69_ISOLATED_PROBE_SECS=0")
        );

        iso.abort();
        std::env::remove_var(&var);
    }
}
