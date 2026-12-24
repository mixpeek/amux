//! How many processes a second this machine starts, and what is starting them.
//!
//! A ranking by CPU cannot show this. On 2026-12-21 (MSG-160038) load stood at
//! 62 on 28 cores with a third of the CPU in the kernel, and the busiest
//! process on the list was a two-second `git grep`: about 400 processes a
//! second were starting and most lived for milliseconds. More than 25 waiting
//! `amux land` and `safe-cargo.sh` scripts were starting a third of them, each
//! to ask whether its turn had come. The same class put load at 167% of the
//! cores on 2026-09-26 (docs/incidents/2026-09-26-mac-cpu-rosetta-spawn-storm.md),
//! and it took a hand-written sampler to see it both times.
//!
//! The host guard calls [`sample`] on every tick. Process ids are handed out in
//! order, so how far they advance is the true rate, including processes too
//! short to catch; the ones that are caught say where the starts come from.

use super::host_guard::Proc;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// Starts a second above which the machine is losing whole cores to starting
/// processes. Quiet hours on the Mac read 20 to 60.
pub fn high_threshold() -> f64 {
    std::env::var("AMUX_HOST_STARTS_HIGH").ok().and_then(|v| v.trim().parse().ok()).filter(|v| *v > 0.0).unwrap_or(250.0)
}

const WINDOW: Duration = Duration::from_secs(2);
#[cfg(target_os = "macos")]
const POLL: Duration = Duration::from_millis(3);
const SOURCES_KEEP: usize = 6;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StartSource {
    /// The long-lived process the starts come from.
    pub pid: u32,
    /// The worker whose pane it is under, when it is under one.
    pub worker: Option<String>,
    /// Program and script name only: arguments can hold credentials.
    pub command: String,
    /// Caught starts a second, a lower bound.
    pub per_s: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ProcessStarts {
    pub per_s: f64,
    pub high: bool,
    pub threshold_per_s: f64,
    /// Starts caught by name in the window; `sources` covers only these.
    pub n_considered: usize,
    pub measured: bool,
    pub sources: Vec<StartSource>,
}

/// How far process ids advanced past `first`. They wrap below 100000, and an id
/// far "ahead" is one from before the window. Pure.
pub fn pid_advance(first: u32, seen: &[u32]) -> u32 {
    seen.iter().map(|p| (p + 99_999 - first % 99_999) % 99_999).filter(|d| *d < 50_000).max().unwrap_or(0)
}

/// Charge each caught start to its nearest ancestor that was already running at
/// the tick's `ps`. Pure.
pub fn attribute(caught: &[(u32, u32)], procs: &[Proc], panes: &HashMap<u32, String>, window_s: f64) -> Vec<StartSource> {
    let old: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let new: HashMap<u32, u32> = caught.iter().copied().collect();
    let mut count: BTreeMap<u32, usize> = BTreeMap::new();
    for (_, ppid) in caught {
        let mut at = *ppid;
        for _ in 0..64 {
            if old.contains_key(&at) {
                *count.entry(at).or_default() += 1;
                break;
            }
            match new.get(&at) {
                Some(up) if at > 1 => at = *up,
                _ => break,
            }
        }
    }
    let worker = |mut pid: u32| {
        for _ in 0..64 {
            if let Some(w) = panes.get(&pid) {
                return Some(w.clone());
            }
            pid = old.get(&pid).map(|p| p.ppid).filter(|p| *p > 1)?;
        }
        None
    };
    let mut out: Vec<StartSource> = count
        .into_iter()
        .map(|(pid, n)| StartSource {
            pid,
            worker: worker(pid),
            command: old.get(&pid).map(|p| base(&p.comm).to_string()).unwrap_or_default(),
            per_s: (n as f64 / window_s * 10.0).round() / 10.0,
        })
        .collect();
    out.sort_by(|a, b| b.per_s.total_cmp(&a.per_s).then(a.pid.cmp(&b.pid)));
    out.truncate(SOURCES_KEEP);
    out
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// "bash /Users/x/.local/bin/amux land --sha 1" -> "bash amux land". The program,
/// then a script's file name and one plain subcommand word, and nothing else.
pub fn label(command: &str) -> String {
    let mut words = command.split_whitespace();
    let program = base(words.next().unwrap_or(""));
    let interpreter = ["bash", "sh", "zsh", "node", "perl", "ruby"].contains(&program) || program.to_lowercase().starts_with("python");
    if !interpreter {
        return program.to_string();
    }
    match words.next() {
        Some(script) if script.contains('/') || script.contains('.') => {
            let sub = words.next().filter(|w| w.len() <= 20 && w.chars().all(|c| c.is_ascii_lowercase() || c == '-') && !w.starts_with('-'));
            match sub {
                Some(sub) => format!("{program} {} {sub}", base(script)),
                None => format!("{program} {}", base(script)),
            }
        }
        _ => program.to_string(),
    }
}

/// Blocking for [`WINDOW`]; call from `spawn_blocking`. None where the platform
/// has no way to count.
pub fn sample(procs: &[Proc], panes: &HashMap<u32, String>) -> Option<ProcessStarts> {
    let (per_s, caught) = watch()?;
    let threshold = high_threshold();
    let high = per_s >= threshold;
    let mut sources = attribute(&caught, procs, panes, WINDOW.as_secs_f64());
    if high {
        name_scripts(&mut sources);
    }
    Some(ProcessStarts { per_s: per_s.round(), high, threshold_per_s: threshold, n_considered: caught.len(), measured: true, sources })
}

/// `comm` says "bash"; the script it runs is the useful name.
fn name_scripts(sources: &mut [StartSource]) {
    let pids: Vec<String> = sources.iter().map(|s| s.pid.to_string()).collect();
    let Ok(out) = std::process::Command::new("ps").args(["-o", "pid=,command=", "-p", &pids.join(",")]).output() else { return };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((pid, command)) = line.trim().split_once(' ') else { continue };
        if let Some(s) = sources.iter_mut().find(|s| pid.parse() == Ok(s.pid)) {
            s.command = label(command);
        }
    }
}

/// Starts a second, and the (pid, parent) of each start that was caught.
#[cfg(target_os = "macos")]
fn watch() -> Option<(f64, Vec<(u32, u32)>)> {
    let mut known: std::collections::HashSet<i32> = all_pids()?.into_iter().collect();
    let mut seen: Vec<u32> = Vec::new();
    let mut caught = Vec::new();
    let t = std::time::Instant::now();
    while t.elapsed() < WINDOW {
        std::thread::sleep(POLL);
        let now: std::collections::HashSet<i32> = all_pids()?.into_iter().collect();
        for pid in now.difference(&known) {
            seen.push(*pid as u32);
            if let Some(ppid) = parent_of(*pid) {
                caught.push((*pid as u32, ppid));
            }
        }
        known = now;
    }
    let secs = t.elapsed().as_secs_f64();
    let advance = seen.first().map_or(0, |first| pid_advance(*first, &seen));
    Some((f64::from(advance).max(seen.len() as f64) / secs, caught))
}

#[cfg(target_os = "macos")]
fn all_pids() -> Option<Vec<i32>> {
    let mut buf = vec![0i32; 16_384];
    // SAFETY: the buffer is ours and its size in bytes is passed with it.
    let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), std::mem::size_of_val(&buf[..]) as i32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(buf)
}

#[cfg(target_os = "macos")]
fn parent_of(pid: i32) -> Option<u32> {
    // SAFETY: proc_bsdinfo is plain data, valid when zeroed, and the call writes
    // at most the size passed with it.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size);
        (n == size).then_some(info.pbi_ppid)
    }
}

/// Linux counts forks itself; the sources stay empty.
#[cfg(target_os = "linux")]
fn watch() -> Option<(f64, Vec<(u32, u32)>)> {
    let forks = || {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        stat.lines().find_map(|l| l.strip_prefix("processes "))?.trim().parse::<u64>().ok()
    };
    let (before, t) = (forks()?, std::time::Instant::now());
    std::thread::sleep(WINDOW);
    Some((forks()?.saturating_sub(before) as f64 / t.elapsed().as_secs_f64(), Vec::new()))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn watch() -> Option<(f64, Vec<(u32, u32)>)> {
    None
}

/// Say it when the rate crosses the line, and every ten minutes while it stays.
pub fn log(starts: &ProcessStarts) {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let Ok(mut last) = LAST.lock() else { return };
    if !starts.high {
        if last.take().is_some() {
            tracing::info!(target: "amux::host_guard", verdict = "host_process_starts_normal", per_s = starts.per_s,
                measured = true, n_considered = starts.n_considered, "process starts are back to {:.0} a second", starts.per_s);
        }
        return;
    }
    if last.is_some_and(|t| t.elapsed() < Duration::from_secs(600)) {
        return;
    }
    *last = Some(std::time::Instant::now());
    let top: Vec<String> = starts.sources.iter()
        .map(|s| format!("{} (pid {}{}) {:.0}/s", s.command, s.pid, s.worker.as_deref().map(|w| format!(", worker {w}")).unwrap_or_default(), s.per_s))
        .collect();
    tracing::warn!(target: "amux::host_guard", verdict = "host_process_starts_high", per_s = starts.per_s,
        threshold = starts.threshold_per_s, sources = %top.join("; "), measured = true, n_considered = starts.n_considered,
        "this machine starts {:.0} processes a second; the sources are what to make cheaper", starts.per_s);
}

/// Whether `pid` has a child that is running (a zombie is not). None when the
/// kernel would not say. A send asks this of the worker's shell; `pgrep` and
/// `ps` cost it two process starts.
#[cfg(target_os = "macos")]
pub(crate) fn has_live_child(pid: i32) -> Option<bool> {
    const SZOMB: u32 = 5;
    extern "C" {
        fn proc_listchildpids(ppid: libc::pid_t, buffer: *mut libc::c_void, buffersize: libc::c_int) -> libc::c_int;
    }
    let mut buf = [0i32; 256];
    // SAFETY: the buffer is ours and its size in bytes is passed with it.
    let n = unsafe { proc_listchildpids(pid, buf.as_mut_ptr().cast(), std::mem::size_of_val(&buf) as i32) };
    if n < 0 || (n == 0 && parent_of(pid).is_none()) {
        return None;
    }
    Some(buf.iter().take((n as usize).min(buf.len())).filter(|c| **c > 0).any(|c| {
        // SAFETY: as in `parent_of`.
        unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
            let got = libc::proc_pidinfo(*c, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size);
            got == size && info.pbi_ppid == pid as u32 && info.pbi_status != SZOMB
        }
    }))
}

#[cfg(target_os = "linux")]
pub(crate) fn has_live_child(pid: i32) -> Option<bool> {
    // Each thread lists only the children it started itself.
    let mut kids = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).ok()?;
    for t in std::fs::read_dir(format!("/proc/{pid}/task")).ok()?.flatten() {
        // A thread that ended since the listing has no children to add.
        kids.push(' ');
        kids.push_str(&std::fs::read_to_string(t.path().join("children")).unwrap_or_default());
    }
    Some(kids.split_whitespace().any(|c| {
        std::fs::read_to_string(format!("/proc/{c}/stat")).ok()
            .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| !rest.starts_with(['Z', 'X'])))
            .unwrap_or(false)
    }))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn has_live_child(_pid: i32) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_running_child_is_seen_and_an_ended_one_is_not() {
        let me = std::process::id() as i32;
        let mut c = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let first = super::has_live_child(me);
        assert_ne!(first, Some(false), "a running child reads as none");
        assert_ne!(super::has_live_child(c.id() as i32), Some(true), "a process with no child reads as having one");
        c.kill().unwrap();
        c.wait().unwrap();
    }

    use super::*;

    fn proc(pid: u32, ppid: u32, comm: &str) -> Proc {
        Proc { pid, ppid, cpu_s: 0.0, elapsed_s: 60.0, nice: 0, rss_kb: 0, pcpu: 0.0, comm: comm.into() }
    }

    #[test]
    fn the_rate_counts_starts_nobody_caught_and_survives_the_wrap() {
        assert_eq!(pid_advance(100, &[100, 103, 350]), 250);
        assert_eq!(pid_advance(99_990, &[99_990, 99_995, 40]), 49, "ids wrapped past 99999");
        assert_eq!(pid_advance(500, &[500, 499]), 0, "an id just behind the first is not a lap ahead");
    }

    #[test]
    fn starts_are_charged_to_the_running_script_through_parents_that_already_exited() {
        let procs = [proc(10, 1, "/bin/zsh"), proc(20, 10, "/bin/bash"), proc(30, 1, "amux-server-rs")];
        let panes = HashMap::from([(10, "lane".to_string())]);
        // 101 started 102, which started 103; only 20 was running at the tick.
        let got = attribute(&[(101, 20), (102, 101), (103, 102), (104, 30), (105, 999)], &procs, &panes, 2.0);
        assert_eq!(got.len(), 2, "a start with no known ancestor is charged to nobody: {got:?}");
        assert_eq!((got[0].pid, got[0].worker.as_deref(), got[0].per_s), (20, Some("lane"), 1.5));
        assert_eq!((got[1].pid, got[1].worker.as_deref(), got[1].per_s), (30, None, 0.5));
    }

    #[test]
    fn a_label_names_the_script_and_never_its_arguments() {
        assert_eq!(label("bash /Users/x/.local/bin/amux land --sha 1"), "bash amux land");
        assert_eq!(label("bash scripts/safe-cargo.sh test -p x"), "bash safe-cargo.sh test");
        assert_eq!(label("/bin/bash -c TOKEN=abc curl"), "bash");
        assert_eq!(label("/usr/bin/curl -H Bearer:abc"), "curl");
        assert_eq!(label("python3 tool.py s3cretvalue"), "python3 tool.py");
    }

    /// The shipped sampler on this machine: it must see a burst it did not start
    /// itself and charge it to the shell that did.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_sampler_sees_a_real_burst_and_names_its_shell() {
        let mut sh = std::process::Command::new("/bin/bash")
            .args(["-c", "while :; do /bin/sleep 0.02; done"])
            .spawn()
            .unwrap();
        let procs = [proc(sh.id(), 1, "/bin/bash")];
        let got = sample(&procs, &HashMap::new());
        let _ = sh.kill();
        let _ = sh.wait();
        let got = got.expect("macOS can count starts");
        let mine = got.sources.iter().find(|s| s.pid == procs[0].pid).expect("the burst's shell is a source");
        assert!(mine.per_s >= 3.0, "{got:?}");
        assert!(got.per_s >= mine.per_s.floor(), "the total covers every source: {got:?}");
    }
}
