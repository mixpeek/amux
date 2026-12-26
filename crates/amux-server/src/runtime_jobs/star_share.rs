//! Starred workers are guaranteed a share; everyone else splits the rest.
//!
//! Owner, 2026-12-25: "just prioritize some workers and because everything is a
//! percent it naturally reduces others", without each new worker taking a slice
//! from the starred ones. A starred worker is one at `high` priority. The share
//! is `AMUX_STAR_SHARE` percent ([`SHARE_DEFAULT`] unless set, 0 turns the split off), and every
//! other worker, however many there are, divides what is left.
//!
//! What a share can mean differs by resource, so each has its own rule. None of
//! them applies while no starred worker is working, so nothing is wasted.
//!
//! - **Tokens.** The whole is what is left of the accounts' weekly allowance.
//!   Everyone else's pace ([`super::turn_pace`]) tightens as that nears what the
//!   starred workers are on course to use, at most the share ([`tightness`]).
//! - **CPU.** macOS has no percentage. While a starred worker is waiting for a
//!   core, other workers' commands run on the slow cores ([`cores`]), and go
//!   back when it is not. That slows their disk use too.
//! - **Builds, test gates and the line for main** go by priority already.
//! - **Memory** is not split: slowing a worker gives none back, and stopping its
//!   commands is not this feature's to do. **Disk space** neither: a full disk
//!   stops the starred workers too, so it keeps its limit per worker.

use super::host_guard::Proc;
use super::host_profile::Share;
use crate::api::session_verbs::EnvFile;
use crate::api::AppState;
use crate::tool_host::{priority_of, Priority};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Mutex;

pub const SHARE_KEY: &str = "AMUX_STAR_SHARE";
const SHARE_DEFAULT: u32 = 60;
/// Every setting "Reset all" clears, at any scope.
pub const RESET_KEYS: &[&str] = &[
    crate::tool_host::PRIORITY_KEY, crate::tool_host::PRIORITY_UNTIL_KEY, SHARE_KEY, "AMUX_WORKER_CPUS",
    "AMUX_WORKER_MEM_LIMIT_GB", crate::tool_host::OWN_GROUP_KEY, super::turn_pace::OFF_KEY, super::turn_pace::STEP_KEY, super::turn_pace::EVERY_KEY,
];

/// The starred workers' share in percent, 0 to 90. A value that is not a number
/// is the default, so a typo never turns the split off.
pub fn share(home: &Path) -> u32 {
    EnvFile::load(&home.join("amux.env")).get(SHARE_KEY).map(str::trim).filter(|v| !v.is_empty())
        .and_then(|v| v.trim_end_matches('%').parse().ok()).unwrap_or(SHARE_DEFAULT).min(90)
}

fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

// ---- tokens ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
struct Allowance {
    /// Mean percent used of the weekly limit, over the accounts workers may use.
    used: f64,
    hours_left: f64,
    accounts: usize,
}

/// The accounts file as one allowance. An account on hold is not the fleet's to
/// use; one whose week has ended since it was read is fresh.
fn allowance(file: &Value, at: f64) -> Option<Allowance> {
    let epoch = |v: &Value| v.as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|t| t.timestamp() as f64);
    let rows: Vec<(f64, f64)> = file["accounts"].as_object()?.values()
        .filter(|a| epoch(&a["hold_until"]).is_none_or(|t| t <= at))
        .filter_map(|a| {
            let used = a["seven_day"]["used_percentage"].as_f64()?;
            let reset = epoch(&a["seven_day"]["resets_at"])?;
            Some(if reset <= at { (0.0, 168.0) } else { (used.clamp(0.0, 100.0), (reset - at) / 3600.0) })
        }).collect();
    let n = rows.len() as f64;
    (n > 0.0).then(|| Allowance { used: rows.iter().map(|r| r.0).sum::<f64>() / n, hours_left: rows.iter().map(|r| r.1).sum::<f64>() / n, accounts: rows.len() })
}

/// How hard everyone else must give way, 0 (their ordinary pace) to 1 (the
/// slowest). The starred workers are owed twice their last day's rate until the
/// accounts reset, never more than their share; this rises once that is half of
/// what remains, and is full when it is all of it.
fn tightness(share: u32, a: Allowance, star_day: f64, all_week: f64) -> f64 {
    if share == 0 || all_week <= 0.0 || star_day <= 0.0 {
        return 0.0;
    }
    let percent_per_dollar = a.used / all_week;
    let owed = (2.0 * star_day / 24.0 * a.hours_left * percent_per_dollar).min(share as f64);
    ((owed / (100.0 - a.used).max(0.1) - 0.5) * 2.0).clamp(0.0, 1.0)
}

#[derive(Debug, Clone, Default)]
struct Tokens {
    at: f64,
    tight: f64,
    /// Starred workers' part of the last day's token cost, percent.
    star_percent: Option<f64>,
    allowance_left: Option<f64>,
    accounts: usize,
    why_unmeasured: Option<String>,
}

static TOKENS: Mutex<Option<Tokens>> = Mutex::new(None);
/// The week's sum reads a few hundred thousand rows, so it is taken this often.
const TOKENS_EVERY_S: f64 = 600.0;

/// Re-read the ledger and the accounts when due. Called by the turn pace tick
/// with the starred workers; blocking.
pub fn refresh_tokens(state: &AppState, home: &Path, starred: &[String]) -> f64 {
    let last = TOKENS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(t) = last.filter(|t| now() - t.at < TOKENS_EVERY_S) {
        return t.tight;
    }
    let t = read_tokens(state, home, starred).unwrap_or_else(|why| {
        tracing::warn!(why = %why, measured = false, n_considered = 0, verdict = "star_share_tokens_unmeasured",
            "the token split cannot be measured, so other workers keep their ordinary pace");
        Tokens { at: now(), why_unmeasured: Some(why), ..Default::default() }
    });
    tracing::info!(tight = t.tight, star_percent = t.star_percent, allowance_left = t.allowance_left, starred = starred.len(),
        measured = t.why_unmeasured.is_none(), n_considered = t.accounts, verdict = "star_share_tokens", "the token split");
    let tight = t.tight;
    *TOKENS.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
    tight
}

fn read_tokens(state: &AppState, home: &Path, starred: &[String]) -> Result<Tokens, String> {
    let text = std::fs::read_to_string(home.join("claude-usage").join("accounts.json")).map_err(|e| format!("account usage unreadable: {e}"))?;
    let file: Value = serde_json::from_str(&text).map_err(|e| format!("account usage unreadable: {e}"))?;
    let a = allowance(&file, now()).ok_or("no account has a weekly reading")?;
    let conn = state.store.read().map_err(|e| format!("token ledger unreadable: {e}"))?;
    let at = now() as i64;
    let cost = |since: i64, only: Option<&str>| -> Result<f64, String> {
        conn.query_row("SELECT COALESCE(SUM(cost_usd),0) FROM token_ledger WHERE ts>?1 AND (?2 IS NULL OR session=?2)",
            rusqlite::params![since, only], |r| r.get::<_, f64>(0)).map_err(|e| format!("token ledger unreadable: {e}"))
    };
    let (week, day) = (cost(at - 7 * 86400, None)?, cost(at - 86400, None)?);
    let mut star = 0.0;
    for w in starred {
        star += cost(at - 86400, Some(w))?;
    }
    Ok(Tokens { at: now(), tight: tightness(share(home), a, star, week), star_percent: (day > 0.0).then(|| (star / day * 1000.0).round() / 10.0),
        allowance_left: Some((100.0 - a.used).round()), accounts: a.accounts, why_unmeasured: None })
}

// ---- cores -----------------------------------------------------------------

/// Cores a starred worker must be missing before others give way.
const WAITING_CORES: f64 = 0.5;
/// Others stay on the slow cores this long after the last such reading: giving
/// way is what ends the wait, so without this they would swing every tick.
const LINGER_S: f64 = 600.0;

/// Cores' worth of time the starred workers spent waiting.
fn waiting(workers: &[Share], starred: impl Fn(&str) -> bool) -> f64 {
    workers.iter().filter(|s| starred(&s.name)).map(|s| (s.wanted_cores - s.cores).max(0.0)).sum()
}

/// Commands that move: every process a worker runs that is not its agent. Not a
/// starred worker's, not one already set to `background`, and not one others are
/// queued behind (a build, a land gate, a push): slowing the one at the front of
/// a line slows the starred worker waiting in it.
fn movable(procs: &[Proc], panes: &HashMap<u32, String>, holders: &BTreeSet<u32>, moves: impl Fn(&str) -> bool) -> Vec<u32> {
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    procs.iter().filter(|p| {
        if panes.contains_key(&p.pid) || super::host_guard::is_agent_cli(&p.comm) {
            return false;
        }
        let mut at = p.pid;
        for _ in 0..64 {
            if let Some(w) = panes.get(&at) {
                return moves(w);
            }
            let Some(q) = by_pid.get(&at) else { return false };
            let base = q.comm.rsplit('/').next().unwrap_or(&q.comm);
            if holders.contains(&at) || matches!(base, "cargo" | "rustc") {
                return false;
            }
            at = q.ppid;
        }
        false
    }).map(|p| p.pid).collect()
}

/// Pids at the front of a shared line: `<pid> <who>` files under the locks.
fn line_holders(home: &Path) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    let mut take = |p: std::path::PathBuf| {
        if let Some(pid) = std::fs::read_to_string(p).ok().and_then(|t| t.split_whitespace().next().and_then(|v| v.parse().ok())) {
            out.insert(pid);
        }
    };
    for d in std::fs::read_dir(home.join("locks")).into_iter().flatten().flatten() {
        let name = d.file_name().to_string_lossy().into_owned();
        if name.starts_with("land-gate") {
            for s in std::fs::read_dir(d.path()).into_iter().flatten().flatten().filter(|s| s.file_name().to_string_lossy().starts_with("slot-")) {
                take(s.path().join("owner"));
            }
        } else if name.starts_with("land-") && !name.contains('.') {
            take(d.path().join("pid"));
        }
    }
    for s in std::fs::read_dir(home.join("cargo-throttle")).into_iter().flatten().flatten().filter(|s| s.file_name().to_string_lossy().ends_with(".pid")) {
        take(s.path());
    }
    out
}

#[cfg(target_os = "macos")]
fn set_slow(pid: u32, slow: bool) -> bool {
    let v = if slow { libc::PRIO_DARWIN_BG } else { 0 };
    // SAFETY: changes how one of this user's processes is scheduled; it touches
    // no memory, and the same call with 0 undoes it.
    unsafe { libc::setpriority(libc::PRIO_DARWIN_PROCESS, pid as libc::id_t, v) == 0 }
}
#[cfg(not(target_os = "macos"))]
fn set_slow(_pid: u32, _slow: bool) -> bool {
    false
}

#[derive(Default)]
struct Cores {
    /// Last time a starred worker was waiting; 0 when never.
    wanted_at: f64,
    waiting: f64,
    moved: BTreeSet<u32>,
    /// The file was read: a server that was replaced left commands to put back.
    loaded: bool,
    /// When the last pass ran (0 before the first) and how many processes it read.
    read_at: f64,
    read: usize,
}
static CORES: Mutex<Cores> = Mutex::new(Cores { wanted_at: 0.0, waiting: 0.0, moved: BTreeSet::new(), loaded: false, read_at: 0.0, read: 0 });

/// Move other workers' commands to the slow cores while a starred worker waits,
/// and back when it does not. Called by the host guard with its own sample.
pub fn cores(procs: &[Proc], panes: &HashMap<u32, String>, workers: &[Share]) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let home = crate::config::amux_home();
    let file = home.join("run").join("star-share.moved");
    let prio: BTreeMap<&str, Priority> = panes.values().map(|w| (w.as_str(), priority_of(&home, w))).collect();
    let is = |w: &str, p: Priority| prio.get(w).copied() == Some(p);
    let on = share(&home) > 0 && std::env::var("AMUX_STAR_CORES").map(|v| v.trim() != "0").unwrap_or(true);
    let mut c = CORES.lock().unwrap_or_else(|e| e.into_inner());
    if !c.loaded {
        c.loaded = true;
        c.moved = std::fs::read_to_string(&file).unwrap_or_default().split_whitespace().filter_map(|p| p.parse().ok()).collect();
    }
    (c.read_at, c.read) = (now(), procs.len());
    c.waiting = waiting(workers, |w| is(w, Priority::High));
    if on && c.waiting >= WAITING_CORES {
        c.wanted_at = now();
    }
    let active = on && now() - c.wanted_at < LINGER_S;
    if !active && c.moved.is_empty() {
        return;
    }
    // What a moved command starts is slow as well, so going back covers every
    // command in the trees, not only the ones moved here.
    let holders = if active { line_holders(&home) } else { BTreeSet::new() };
    let mut pids: BTreeSet<u32> = movable(procs, panes, &holders, |w| !is(w, Priority::High) && !is(w, Priority::Background)).into_iter().collect();
    let was = c.moved.len();
    if !active {
        pids.extend(c.moved.iter().copied());
    } else {
        // A worker starred, or a command that reached the front of a line, since.
        for pid in c.moved.iter().filter(|p| !pids.contains(p)) {
            set_slow(*pid, false);
        }
    }
    let done = pids.iter().filter(|p| set_slow(**p, active)).count();
    c.moved = if active { pids.clone() } else { BTreeSet::new() };
    // Written before the next tick can be lost, so a new server can undo it.
    let text = c.moved.iter().map(u32::to_string).collect::<Vec<_>>().join("\n");
    if let Err(error) = std::fs::create_dir_all(home.join("run")).and_then(|_| std::fs::write(&file, text)) {
        tracing::warn!(%error, verdict = "star_share_cores_unrecorded", "a server restart now would leave commands on the slow cores");
    }
    if (was == 0) == active {
        tracing::info!(active, processes = done, of = pids.len(), waiting_cores = c.waiting, measured = true, n_considered = procs.len(),
            verdict = if active { "star_share_cores_given" } else { "star_share_cores_returned" },
            "other workers' commands changed cores because of what the starred workers need");
    }
}

// ---- what the page reads ----------------------------------------------------

/// Every scope file that sets something "Reset all" clears.
fn overrides(home: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    let mut look = |level: &str, name: &str, path: &Path| {
        let f = EnvFile::load(path);
        let set: serde_json::Map<String, Value> = RESET_KEYS.iter()
            .filter_map(|k| f.get(k).filter(|v| !v.trim().is_empty()).map(|v| (k.to_string(), json!(v.trim())))).collect();
        if !set.is_empty() {
            out.push(json!({"level": level, "name": name, "values": set}));
        }
    };
    look("global", "", &home.join("amux.env"));
    for (level, sub) in [("group", "env"), ("worker", "sessions")] {
        let mut files: Vec<_> = std::fs::read_dir(home.join(sub)).into_iter().flatten().flatten().map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "env")).collect();
        files.sort();
        for p in files {
            look(level, &p.file_stem().unwrap_or_default().to_string_lossy(), &p);
        }
    }
    out
}

/// The cores part. Before the first pass there is no reading, so no zeros.
fn cores_json(c: &Cores, supported: bool) -> Value {
    let why = if !supported { Some("only macOS has slow cores to move commands to") } else if c.read_at == 0.0 { Some("not read since the server started") } else { None };
    let read = why.is_none();
    json!({ "supported": supported, "measured": read, "why_unmeasured": why, "n_considered": c.read, "read_at": read.then_some(c.read_at),
        "moved": read.then_some(c.moved.len()), "waiting_cores": read.then_some((c.waiting * 10.0).round() / 10.0) })
}

/// The split, for Metrics: its size, who is starred and what it is doing now.
pub fn describe() -> Value {
    let home = crate::config::amux_home();
    let overrides = overrides(&home);
    let starred: Vec<&str> = overrides.iter().filter(|o| o["level"] == "worker").filter_map(|o| o["name"].as_str())
        .filter(|w| priority_of(&home, w) == Priority::High).collect();
    let t = TOKENS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let c = CORES.lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "share_percent": share(&home),
        "share_default": SHARE_DEFAULT,
        "starred": starred,
        "cores": cores_json(&c, cfg!(target_os = "macos")),
        "tokens": { "measured": t.as_ref().is_some_and(|t| t.why_unmeasured.is_none()),
            "why_unmeasured": match &t { None => Some("not read since the server started".to_string()), Some(t) => t.why_unmeasured.clone() },
            "starred_percent_24h": t.as_ref().and_then(|t| t.star_percent), "allowance_left_percent": t.as_ref().and_then(|t| t.allowance_left),
            "tight": t.as_ref().map(|t| (t.tight * 100.0).round()) },
        "overrides": overrides,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (p, t) in files {
            let p = d.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        }
        d
    }

    #[test]
    fn the_share_is_sixty_unless_set_and_a_typo_never_turns_it_off() {
        for (env, want) in [("", 60), ("AMUX_STAR_SHARE=75\n", 75), ("AMUX_STAR_SHARE=70%\n", 70), ("AMUX_STAR_SHARE=lots\n", 60), ("AMUX_STAR_SHARE=0\n", 0), ("AMUX_STAR_SHARE=400\n", 90)] {
            assert_eq!(share(home(&[("amux.env", env)]).path()), want, "{env:?}");
        }
    }

    #[test]
    fn the_allowance_skips_held_accounts_and_counts_a_finished_week_as_fresh() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z").unwrap().timestamp() as f64;
        let week = |used: f64, reset: &str| json!({"used_percentage": used, "resets_at": reset});
        let f = json!({"accounts": {
            "a": {"seven_day": week(90.0, "2026-12-26T12:00:00Z")},
            "ended": {"seven_day": week(95.0, "2026-12-25T11:00:00Z")},
            "held": {"seven_day": week(10.0, "2026-12-30T12:00:00Z"), "hold_until": "2027-01-01T00:00:00Z"},
            "unread": {"seven_day": {"used_percentage": null, "resets_at": null}},
        }});
        assert_eq!(allowance(&f, at), Some(Allowance { used: 45.0, hours_left: 96.0, accounts: 2 }));
        assert_eq!(allowance(&json!({"accounts": {}}), at), None);
    }

    #[test]
    fn others_give_way_only_as_the_allowance_nears_what_the_starred_need() {
        let a = |used| Allowance { used, hours_left: 48.0, accounts: 8 };
        assert_eq!(tightness(60, a(50.0), 1000.0, 80_000.0), 0.0, "plenty left: ordinary pace");
        let (some, all) = (tightness(60, a(94.0), 1000.0, 80_000.0), tightness(60, a(99.5), 1000.0, 80_000.0));
        assert!(some > 0.0 && some < 1.0, "{some}");
        assert_eq!(all, 1.0);
        assert_eq!(tightness(0, a(99.5), 1000.0, 80_000.0), 0.0, "0 turns the split off");
        assert_eq!(tightness(60, a(99.5), 0.0, 80_000.0), 0.0, "idle starred workers are owed nothing");
        assert!(tightness(20, a(60.0), 50_000.0, 80_000.0) < tightness(60, a(60.0), 50_000.0, 80_000.0), "the share is the most they are owed");
    }

    #[test]
    fn cores_read_as_unmeasured_until_a_pass_has_run() {
        let j = cores_json(&Cores::default(), true);
        assert_eq!((&j["measured"], &j["moved"], &j["waiting_cores"]), (&json!(false), &Value::Null, &Value::Null), "{j}");
        assert_eq!(j["why_unmeasured"], "not read since the server started");
        let j = cores_json(&Cores { read_at: 5.0, read: 900, ..Default::default() }, true);
        assert_eq!((&j["measured"], &j["n_considered"], &j["moved"], &j["why_unmeasured"]), (&json!(true), &json!(900), &json!(0), &Value::Null), "a quiet host is a real zero: {j}");
        assert_eq!(cores_json(&Cores { read_at: 5.0, ..Default::default() }, false)["measured"], false, "a host without slow cores");
    }

    #[test]
    fn waiting_counts_only_starred_workers() {
        let s = |n: &str, c, w| Share { name: n.into(), cores: c, wanted_cores: w, ..Default::default() };
        let all = [s("star", 0.1, 1.1), s("other", 0.0, 20.0)];
        assert!((waiting(&all, |w| w == "star") - 1.0).abs() < 1e-9);
        assert_eq!(waiting(&all, |_| false), 0.0);
    }

    #[test]
    fn only_other_workers_commands_move_and_never_the_front_of_a_line() {
        let p = |pid, ppid, comm: &str| Proc { pid, ppid, cpu_s: 0.0, elapsed_s: 1.0, nice: 0, rss_kb: 0, pcpu: 0.0, comm: comm.into() };
        let procs = [p(10, 1, "/bin/bash"), p(11, 10, "claude"), p(12, 11, "/bin/zsh"), p(13, 12, "python3"),
            p(20, 1, "/bin/bash"), p(21, 20, "python3"), p(14, 11, "bash"), p(15, 14, "node"), p(16, 11, "cargo"), p(17, 16, "rustc"), p(30, 1, "Safari")];
        let panes: HashMap<u32, String> = [(10, "other".to_string()), (20, "star".to_string())].into();
        let got = movable(&procs, &panes, &[14].into(), |w| w != "star");
        assert_eq!(got, [12, 13], "not the agent, its pane, a starred worker, a land gate (14, 15), a build or an app");
    }

    #[test]
    fn line_holders_come_from_the_locks_and_reset_lists_every_scope() {
        let d = home(&[("locks/land-gate-ci/slot-2/owner", "111 w 5\n"), ("locks/land-abc/pid", "222\n"), ("locks/land-abc.q/001-333", "w\n"),
            ("cargo-throttle/slot-1.pid", "444\n"), ("amux.env", "AMUX_WORKER_PRIORITY=low\nOTHER=1\n"), ("env/team.env", "AMUX_WORKER_CPUS=4\n"),
            ("sessions/a.env", "AMUX_WORKER_PRIORITY=high\nCC_DIR=/x\n"), ("sessions/b.env", "CC_DIR=/x\n")]);
        assert_eq!(line_holders(d.path()), [111, 222, 444].into());
        assert_eq!(json!(overrides(d.path())), json!([
            {"level": "global", "name": "", "values": {"AMUX_WORKER_PRIORITY": "low"}},
            {"level": "group", "name": "team", "values": {"AMUX_WORKER_CPUS": "4"}},
            {"level": "worker", "name": "a", "values": {"AMUX_WORKER_PRIORITY": "high"}},
        ]));
    }

    /// The real call on a real process: a child of a moved one is slow too, and
    /// going back needs a call of its own. `ps` prints 4 for a slowed process.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_running_process_moves_to_the_slow_cores_and_back() {
        let mut c = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pri = || String::from_utf8(std::process::Command::new("/bin/ps").args(["-o", "pri=", "-p", &c.id().to_string()]).output().unwrap().stdout).unwrap().trim().to_string();
        assert!(set_slow(c.id(), true));
        assert_eq!(pri(), "4");
        assert!(set_slow(c.id(), false));
        assert_ne!(pri(), "4");
        c.kill().unwrap();
        c.wait().unwrap();
    }
}
