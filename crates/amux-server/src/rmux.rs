//! The fleet's terminals: `rmux` (crates/rmux) in place of tmux.
//!
//! Every caller here speaks tmux's command line. [`setup`] puts amux's own `tmux`
//! first on this process's PATH, and so on every worker's, script's and hook's;
//! [`run`] answers the same command line without starting a process.
//!
//! The program is this server's binary under another name (`tool_host::install`):
//! macOS ties a worker's access to folders to that binary's signature.
//!
//! A terminal's process can die alone (a crash, a kill). Its record says so, and
//! [`recover`] starts that worker again: `verdict=terminal_host_lost`.

use ::rmux::front;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether this process's `tmux` is amux's own.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

pub fn shim_dir(home: &Path) -> PathBuf {
    home.join("shims").join("rmux")
}

/// Call before any other thread exists: it sets the environment.
pub fn setup(home: &Path) {
    match install(home) {
        Ok(program) => {
            let dir = shim_dir(home);
            let path = std::env::var("PATH").unwrap_or_default();
            if path.split(':').next() != dir.to_str() {
                std::env::set_var("PATH", format!("{}:{path}", dir.display()));
            }
            std::env::set_var("RMUX_PROGRAM", program);
            ACTIVE.store(true, Ordering::Relaxed);
            // macOS scans a program the first time it runs, and every deploy is a new
            // one: 3.9 s measured. Paid here, not by the first worker that starts.
            let warm = dir.join("tmux");
            std::thread::spawn(move || {
                let t = std::time::Instant::now();
                let ok = std::process::Command::new(&warm).arg("-V").output().is_ok_and(|o| o.status.success());
                eprintln!("amux-server: verdict=terminal_program_warm ok={ok} ms={}", t.elapsed().as_millis());
            });
        }
        // tracing is not up yet; launchd keeps stderr. `tmux` then means whatever is on PATH.
        Err(error) => eprintln!("amux-server: verdict=terminal_program_install_failed error={error}"),
    }
}

fn install(home: &Path) -> std::io::Result<PathBuf> {
    let program = crate::tool_host::install_program(home)?;
    link(&shim_dir(home), &program)?;
    Ok(program)
}

/// `DIR/tmux`, pointing at the program. Renamed into place: a shell may be running it.
pub fn link(dir: &Path, program: &Path) -> std::io::Result<()> {
    let to = dir.join("tmux");
    if std::fs::read_link(&to).is_ok_and(|p| p == program) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".tmux.{}", std::process::id()));
    ::rmux::remove(&tmp);
    std::os::unix::fs::symlink(program, &tmp)?;
    std::fs::rename(&tmp, &to)
}

pub fn program(home: &Path) -> PathBuf {
    home.join("bin").join(crate::tool_host::RUNNER)
}

fn dir() -> PathBuf {
    front::folder(None, None, &front::environment())
}

/// Where this terminal (a tmux session name) answers.
pub fn socket(session: &str) -> PathBuf {
    ::rmux::socket(&dir(), session)
}

/// Whether this terminal (a tmux session name) is one of ours, now.
pub fn hosts(session: &str) -> bool {
    active() && std::os::unix::net::UnixStream::connect(::rmux::socket(&dir(), session)).is_ok()
}

/// A process that hosts a terminal, for what macOS records about it.
pub fn any_host() -> Option<u32> {
    let d = dir();
    ::rmux::names(&d).first().and_then(|n| {
        let (_, b) = ::rmux::call(&d, n, &["display-message", "-p", "#{pid}"], Duration::from_secs(2)).ok()?;
        String::from_utf8_lossy(&b).trim().parse().ok()
    })
}

fn output(o: front::Out) -> Output {
    use std::os::unix::process::ExitStatusExt;
    Output { status: std::process::ExitStatus::from_raw((o.code as i32) << 8), stdout: o.out, stderr: o.err }
}

/// `tmux args`, answered here. None when it took longer than `timeout`.
pub async fn run(args: &[&str], timeout: Duration) -> Option<Output> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let work = tokio::task::spawn_blocking(move || output(front::run(&args, &front::environment(), &mut Vec::new)));
    tokio::time::timeout(timeout, work).await.ok()?.ok()
}

/// Bring a stopped worker's terminal over from the tmux server that had it.
pub async fn adopt(session: &str) {
    if !active() {
        return;
    }
    let s = session.to_string();
    let t = std::time::Instant::now();
    if tokio::task::spawn_blocking(move || front::old::adopt(&dir(), &s)).await.unwrap_or(false) {
        tracing::info!(session, ms = t.elapsed().as_millis() as u64, measured = true, n_considered = 1, verdict = "terminal_moved_from_tmux",
            "a worker's terminal came over from tmux with its text");
    }
}

/// Turned on for the cutover: idle workers still in tmux are restarted here.
pub const MOVE_KEY: &str = "AMUX_RMUX_MOVE_IDLE";
const MOVE_IDLE_MIN: i64 = 5;

/// Move one idle worker out of tmux, by the checks that guard the owner's own
/// "stop idle workers" (idle_reaper): never one that works, waits, holds a job, a
/// queued message, unsent text or a wake-up, or is open on a screen. Isolated,
/// pinned and orchestrator workers move too. It resumes its conversation, with its
/// terminal's text. One per pass, and none while one that was stopped to move has
/// not started: a start that keeps failing costs one worker's wait.
async fn move_one(state: &crate::api::AppState) {
    use crate::api::session_verbs as sv;
    use crate::runtime_jobs::idle_reaper as idle;
    // On disk, so a server that restarted in between finishes the move.
    let stranded = tokio::task::spawn_blocking(|| {
        let started = |n: &String| ["CC_ARCHIVED", "CC_PAUSED"].iter().all(|k| sv::parse_env(n).get(k) != Some("1"));
        sv::all_lane_names().into_iter().filter(started).find(|n| sv::idle_stopped_at(n) > 0 && sv::load_meta(n).get("idle_stop_reason").and_then(|r| r.as_str()) == Some(idle::MOVING))
    }).await.unwrap_or_default();
    if let Some(name) = stranded {
        let (ok, detail) = sv::start_session_as("rmux-move", state, &name, "", false).await;
        tracing::warn!(session = %name, ok, %detail, measured = true, n_considered = 1, verdict = "rmux_move_finished", "a worker stopped to move to rmux was started again");
        return;
    }
    if !crate::api::session_verbs::env_flag_on(crate::environment::process(MOVE_KEY).as_deref()) {
        return;
    }
    let there = tokio::task::spawn_blocking(|| front::old::tmux().map(front::old::names).unwrap_or_default()).await.unwrap_or_default();
    if !there.iter().any(|n| n.starts_with("amux-")) {
        return;
    }
    let mut all = idle::survey(state).await.unwrap_or_default();
    all.sort_by_key(|c| std::cmp::Reverse(c.idle_s));
    for c in all {
        if !idle::may_move(&c, MOVE_IDLE_MIN) || !there.contains(&format!("amux-{}", c.name)) {
            continue;
        }
        match idle::stop_one(state, &c.name, idle::Why::Move, MOVE_IDLE_MIN).await {
            Ok(_) => {
                let (ok, detail) = crate::api::session_verbs::start_session_as("rmux-move", state, &c.name, "", false).await;
                tracing::warn!(session = %c.name, ok, %detail, left = there.len(), measured = true, n_considered = there.len(), verdict = "worker_moved_to_rmux",
                    "an idle worker was restarted out of tmux and resumed");
                return;
            }
            Err(hold) => tracing::info!(session = %c.name, %hold, measured = true, n_considered = 1, verdict = "rmux_move_held", "a worker stays in tmux for now"),
        }
    }
}

/// Restarts of one worker within an hour before it is left for a person.
const MAX_RESTARTS: usize = 3;

/// Start the workers whose terminal died without being closed.
async fn recover(state: &crate::api::AppState, past: &mut std::collections::HashMap<String, Vec<std::time::Instant>>) {
    let d = dir();
    let lost = { let d = d.clone(); tokio::task::spawn_blocking(move || ::rmux::crashed(&d)).await.unwrap_or_default() };
    for session in lost {
        let stamp = std::fs::metadata(::rmux::record(&d, &session)).and_then(|m| m.modified()).ok();
        ::rmux::forget(&d, &session);
        // After a reboot every record is left behind, and the boot job starts the fleet.
        let booted = crate::boot_time();
        if stamp.zip(booted).is_some_and(|(s, b)| s < b) {
            continue;
        }
        let Some(name) = session.strip_prefix("amux-").map(str::to_string) else { continue };
        let tries = past.entry(name.clone()).or_default();
        tries.retain(|t| t.elapsed() < Duration::from_secs(3600));
        let held = tries.len() >= MAX_RESTARTS;
        tracing::warn!(session = %name, held, restarts = tries.len(), measured = true, n_considered = 1, verdict = "terminal_host_lost",
            "a worker's terminal ended without being closed; the worker is started again unless it keeps happening");
        if held || !crate::api::session_verbs::has_config(&name) {
            continue;
        }
        tries.push(std::time::Instant::now());
        let (ok, detail) = crate::api::session_verbs::start_session_as("terminal-recovery", state, &name, "", false).await;
        tracing::warn!(session = %name, ok, %detail, measured = true, n_considered = 1, verdict = "terminal_host_recovered", "a worker whose terminal ended was started again");
    }
}

pub fn spawn(state: crate::api::AppState) -> crate::runtime_jobs::PeriodicTask {
    let past = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    crate::runtime_jobs::spawn_periodic(crate::runtime_jobs::registry::ids::TERMINAL_RECOVERY, 15, move || {
        let (state, past) = (state.clone(), past.clone());
        async move {
            if active() {
                recover(&state, &mut *past.lock().await).await;
                move_one(&state).await;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_link_is_replaced_in_place_and_left_alone_when_right() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        link(d.path(), &a).unwrap();
        link(d.path(), &b).unwrap();
        link(d.path(), &b).unwrap();
        assert_eq!(std::fs::read_link(d.path().join("tmux")).unwrap(), b);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1, "no temporary is left");
    }
}
