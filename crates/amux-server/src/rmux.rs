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
    let bare = home.join("bin").join(crate::tool_host::RUNNER);
    crate::mac_app::current_program(home, &bare).unwrap_or(bare)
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

/// A worker whose turn the machine's restart ended, kept in `run/cut-off` until it is told
/// or has gone on. `amux start-all` starts the ones named there first.
#[derive(Clone, Debug, PartialEq)]
struct CutOff { name: String, at: i64, then: Then }

#[derive(Clone, Copy, Debug, PartialEq)]
enum Then { Waiting, Told, WentOn, NotBack }

const THEN: [(&str, Then); 4] = [("waiting", Then::Waiting), ("told", Then::Told), ("went-on", Then::WentOn), ("not-back", Then::NotBack)];
/// How long after a restart a worker that was cut off may take to come back before it is named.
const BACK_WITHIN: i64 = 15 * 60;

fn cut_off_file(home: &Path) -> PathBuf { home.join("run").join("cut-off") }

fn cut_offs(home: &Path) -> Vec<CutOff> {
    std::fs::read_to_string(cut_off_file(home)).unwrap_or_default().lines().filter_map(|l| {
        let mut f = l.split('\t');
        let (name, at, then) = (f.next()?.to_string(), f.next()?.parse().ok()?, f.next()?);
        Some(CutOff { name, at, then: THEN.iter().find(|t| t.0 == then)?.1 })
    }).collect()
}

fn keep_cut_offs(home: &Path, all: &[CutOff]) {
    let text: String = all.iter().map(|c| format!("{}\t{}\t{}\n", c.name, c.at, THEN.iter().find(|t| t.1 == c.then).map_or("waiting", |t| t.0))).collect();
    let to = cut_off_file(home);
    let tmp = to.with_extension("new");
    if let Err(error) = std::fs::create_dir_all(home.join("run")).and_then(|()| std::fs::write(&tmp, text)).and_then(|()| std::fs::rename(&tmp, &to)) {
        tracing::error!(%error, measured = true, n_considered = all.len(), verdict = "cut_off_not_saved", "which workers the restart cut off could not be written down");
    }
}

/// The last thing a worker's CLI reported: whether it was in a turn, and when.
fn last_report(conn: &rusqlite::Connection, name: &str) -> Option<(bool, i64)> {
    let r = crate::api::native_status::history(conn, name).into_iter().next()?;
    Some((r["state"].as_str() == Some("active"), r["ts"].as_f64()? as i64))
}

/// What becomes of a worker that was cut off, from what is seen of it now.
fn then(c: &CutOff, booted: i64, now: i64, up: bool, last: Option<(bool, i64)>) -> Then {
    match c.then {
        Then::Told | Then::WentOn => c.then,
        // Somebody wrote to it, or it resumed by itself.
        _ if last.is_some_and(|(active, at)| active && at > booted) => Then::WentOn,
        _ if up => Then::Told,
        _ if now - booted > BACK_WITHIN => Then::NotBack,
        _ => c.then,
    }
}

/// Tell each worker the restart cut off that it was, once it is back.
async fn tell_cut_off(state: &crate::api::AppState) {
    use crate::api::session_verbs as sv;
    let home = crate::config::amux_home();
    let all = cut_offs(&home);
    let secs = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let (Some(booted), now) = (crate::boot_time().map(secs), secs(std::time::SystemTime::now())) else { return };
    if !all.iter().any(|c| matches!(c.then, Then::Waiting | Then::NotBack)) { return }
    let names: Vec<String> = all.iter().map(|c| c.name.clone()).collect();
    let last: Vec<Option<(bool, i64)>> = match state.store.read_async(move |c| Ok(names.iter().map(|n| last_report(c, n)).collect())).await {
        Ok(l) => l,
        // Not known is not idle: asked again on the next pass.
        Err(error) => { tracing::warn!(%error, measured = false, n_considered = all.len(), verdict = "cut_off_unmeasured", "what the cut off workers do now could not be read"); return }
    };
    let mut next = all.clone();
    for (c, last) in next.iter_mut().zip(last) {
        let was = c.then;
        let to = then(c, booted, now, hosts(&format!("amux-{}", c.name)), last);
        if to == was { continue }
        // The start already told it, with what it lost (`restart_resume`): one message.
        if to == Then::Told && crate::api::restart_resume::spoke_since(state, &c.name, booted as f64).await {
            c.then = to;
            tracing::info!(session = %c.name, measured = true, n_considered = 1, verdict = "cut_off_told_by_restart_resume",
                "a worker the restart cut off was already told by its start; no second message");
            continue;
        }
        if to == Then::Told {
            let clock = |t: i64| chrono::DateTime::from_timestamp(t, 0).map_or(String::new(), |d| d.with_timezone(&chrono::Local).format("%H:%M").to_string());
            let text = format!("The machine restarted at {} and cut off your turn; your last action was at {}. A command, a commit or a push from just before may be half done: check, then go on from there. If nothing was left to do, say so in one line.", clock(booted), clock(c.at));
            if let Err(why) = sv::steer_enqueue(state, &c.name, &text, "cut-off", "").await {
                tracing::warn!(session = %c.name, why, measured = true, n_considered = 1, verdict = "cut_off_not_told", "a worker the restart cut off could not be told");
                continue;
            }
        }
        c.then = to;
        tracing::info!(session = %c.name, then = ?to, measured = true, n_considered = 1, verdict = "worker_after_restart", "a worker whose turn the restart ended: told, gone on by itself, or not back");
    }
    if next != all { keep_cut_offs(&home, &next); }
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

/// After a restart: write down which of the workers that ran were in the middle of a turn.
async fn note_cut_off(state: &crate::api::AppState, ran: Vec<String>) {
    use crate::api::session_verbs as sv;
    let n = ran.len();
    let found = state.store.read_async(move |c| {
        Ok(ran.into_iter().filter_map(|name| {
            let (active, at) = last_report(c, &name)?;
            // An isolated worker gets no message of amux's own.
            let env = sv::parse_env(&name);
            let on = |k: &str| env.get(k) == Some("1");
            (active && sv::has_config(&name) && !on("CC_ISOLATED") && !on("CC_ARCHIVED") && !on("CC_PAUSED")).then_some(CutOff { name, at, then: Then::Waiting })
        }).collect::<Vec<_>>())
    }).await;
    match found {
        Ok(all) => {
            tracing::warn!(ran = n, cut_off = all.len(), measured = true, n_considered = n, verdict = "workers_cut_off_by_restart", "the machine restarted; these workers were in the middle of a turn");
            keep_cut_offs(&crate::config::amux_home(), &all);
        }
        Err(error) => tracing::warn!(%error, measured = false, n_considered = n, verdict = "cut_off_unmeasured", "which workers the restart cut off could not be read"),
    }
}

/// Off with 0: a terminal then keeps the program it began with until its worker restarts.
pub const UPDATE_KEY: &str = "AMUX_RMUX_UPDATE";
/// Terminals updated in one pass, once the first of a build has proved it.
const PER_PASS: usize = 5;
const LOOK_EVERY: Duration = Duration::from_secs(60);

/// What one terminal says about itself.
#[derive(Clone, Debug, Default, PartialEq)]
struct Terminal { name: String, answers: bool, build: String, worker_pid: String, viewers: u32, activity: u64 }

/// Where the update of the fleet's terminals to the installed program stands.
#[derive(Clone, Debug, Default)]
pub struct Updates {
    build: String,
    /// The first terminal given this build, and its worker, until it is seen well.
    trial: Option<(String, String)>,
    proved: bool,
    stopped: Option<String>,
    held: std::collections::BTreeMap<String, String>,
    silent: std::collections::BTreeMap<String, u32>,
    looked: Option<std::time::Instant>,
    seen: Vec<Terminal>,
}

static UPDATES: std::sync::Mutex<Option<Updates>> = std::sync::Mutex::new(None);

fn look(d: &Path) -> Vec<Terminal> {
    // Asked together: one that does not answer costs its own wait.
    std::thread::scope(|s| {
        let asked: Vec<_> = ::rmux::living(d).into_iter().map(|name| s.spawn(move || {
            let got = ::rmux::call(d, &name, &["display-message", "-p", "#{host_build}|#{pane_pid}|#{session_attached}|#{session_activity}"], Duration::from_secs(4));
            let Ok((0, b)) = got else { return Terminal { name, ..Default::default() } };
            let text = String::from_utf8_lossy(&b).trim().to_string();
            let mut f = text.split('|').map(str::to_string);
            let mut next = || f.next().unwrap_or_default();
            Terminal { name, answers: true, build: next(), worker_pid: next(), viewers: next().parse().unwrap_or(0), activity: next().parse().unwrap_or(0) }
        })).collect();
        asked.into_iter().filter_map(|t| t.join().ok()).collect()
    })
}

impl Updates {
    /// What a look says about the terminal tried first, and which ones are next.
    fn next(&mut self, now: &str, seen: Vec<Terminal>) -> Vec<Terminal> {
        if self.build != now {
            *self = Updates { build: now.into(), silent: std::mem::take(&mut self.silent), ..Default::default() };
        }
        for t in &seen {
            let n = self.silent.entry(t.name.clone()).or_default();
            *n = if t.answers { 0 } else { *n + 1 };
        }
        self.silent.retain(|n, _| seen.iter().any(|t| t.name == *n));
        if let Some((name, pid)) = self.trial.take() {
            match seen.iter().find(|t| t.name == name) {
                Some(t) if t.answers && t.build == now && t.worker_pid == pid => self.proved = true,
                // Its worker was stopped meanwhile: another one is tried.
                None => {}
                Some(t) => self.stopped = Some(format!("{name} did not come back as it was: {t:?}")),
            }
        }
        // A terminal from before this could be done names no build: its worker's next start is its update.
        let mut old: Vec<Terminal> = seen.iter().filter(|t| t.answers && !t.build.is_empty() && t.build != now).cloned().collect();
        self.held.retain(|n, _| old.iter().any(|t| t.name == *n));
        for t in old.iter().filter(|t| t.viewers > 0) { self.held.insert(t.name.clone(), "someone is attached".into()); }
        self.seen = seen;
        old.retain(|t| t.viewers == 0);
        // The quietest first, so the one tried is the one least in use.
        old.sort_by_key(|t| t.activity);
        old.truncate(if self.stopped.is_some() { 0 } else if self.proved { PER_PASS } else { 1 });
        old
    }

    fn view(&self) -> serde_json::Value {
        let n = |f: &dyn Fn(&&Terminal) -> bool| self.seen.iter().filter(f).count();
        serde_json::json!({
            "measured": self.looked.is_some(), "as_of_s": self.looked.map(|t| t.elapsed().as_secs()), "total": self.seen.len(), "build": self.build,
            "current": n(&|t| t.answers && t.build == self.build),
            "updating": n(&|t| t.answers && !t.build.is_empty() && t.build != self.build),
            "current_after_worker_restart": n(&|t| t.answers && t.build.is_empty()),
            "held": self.held, "stopped": self.stopped,
            "not_answering": self.silent.iter().filter(|(_, n)| **n > 1).map(|(n, _)| n).collect::<Vec<_>>(),
        })
    }
}

/// The fleet's terminals and the program each runs, for `/api/resources`.
pub fn terminals() -> serde_json::Value {
    let mut v = terminals_now();
    let named = |t: Then| cut_offs(&crate::config::amux_home()).into_iter().filter(|c| c.then == t).map(|c| c.name).collect::<Vec<_>>();
    v["not_back_after_restart"] = named(Then::NotBack).into();
    v
}

fn terminals_now() -> serde_json::Value {
    UPDATES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or_else(|| serde_json::json!({"measured": false, "why_unmeasured": "no terminal has been looked at yet"}), Updates::view)
}

/// Give running terminals the program this server installed, under their workers
/// (`rmux::handover`), so a fix reaches a worker that never restarts. One is tried first;
/// if it does not come back with the same worker, no other is touched until the next build.
fn update_terminals(home: &Path) {
    let mut slot = UPDATES.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
    let exe = program(home);
    let Some(now) = ::rmux::handover::build(&exe) else { return };
    let due = slot.looked.is_none_or(|t| t.elapsed() >= LOOK_EVERY) || slot.build != now || slot.trial.is_some();
    if !due { return }
    let d = dir();
    let (was_silent, was_stopped, was_proved) = (slot.silent.clone(), slot.stopped.is_some(), slot.proved && slot.build == now);
    let next = slot.next(&now, look(&d));
    slot.looked = Some(std::time::Instant::now());
    for (name, n) in &slot.silent {
        if *n == 2 { tracing::warn!(session = %name, measured = true, n_considered = slot.seen.len(), verdict = "terminal_not_answering", "a terminal's process runs and does not answer; its worker may be fine but cannot be read or typed to"); }
        if *n == 0 && was_silent.get(name).is_some_and(|b| *b > 1) { tracing::info!(session = %name, measured = true, n_considered = slot.seen.len(), verdict = "terminal_answers_again", "a terminal answers again"); }
    }
    if slot.proved && !was_proved { tracing::info!(build = %now, measured = true, n_considered = slot.seen.len(), verdict = "terminal_program_proved", "the first terminal on this build is as it was; the others follow"); }
    if let (Some(why), false) = (&slot.stopped, was_stopped) {
        tracing::error!(build = %now, %why, measured = true, n_considered = slot.seen.len(), verdict = "terminal_update_stopped", "a terminal was not right after its update; no other is updated to this build");
    }
    if crate::environment::process(UPDATE_KEY).as_deref().map(str::trim) != Some("0") {
        for t in next {
            let at = std::time::Instant::now();
            match ::rmux::update(&d, &t.name, &exe) {
                Ok((0, _)) => {
                    slot.held.remove(&t.name);
                    if let Some(s) = slot.seen.iter_mut().find(|s| s.name == t.name) { s.build = now.clone(); }
                    tracing::info!(session = %t.name, from = %t.build, to = %now, ms = at.elapsed().as_millis() as u64, measured = true, n_considered = 1, verdict = "terminal_updated", "a running terminal was given the new program; its worker went on");
                    if !slot.proved { slot.trial = Some((t.name.clone(), t.worker_pid.clone())); }
                }
                Ok((_, why)) => {
                    let why = String::from_utf8_lossy(&why).into_owned();
                    if slot.held.insert(t.name.clone(), why.clone()).as_ref() != Some(&why) {
                        tracing::info!(session = %t.name, %why, measured = true, n_considered = 1, verdict = "terminal_update_held", "a terminal keeps its program for now; nothing in it changed");
                    }
                }
                // It was asked and did not say: looked at again before any other is asked.
                Err(e) => {
                    tracing::warn!(session = %t.name, error = %e, measured = false, n_considered = 1, verdict = "terminal_update_unanswered", "a terminal did not say whether it was updated; it is looked at before any other");
                    slot.proved = false;
                    slot.trial = Some((t.name.clone(), t.worker_pid.clone()));
                    break;
                }
            }
        }
    }
    *UPDATES.lock().unwrap_or_else(|e| e.into_inner()) = Some(slot);
}

/// The terminals that ran when the machine went down, and their records cleared. By the
/// record's age: a process number of before the restart can be anyone's now. Called before
/// the server listens, so no worker has been started over its own record yet.
fn ran_before_boot(d: &Path, booted: Option<std::time::SystemTime>) -> Vec<String> {
    let Some(booted) = booted else { return vec![] };
    let ran: Vec<String> = ::rmux::recorded(d).into_iter()
        .filter(|n| std::fs::metadata(::rmux::record(d, n)).and_then(|m| m.modified()).is_ok_and(|t| t < booted)).collect();
    for n in &ran {
        for file in [::rmux::record(d, n), ::rmux::socket(d, n)] { ::rmux::remove(file); }
    }
    ran.into_iter().filter_map(|n| n.strip_prefix("amux-").map(str::to_string)).collect()
}

pub fn spawn(state: crate::api::AppState) -> crate::runtime_jobs::PeriodicTask {
    let ran = if active() { ran_before_boot(&dir(), crate::boot_time()) } else { vec![] };
    if !ran.is_empty() {
        let state = state.clone();
        tokio::spawn(async move { note_cut_off(&state, ran).await });
    }
    let past = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    crate::runtime_jobs::spawn_periodic(crate::runtime_jobs::registry::ids::TERMINAL_RECOVERY, 15, move || {
        let (state, past) = (state.clone(), past.clone());
        async move {
            if active() {
                recover(&state, &mut *past.lock().await).await;
                tell_cut_off(&state).await;
                move_one(&state).await;
                let home = crate::config::amux_home();
                if let Err(e) = tokio::task::spawn_blocking(move || update_terminals(&home)).await {
                    tracing::error!(error = %e, measured = false, n_considered = 0, verdict = "terminal_update_failed", "the terminals could not be looked at");
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(name: &str, build: &str, activity: u64) -> Terminal {
        Terminal { name: name.into(), answers: true, build: build.into(), worker_pid: format!("{name}-pid"), viewers: 0, activity }
    }

    #[test]
    fn what_ran_before_the_restart_is_told_by_its_records_age() {
        let d = tempfile::tempdir().unwrap();
        let put = |n: &str, age: u64| {
            // This process's own number: alive, and not a terminal.
            let p = ::rmux::record(d.path(), n);
            std::fs::write(&p, format!("{} {n}\n\n", std::process::id())).unwrap();
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(age)).unwrap();
        };
        put("amux-old", 500);
        put("amux-new", 1);
        put("other", 500);
        let boot = std::time::SystemTime::now() - Duration::from_secs(100);
        assert!(ran_before_boot(d.path(), None).is_empty(), "an unknown boot time clears nothing");
        assert_eq!(ran_before_boot(d.path(), Some(boot)), ["old"]);
        assert_eq!(::rmux::recorded(d.path()), ["amux-new"]);
    }

    #[test]
    fn a_worker_the_restart_cut_off_is_told_once_or_named() {
        let c = |then| CutOff { name: "w".into(), at: 90, then };
        let (boot, soon, late) = (100, 200, 100 + BACK_WITHIN + 1);
        assert_eq!(then(&c(Then::Waiting), boot, soon, false, Some((true, 90))), Then::Waiting, "not up yet");
        assert_eq!(then(&c(Then::Waiting), boot, soon, true, Some((true, 90))), Then::Told);
        assert_eq!(then(&c(Then::Waiting), boot, soon, true, Some((true, 150))), Then::WentOn, "it works already");
        assert_eq!(then(&c(Then::Told), boot, late, false, None), Then::Told, "once");
        assert_eq!(then(&c(Then::Waiting), boot, late, false, None), Then::NotBack);
        assert_eq!(then(&c(Then::NotBack), boot, late, true, None), Then::Told, "it came late");
        let d = tempfile::tempdir().unwrap();
        let all: Vec<CutOff> = THEN.iter().map(|t| c(t.1)).collect();
        keep_cut_offs(d.path(), &all);
        assert_eq!(cut_offs(d.path()), all);
    }

    #[test]
    fn one_terminal_is_tried_before_the_rest_and_a_bad_one_stops_it() {
        let all = |b: &str| vec![seen("busy", b, 9), seen("quiet", b, 1), seen("before", "", 0), Terminal { viewers: 1, ..seen("watched", b, 0) }];
        let mut u = Updates::default();
        let next = u.next("new", all("old"));
        assert_eq!(next.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["quiet"], "the quietest, alone; never one with no build or a viewer");
        u.trial = Some(("quiet".into(), "quiet-pid".into()));
        let mut after = all("old");
        after[1].build = "new".into();
        assert_eq!(u.next("new", after.clone()).iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["busy"]);
        assert!(u.proved);
        assert_eq!(u.view()["held"]["watched"], "someone is attached");
        assert_eq!(u.view()["current_after_worker_restart"], 1);
        // Another build starts over. This time the worker is not the one it was.
        assert_eq!(u.next("newer", after.clone()).len(), 1);
        assert!(!u.proved);
        u.trial = Some(("quiet".into(), "quiet-pid".into()));
        after[1].worker_pid = "another".into();
        assert!(u.next("newer", after.clone()).is_empty(), "nothing else is touched");
        assert!(u.view()["stopped"].as_str().is_some_and(|s| s.contains("quiet")));
        assert!(u.next("newer", after.clone()).is_empty(), "and it stays so");
        assert_eq!(u.next("newest", after).len(), 1, "until the next build");
        // One that does not answer is named the second time.
        let silent = vec![Terminal { name: "stuck".into(), ..Default::default() }];
        assert!(u.next("newest", silent.clone()).is_empty());
        assert_eq!(u.view()["not_answering"].as_array().map(Vec::len), Some(0));
        u.next("newest", silent);
        assert_eq!(u.view()["not_answering"][0], "stuck");
    }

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
