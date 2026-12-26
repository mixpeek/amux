//! A worker's priority also decides how fast it spends model turns.
//!
//! Owner, 2026-12-25: deprioritizing a worker "should be the case for turns too
//! (reduce volume/throughput of token usage)", and "not all workers equally use
//! budget, resources, tokens, time". Measured that day: about 57% of the fleet's
//! spend was turns started by amux or by another worker, not by the owner.
//!
//! Two effects, both from `AMUX_WORKER_PRIORITY` ([`crate::tool_host`]):
//!
//! - **Fewer turns.** Automated and worker-to-worker messages for a slowed
//!   worker wait, then arrive together: the first starts a turn and the rest
//!   join it. One turn reads the context once, however many messages it answers.
//! - **Slower turns.** A Claude hook ([`HOOK`]) waits after each tool call. The
//!   waits are far under the prompt cache's lifetime, so they add no cache cost.
//!
//! `background` is always slowed. `low` and `normal` are slowed only while a
//! starred (`high`) worker is working, and more as the accounts' allowance runs
//! down to what the starred ones need ([`super::star_share`]). `high` never is.
//!
//! Slower, never stopped: every wait is short and ends by itself.
//! Never slowed: an isolated worker, which no hook or message rule of amux reaches (A9).
//! Never held: the owner's messages and answers, a `high` worker's messages, and
//! what a worker needs to keep running (a resume after a limit, a compaction).
//! For ten minutes after the owner writes to a worker its steps are not slowed.
//!
//! Everything fails open: a worker missing from the last reading is not slowed,
//! and the hook ignores a reading older than five minutes.
//! `AMUX_TURN_PACE=0` turns it off for a worker, a group or everyone.

use crate::api::session_verbs::EnvFile;
use crate::api::AppState;
use crate::tool_host::{priority_of, Priority};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const OFF_KEY: &str = "AMUX_TURN_PACE";
pub const STEP_KEY: &str = "AMUX_TURN_PACE_STEP_S";
pub const EVERY_KEY: &str = "AMUX_TURN_PACE_EVERY_S";

/// Longest wait after one step. Owner, 2026-12-25: "I dont want other workers to
/// stop, I want them to just be slower".
const STEP_MAX_S: u64 = 60;
/// Longest an idle worker waits for its next batch, however tight the allowance.
const TIGHT_EVERY_S: u64 = 15 * 60;
/// Longest time messages wait to be delivered together.
const EVERY_MAX_S: u64 = 4 * 3600;
/// Once the first held message goes out, the others may follow for this long.
const WINDOW_S: f64 = 180.0;
/// A `high` worker counts as working this long after its last active report, so
/// `low` workers do not speed up and slow down between its turns.
const HIGH_LINGER_S: f64 = 600.0;
/// The owner's message exempts a worker's steps for this long.
const OWNER_EXEMPT_S: f64 = 600.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Pace {
    /// Seconds waited after each tool call.
    pub step_s: u64,
    /// Seconds between deliveries of held messages.
    pub every_s: u64,
}

/// The pace a priority asks for, before knowing whether it applies now.
pub fn pace_of(p: Priority) -> Option<Pace> {
    match p {
        Priority::High => None,
        Priority::Normal | Priority::Low => Some(Pace { step_s: 10, every_s: 5 * 60 }),
        Priority::Background => Some(Pace { step_s: 30, every_s: 15 * 60 }),
    }
}

/// Everyone gives way to a `high` worker that is working.
fn applies(p: Priority, high_busy: bool) -> bool {
    p == Priority::Background || (p != Priority::High && high_busy)
}

/// A pace between its own and the slowest one, by how tight the allowance is.
fn tighten(p: Pace, tight: f64) -> Pace {
    let to = |from: u64, max: u64| from + (max.saturating_sub(from) as f64 * tight.clamp(0.0, 1.0)).round() as u64;
    Pace { step_s: to(p.step_s, STEP_MAX_S), every_s: to(p.every_s, TIGHT_EVERY_S) }
}

fn own_env(home: &Path, worker: &str) -> EnvFile {
    EnvFile::load(&home.join("sessions").join(format!("{worker}.env")))
}

fn isolated(home: &Path, worker: &str) -> bool {
    crate::api::session_verbs::env_flag_on(own_env(home, worker).get("CC_ISOLATED"))
}

/// The wait after a step is a Claude hook; another CLI gets the message half only.
fn steps(home: &Path, worker: &str) -> bool {
    crate::api::session_verbs::provider_of(&own_env(home, worker)) == "claude"
}

/// `worker`'s configured pace, with its scoped overrides. None when never slowed.
fn configured(home: &Path, worker: &str) -> Option<(Priority, Pace)> {
    let get = |k: &str| crate::api::session_verbs::scoped_setting_in(home, worker, k).map(|v| v.trim().to_ascii_lowercase());
    if matches!(get(OFF_KEY).as_deref(), Some("0" | "off" | "false" | "no")) {
        return None;
    }
    if isolated(home, worker) {
        return None;
    }
    let p = priority_of(home, worker);
    let base = pace_of(p)?;
    let num = |k: &str, default: u64, max: u64| get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(default).min(max);
    Some((p, Pace { step_s: num(STEP_KEY, base.step_s, STEP_MAX_S), every_s: num(EVERY_KEY, base.every_s, EVERY_MAX_S) }))
}

/// Producers whose messages start work that can wait. A guard not named here is
/// delivered as before: an owner's answer (`needs-input:`), a picker answer, a
/// resume after a usage limit and a compaction must never wait.
const HELD_GUARDS: &[&str] = &[
    "accountability", "board-drive", "board-groom", "browser-reaper", "commit-nudge", "decision-digest",
    "deferred-automation", "deploy-wake", "goal:", "memory-dream", "sched-disabled:", "sched-failure:", "sched:",
    "scoped-context", "signal-subscription", "sub:",
];

/// May this message wait? `sender` is the worker that wrote it, "" for the owner
/// or an automated producer, which `guard` names.
fn can_wait(guard: &str, sender: &str) -> bool {
    if !guard.is_empty() {
        return HELD_GUARDS.iter().any(|g| guard == *g || (g.ends_with(':') && guard.starts_with(g)));
    }
    !sender.is_empty() && sender != "owner"
}

#[derive(Debug, PartialEq)]
enum Gate {
    Open,
    /// Seconds until held messages may go.
    Held(f64),
}

fn gate(now: f64, last_release: f64, every_s: u64) -> Gate {
    let since = now - last_release;
    if since < WINDOW_S || since >= every_s as f64 { Gate::Open } else { Gate::Held(every_s as f64 - since) }
}

fn paced() -> &'static Mutex<BTreeMap<String, Pace>> {
    static P: OnceLock<Mutex<BTreeMap<String, Pace>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

fn pace_now(worker: &str) -> Option<Pace> {
    paced().lock().unwrap_or_else(|e| e.into_inner()).get(worker).copied()
}

fn dir(home: &Path) -> PathBuf {
    home.join("run").join("turn-pace")
}

/// When held messages last went out: a file's mtime, so a deploy does not reset it.
fn last_release(home: &Path, worker: &str) -> f64 {
    at(home, worker, "released")
}

/// When the hook last waited for this worker; 0 when never.
fn last_wait(home: &Path, worker: &str) -> f64 {
    at(home, worker, "waited")
}

fn at(home: &Path, worker: &str, what: &str) -> f64 {
    std::fs::metadata(dir(home).join(format!("{worker}.{what}"))).and_then(|m| m.modified()).ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64())
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Start of the reason a held message shows wherever a queue explains itself.
pub const HELD_REASON: &str = "held for a lower-priority worker";

/// Why this message waits, or None when it may go now.
pub fn hold(worker: &str, guard: &str, sender: &str) -> Option<String> {
    let pace = pace_now(worker)?;
    if !can_wait(guard, sender) {
        return None;
    }
    let home = crate::config::amux_home();
    if !sender.is_empty() && (crate::api::session_verbs::speaks_for_owner(sender) || priority_of(&home, sender) == Priority::High) {
        return None;
    }
    match gate(now(), last_release(&home, worker), pace.every_s) {
        Gate::Open => None,
        Gate::Held(left) => Some(format!("{HELD_REASON}; delivers with its other messages in about {} min", (left / 60.0).ceil() as i64)),
    }
}

/// A message went out. The first one that could have waited opens the window the
/// rest follow in, and starts the next wait.
pub fn delivered(worker: &str, guard: &str, sender: &str) {
    let Some(pace) = pace_now(worker) else { return };
    let home = crate::config::amux_home();
    if !can_wait(guard, sender) || now() - last_release(&home, worker) < pace.every_s as f64 {
        return;
    }
    if let Err(error) = write(&dir(&home).join(format!("{worker}.released")), b"") {
        tracing::warn!(worker, %error, verdict = "turn_pace_release_unrecorded", "messages for this worker are not held until this can be written");
    }
    tracing::info!(worker, guard, sender, every_s = pace.every_s, measured = true, n_considered = 1,
        verdict = "turn_pace_released", "a lower-priority worker's waiting messages go out together now");
}

/// Should this message join the turn its batch just started, instead of waiting
/// for a boundary and starting a turn of its own?
pub fn joins_batch(worker: &str, guard: &str, sender: &str, queued_at: f64) -> bool {
    if pace_now(worker).is_none() || !can_wait(guard, sender) {
        return false;
    }
    let released = last_release(&crate::config::amux_home(), worker);
    queued_at <= released && now() - released < WINDOW_S
}

fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = tempfile::NamedTempFile::new_in(parent)?;
    std::fs::write(tmp.path(), bytes)?;
    tmp.persist(path).map(|_| ()).map_err(|e| e.error)
}

/// Decide every running worker's pace. Called by the worker-resources tick.
pub fn refresh(state: &AppState, workers: &[String]) {
    let home = crate::config::amux_home();
    static HIGH_AT: Mutex<f64> = Mutex::new(0.0);
    let working = workers.iter().find(|w| priority_of(&home, w) == Priority::High
        && crate::api::session_verbs::lane_report(state, w).is_some_and(|r| r.applies && r.state == "active"));
    let high_busy = {
        let mut at = HIGH_AT.lock().unwrap_or_else(|e| e.into_inner());
        if working.is_some() { *at = now(); }
        now() - *at < HIGH_LINGER_S
    };
    let split = super::star_share::share(&home) > 0;
    let starred: Vec<String> = workers.iter().filter(|w| priority_of(&home, w) == Priority::High).cloned().collect();
    let tight = if high_busy && split { super::star_share::refresh_tokens(state, &home, &starred) } else { 0.0 };
    let next: BTreeMap<String, Pace> = workers.iter()
        .filter_map(|w| configured(&home, w).filter(|(p, _)| applies(*p, high_busy && split)).map(|(_, pace)| (w.clone(), tighten(pace, tight))))
        .collect();
    let mut told = BTreeMap::new();
    for w in workers {
        let file = dir(&home).join(format!("{w}.step"));
        let step = next.get(w).map(|p| p.step_s).filter(|s| *s > 0 && steps(&home, w) && !owner_wrote_recently(state, w));
        told.extend(step.map(|s| (w.clone(), s)));
        let done = match step {
            // Rewritten every tick: its age is what tells the hook it is current.
            Some(s) => write(&file, format!("{s}\n").as_bytes()),
            None => std::fs::remove_file(&file).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }),
        };
        if let Err(error) = done {
            tracing::warn!(worker = %w, %error, verdict = "turn_pace_step_unwritten", "this worker's step pace could not be updated");
        }
    }
    check_waits(state, &home, &told);
    let mut cur = paced().lock().unwrap_or_else(|e| e.into_inner());
    if *cur != next {
        tracing::info!(slowed = next.len(), was = cur.len(), high_worker = working.map(String::as_str).unwrap_or(""), high_busy,
            measured = true, n_considered = workers.len(), verdict = "turn_pace_changed", "which workers spend turns slowly changed");
        *cur = next;
    }
}

/// A worker told to wait after its steps, and what has been seen of it since.
#[derive(Debug, Clone, Copy, Default)]
struct Told {
    since: f64,
    /// Readings in which it was working and had not waited yet.
    working: u32,
    warned: bool,
}

/// Readings (one each 30 s) a slowed worker may work without one wait: 20 minutes,
/// longer than most single commands.
const UNWAITED_READINGS: u32 = 40;

/// Did this reading show that a slowed worker is not waiting? True once per spell.
fn never_waits(t: &mut Told, waited_at: f64, working: bool) -> bool {
    if waited_at >= t.since {
        (t.working, t.warned) = (0, false);
        return false;
    }
    t.working += u32::from(working);
    let warn = t.working >= UNWAITED_READINGS && !t.warned;
    t.warned |= warn;
    warn
}

/// 2026-12-26: 45 workers were marked slowed while their hook never waited, and
/// only a look at the live processes showed it. This says so by itself.
fn check_waits(state: &AppState, home: &Path, told: &BTreeMap<String, u64>) {
    static TOLD: Mutex<BTreeMap<String, Told>> = Mutex::new(BTreeMap::new());
    let mut seen = TOLD.lock().unwrap_or_else(|e| e.into_inner());
    seen.retain(|w, _| told.contains_key(w));
    for (w, step_s) in told {
        let t = seen.entry(w.clone()).or_insert_with(|| Told { since: now(), ..Default::default() });
        let waited_at = last_wait(home, w);
        let working = waited_at < t.since && crate::api::session_verbs::lane_report(state, w).is_some_and(|r| r.applies && r.state == "active");
        if never_waits(t, waited_at, working) {
            tracing::warn!(worker = %w, step_s, told_s = (now() - t.since).round(), working_readings = t.working, measured = true, n_considered = told.len(),
                verdict = "turn_pace_never_waited", "a worker marked slowed has worked for 20 minutes and its hook has not waited once");
        }
    }
}

fn owner_wrote_recently(state: &AppState, worker: &str) -> bool {
    let since_ms = ((now() - OWNER_EXEMPT_S) * 1000.0) as i64;
    state.store.read().ok().and_then(|c| c.query_row(
        "SELECT EXISTS(SELECT 1 FROM cmd_history WHERE session=?1 AND ts>?2 AND type='user' AND source_kind='owner')",
        rusqlite::params![worker, since_ms], |r| r.get::<_, bool>(0)).ok()).unwrap_or(false)
}

/// What the worker's Resources section says about its turns.
pub fn describe(worker: &str) -> Value {
    let home = crate::config::amux_home();
    let set = configured(&home, worker);
    let waited = last_wait(&home, worker);
    json!({
        "isolated": isolated(&home, worker),
        "waited_at": (waited > 0.0).then_some(waited.round()),
        "slowed": set.is_some(),
        "slowed_now": pace_now(worker).is_some(),
        "only_while_high_works": set.is_some_and(|(p, _)| p != Priority::Background),
        "step_s": pace_now(worker).or(set.map(|(_, p)| p)).filter(|_| steps(&home, worker)).map(|p| p.step_s),
        "every_s": pace_now(worker).or(set.map(|(_, p)| p)).map(|p| p.every_s),
    })
}

// ---- files this ships ------------------------------------------------------

/// Runs after every tool call of every Claude on the host, so it is one shell
/// and no other process unless the worker is slowed.
pub const HOOK: &str = include_str!("../../../../scripts/hooks/turn-pace.sh");
/// `amux land` reads a worker's priority with this in any repository.
const PRIORITY_PY: &str = include_str!("../../../../scripts/worker_priority.py");
const HOOK_NAME: &str = "turn-pace.sh";
/// Seconds Claude gives the hook: more than [`STEP_MAX_S`], so it is never cut.
const HOOK_TIMEOUT_S: u64 = STEP_MAX_S + 30;

/// Put both files in the amux home when they are not this server's.
pub fn install(home: &Path) -> std::io::Result<()> {
    for (path, text) in [(home.join(HOOK_NAME), HOOK), (home.join("bin").join("worker_priority.py"), PRIORITY_PY)] {
        if std::fs::read(&path).ok().as_deref() != Some(text.as_bytes()) {
            write(&path, text.as_bytes())?;
        }
    }
    Ok(())
}

/// Add the hook to Claude's settings `data`. False when it was already right.
pub fn register(data: &mut Value, home: &Path) -> bool {
    let command = format!("sh {}", crate::api::native_status::sh_word(&home.join(HOOK_NAME).to_string_lossy()));
    let want = json!({"matcher": ".*", "hooks": [{"type": "command", "command": command, "timeout": HOOK_TIMEOUT_S}]});
    let ours = |g: &Value| g["hooks"].as_array().is_some_and(|hs| hs.iter().any(|h| h["command"].as_str().is_some_and(|c| c.contains(HOOK_NAME))));
    if !data.is_object() || !(data["hooks"].is_null() || data["hooks"].is_object()) {
        return false;
    }
    let have: Vec<Value> = data["hooks"]["PostToolUse"].as_array().cloned().unwrap_or_default();
    if have.iter().filter(|g| ours(g)).eq([&want]) {
        return false;
    }
    let mut groups: Vec<Value> = have.into_iter().filter(|g| !ours(g)).collect();
    groups.push(want);
    data["hooks"]["PostToolUse"] = json!(groups);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everyone_gives_way_only_to_a_working_starred_worker_and_background_always() {
        assert!(applies(Priority::Background, false) && applies(Priority::Background, true));
        for p in [Priority::Low, Priority::Normal] {
            assert!(!applies(p, false) && applies(p, true), "{p:?}");
        }
        assert!(pace_of(Priority::High).is_none() && !applies(Priority::High, true), "a starred worker is never slowed");
        let (low, bg) = (pace_of(Priority::Low).unwrap(), pace_of(Priority::Background).unwrap());
        assert!(bg.step_s > low.step_s && bg.every_s > low.every_s);
        assert!(bg.step_s <= STEP_MAX_S && STEP_MAX_S < 300, "a wait never outlives the prompt cache");
    }

    #[test]
    fn a_tight_allowance_slows_further_and_never_past_the_limit() {
        let low = pace_of(Priority::Low).unwrap();
        assert_eq!(tighten(low, 0.0), low);
        assert_eq!(tighten(low, 1.0), Pace { step_s: STEP_MAX_S, every_s: TIGHT_EVERY_S });
        assert_eq!(tighten(low, 9.0), tighten(low, 1.0));
        assert!(tighten(low, 0.5).step_s > low.step_s && tighten(low, 0.5).step_s < STEP_MAX_S);
        assert_eq!(tighten(Pace { step_s: 5, every_s: 7200 }, 1.0).every_s, 7200, "a longer wait the owner chose stays");
    }

    #[test]
    fn the_owner_and_what_keeps_a_worker_running_never_wait() {
        for (guard, sender) in [("", ""), ("", "owner"), ("needs-input:AF-1", ""), ("selector-answer", ""),
                                ("auto-resume:x", ""), ("auto-compact", ""), ("schedule-of-another-kind", "")] {
            assert!(!can_wait(guard, sender), "{guard:?} from {sender:?} must not wait");
        }
        for (guard, sender) in [("", "peer"), ("sched:SCHED-1", ""), ("goal:w", ""), ("signal-subscription", "peer"),
                                ("deferred-automation", "peer"), ("board-drive", ""), ("deploy-wake", "")] {
            assert!(can_wait(guard, sender), "{guard:?} from {sender:?} can wait");
        }
    }

    #[test]
    fn held_messages_go_out_together_and_then_wait_again() {
        let t = 1_000_000.0;
        assert_eq!(gate(t, 0.0, 900), Gate::Open, "nothing has gone out yet");
        assert_eq!(gate(t + 60.0, t, 900), Gate::Open, "the rest of the batch follows the first");
        assert_eq!(gate(t + 300.0, t, 900), Gate::Held(600.0));
        assert_eq!(gate(t + 900.0, t, 900), Gate::Open);
    }

    #[test]
    fn a_slowed_worker_that_works_and_never_waits_is_named_once() {
        let mut t = Told { since: 100.0, ..Default::default() };
        assert!((0..200).all(|_| !never_waits(&mut t, 0.0, false)), "an idle worker has nothing to wait after");
        let named = (0..200).filter(|_| never_waits(&mut t, 50.0, true)).count();
        assert_eq!(named, 1, "a wait from before it was told does not count, and it is named once");
        assert!(!never_waits(&mut t, 130.0, true));
        assert_eq!((t.working, t.warned), (0, false), "one wait clears it");
    }

    #[test]
    fn overrides_are_scoped_and_bounded_and_can_turn_it_off() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        std::fs::create_dir_all(h.join("sessions")).unwrap();
        std::fs::write(h.join("amux.env"), "AMUX_WORKER_PRIORITY=background\nAMUX_TURN_PACE_STEP_S=9999\n").unwrap();
        for (w, env) in [("plain", ""), ("own", "AMUX_TURN_PACE_STEP_S=5\nAMUX_TURN_PACE_EVERY_S=60\n"), ("off", "AMUX_TURN_PACE=0\n"), ("top", "AMUX_WORKER_PRIORITY=high\n"),
            ("sealed", "CC_ISOLATED=\"1\"\n"), ("codex", "CC_PROVIDER=codex\n")] {
            std::fs::write(h.join(format!("sessions/{w}.env")), env).unwrap();
        }
        assert_eq!(configured(h, "plain").unwrap().1.step_s, STEP_MAX_S);
        assert_eq!(configured(h, "own").unwrap().1, Pace { step_s: 5, every_s: 60 });
        assert!(configured(h, "off").is_none() && configured(h, "top").is_none());
        assert!(configured(h, "sealed").is_none(), "an isolated worker is never slowed (A9)");
        assert!(configured(h, "codex").is_some() && !steps(h, "codex") && steps(h, "plain"));
    }

    #[test]
    fn the_hook_is_registered_once_and_leaves_other_hooks_alone() {
        let home = Path::new("/home/a/.amux");
        let mut d = json!({"model": "opus", "hooks": {"PostToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo mine"}]}]}});
        assert!(register(&mut d, home));
        assert!(!register(&mut d, home), "a second pass changes nothing");
        let groups = d["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["hooks"][0]["command"], "echo mine");
        assert_eq!(groups[1]["hooks"][0]["command"], "sh /home/a/.amux/turn-pace.sh");
        assert!(register(&mut json!({}), home), "settings with no hooks get it too");
        assert!(!register(&mut json!([]), home), "settings amux cannot read are left alone");
    }

    /// The shipped script, run: it waits for a slowed worker and for nobody else.
    #[test]
    fn the_hook_waits_only_for_a_worker_with_a_current_pace() {
        let d = tempfile::tempdir().unwrap();
        install(d.path()).unwrap();
        let f = |w: &str| dir(d.path()).join(format!("{w}.step"));
        write(&f("slow"), b"2\n").unwrap();
        write(&f("odd"), b"2; touch x\n").unwrap();
        write(&f("stale"), b"2\n").unwrap();
        std::fs::File::options().write(true).open(f("stale")).unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(1200)).unwrap();
        let named_by = |var: &str, w: &str| {
            let t = std::time::Instant::now();
            let st = std::process::Command::new("sh").arg(d.path().join(HOOK_NAME)).env("AMUX_HOME", d.path())
                .env_remove("AMUX_SESSION").env(var, w)
                .stdin(std::process::Stdio::null()).status().unwrap();
            assert!(st.success(), "{w}: the hook never fails a step");
            t.elapsed().as_secs_f64() >= 1.9
        };
        let waited = |w: &str| named_by("AMUX_SESSION", w);
        assert!(!named_by("AMUX_ISOLATED_WORKER", "slow"), "no hook of ours acts on an isolated worker (A9)");
        assert_eq!(last_wait(d.path(), "slow"), 0.0);
        assert!(waited("slow"));
        assert!(last_wait(d.path(), "slow") > 0.0, "a wait leaves its mark");
        for w in ["none", "odd", "stale", ""] {
            assert!(!waited(w), "{w:?} must not wait");
        }
    }
}
