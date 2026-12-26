//! Host guard: one computed pressure level for the machine, automation that
//! backs off when it is critical, and long-running worker tool processes
//! lowered in priority when the host is strained.
//!
//! # Why this exists
//!
//! Everything amux had for host resources OBSERVED (`host_metrics`,
//! `disk_watch`, `memory_consumers`) or reaped one named class of orphan
//! (`mac_health`). Nothing connected "the machine is drowning" to what amux
//! itself does next, and nothing noticed a worker's own tool process running
//! away. Measured 2026-09-26 on a 28-core host: load average 36 to 45 for
//! hours, while the board kept dispatching and schedules kept firing, and a
//! worker's `grep -r` over 21 GB of transcripts had held a full core for 73
//! minutes with no signal anywhere.
//!
//! # What it does, and deliberately does not
//!
//! 1. **Level.** Every tick samples load per core (5-minute average, so one
//!    burst does not flap the level), macOS memory pressure (or Linux
//!    MemAvailable) and free disk on the amux home volume, and publishes
//!    `ok | strained | critical` with the reasons. A probe that cannot run is
//!    reported as unmeasured and never treated as pressure.
//! 2. **Automation backs off at critical.** [`admit_automation`] is asked by
//!    loops that START work on their own (board dispatch, schedule fires,
//!    automated worker starts). At critical they skip that tick and retry on
//!    the next one; nothing is dropped. Owner actions never consult it.
//! 3. **Runaway tool processes are reniced, never killed.** A process under a
//!    worker's pane that has averaged most of a core for a long stretch gets
//!    its nice value raised while the host is strained or worse. That is
//!    reversible and costs the work nothing but speed. Killing stays a human
//!    decision (ethos rule 8); the endpoint lists every candidate so the owner
//!    can decide.
//! 4. **The server keeps a CPU reserve.** Every process under a worker's pane
//!    runs at nice `AMUX_WORKER_NICE` (default 5), always, while the server,
//!    Tailscale and macOS's own services stay at 0. Nice only matters when the
//!    CPU is contended, so a quiet machine loses nothing, and a saturated one
//!    still answers the dashboard and the remote link. Measured 2026-12-18 to
//!    12-19: load up to 156 on 28 cores with 1304 processes at nice 0, and
//!    `/api/sessions` from a Tailscale client took up to 120s, which reads as
//!    "cannot connect". The runaway rule above only caught processes that had
//!    averaged most of a core for 15 minutes; rustc and test runs are shorter
//!    and were never caught. A pane's root keeps the value, so what it starts
//!    later inherits it; the 30s tick catches anything started at 0.
//!
//! 5. **Process starts are counted.** A machine can lose whole cores to
//!    starting processes too short for `ps` to show. [`super::process_starts`]
//!    counts them each tick and names the scripts behind them.
//!
//! `GET /api/metrics/host/pressure` serves the latest sample.

use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock, RwLock};

use super::registry::ids;

const JOB: &str = ids::HOST_GUARD;

fn env_f64(k: &str, default: f64) -> f64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// Load per core (5-minute average) at which the host is strained / critical.
fn load_strained() -> f64 { env_f64("AMUX_HOST_LOAD_STRAINED", 1.5) }
fn load_critical() -> f64 { env_f64("AMUX_HOST_LOAD_CRITICAL", 2.5) }
/// Free disk (GiB) on the amux home volume below which the host is strained / critical.
fn disk_strained_gb() -> f64 { env_f64("AMUX_HOST_DISK_STRAINED_GB", 40.0) }
fn disk_critical_gb() -> f64 { env_f64("AMUX_HOST_DISK_CRITICAL_GB", 10.0) }
/// Runaway: a worker tool process older than this, averaging at least
/// `AMUX_RUNAWAY_AVG_CORES` of CPU over its whole life.
const SLOW_SAMPLE_MS: u64 = 10_000;
fn runaway_min_secs() -> f64 { env_f64("AMUX_RUNAWAY_MIN_SECS", 900.0) }
fn runaway_avg_cores() -> f64 { env_f64("AMUX_RUNAWAY_AVG_CORES", 0.8) }
/// Nice value a runaway is lowered to. `AMUX_RUNAWAY_RENICE=0` reports only.
fn renice_enabled() -> bool { std::env::var("AMUX_RUNAWAY_RENICE").map(|v| v.trim() != "0").unwrap_or(true) }
const RENICE_TO: i32 = 10;
/// Nice value every worker pane's processes are held at, so the server keeps
/// the CPU when the machine is saturated. `AMUX_WORKER_NICE=0` turns it off.
fn worker_nice() -> i32 {
    std::env::var("AMUX_WORKER_NICE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(5).clamp(0, 20)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Strained,
    Critical,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Strained => "strained",
            Level::Critical => "critical",
        }
    }
}

/// Raw readings. `None` means that probe did not run.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Readings {
    pub ncpu: usize,
    pub load1: Option<f64>,
    pub load5: Option<f64>,
    /// macOS `kern.memorystatus_vm_pressure_level` (1 normal, 2 warn, 4 critical),
    /// or on Linux 1/2/4 derived from MemAvailable.
    pub mem_level: Option<u8>,
    pub disk_free_gb: Option<f64>,
}

/// Classify readings into a level plus the reasons that produced it. Pure.
pub fn classify(r: &Readings) -> (Level, Vec<String>) {
    let mut level = Level::Ok;
    let mut reasons = Vec::new();
    let mut raise = |l: Level, why: String| {
        if l > Level::Ok {
            reasons.push(why);
        }
        if l > level {
            level = l;
        }
    };
    if let (Some(l5), n) = (r.load5, r.ncpu.max(1)) {
        let per = l5 / n as f64;
        let l = if per >= load_critical() { Level::Critical } else if per >= load_strained() { Level::Strained } else { Level::Ok };
        raise(l, format!("load {per:.2}/core over 5 min ({l5:.1} on {n} cores)"));
    }
    if let Some(m) = r.mem_level {
        let l = match m { 4.. => Level::Critical, 2..=3 => Level::Strained, _ => Level::Ok };
        raise(l, format!("memory pressure level {m}"));
    }
    if let Some(gb) = r.disk_free_gb {
        let l = if gb < disk_critical_gb() { Level::Critical } else if gb < disk_strained_gb() { Level::Strained } else { Level::Ok };
        raise(l, format!("{gb:.0} GiB free on the amux home volume"));
    }
    (level, reasons)
}

/// One worker tool process judged a runaway.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Runaway {
    pub worker: String,
    pub pid: u32,
    pub command: String,
    pub elapsed_s: u64,
    pub avg_cores: f64,
    pub nice: i32,
    /// "reniced", "already_low", "report_only" (host ok, or renice disabled), or "renice_failed: ..."
    pub action: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostPressure {
    pub level: Level,
    pub reasons: Vec<String>,
    pub readings: Readings,
    /// False only when NO probe produced a reading.
    pub measured: bool,
    pub why_unmeasured: Option<String>,
    /// Worker tool processes considered for the runaway check.
    pub n_considered: usize,
    pub runaways: Vec<Runaway>,
    /// Who is using the CPU and memory: workers, and where the rest is.
    /// None when `ps` did not run this tick.
    pub utilization: Option<Utilization>,
    /// The largest processes by memory footprint, every kind, resampled every
    /// `AMUX_FOOTPRINT_SAMPLE_SECS`. None when `ps` did not run this tick.
    pub memory: Option<MemoryHolders>,
    /// Automated ticks skipped because the host was critical, by loop, since boot.
    pub deferred: BTreeMap<String, u64>,
    /// This tick's CPU reserve for the server (rule 4). None when `ps` did not run.
    pub reserve: Option<Reserve>,
    /// Processes started a second, and what starts them (process_starts.rs).
    /// None when it could not be counted this tick.
    pub process_starts: Option<super::process_starts::ProcessStarts>,
    /// CPU, disk and network rates, and who waited for a CPU (host_profile.rs).
    /// None when `ps` did not run this tick.
    pub profile: Option<super::host_profile::Profile>,
    pub sampled_at: i64,
}

/// One tick of the server's CPU reserve: worker pane processes held at `nice`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Reserve {
    /// The value worker processes are held at; 0 means the reserve is off.
    pub nice: i32,
    /// Processes under a worker pane this tick.
    pub n_considered: usize,
    /// Lowered this tick (they were below `nice`).
    pub lowered: usize,
    /// Could not be lowered (another user's process, or it exited first).
    pub failed: usize,
    /// One failure's reason, so a sweep can tell EPERM from a race.
    pub first_error: Option<String>,
}

#[cfg(test)]
pub(crate) fn blank_pressure() -> HostPressure {
    HostPressure {
        level: Level::Ok, reasons: vec![], readings: Readings::default(), measured: true, why_unmeasured: None, n_considered: 0,
        runaways: vec![], utilization: None, memory: None, deferred: BTreeMap::new(), reserve: None, process_starts: None,
        profile: None, sampled_at: 0,
    }
}

#[cfg(not(test))]
fn slot() -> &'static RwLock<Option<HostPressure>> {
    static S: OnceLock<RwLock<Option<HostPressure>>> = OnceLock::new();
    S.get_or_init(|| RwLock::new(None))
}

/// Per test thread, so a test that makes the host critical cannot defer an
/// unrelated scheduler or board test running beside it.
#[cfg(test)]
fn slot() -> &'static RwLock<Option<HostPressure>> {
    thread_local! {
        static S: &'static RwLock<Option<HostPressure>> = Box::leak(Box::new(RwLock::new(None)));
    }
    S.with(|s| *s)
}

/// Test hook: make this thread's latest sample `level` (fresh, measured), or none.
#[cfg(test)]
pub fn set_level_for_test(level: Option<Level>) {
    *slot().write().unwrap() = level.map(|level| HostPressure {
        level, reasons: vec!["test pressure".into()], readings: Readings::default(), measured: true,
        why_unmeasured: None, n_considered: 0, runaways: vec![], utilization: None, memory: None, deferred: BTreeMap::new(),
        reserve: None, process_starts: None,
 profile: None, sampled_at: chrono::Utc::now().timestamp(),
    });
}

/// (deferred count per loop, last time each loop's deferral was logged)
type Deferrals = (BTreeMap<String, u64>, HashMap<String, i64>);

fn deferrals() -> &'static Mutex<Deferrals> {
    static D: OnceLock<Mutex<Deferrals>> = OnceLock::new();
    D.get_or_init(|| Mutex::new((BTreeMap::new(), HashMap::new())))
}

/// The latest sample, if the guard has run.
pub fn current() -> Option<HostPressure> {
    let mut snap = slot().read().ok().and_then(|g| g.clone())?;
    if let Ok(d) = deferrals().lock() {
        snap.deferred = d.0.clone();
    }
    Some(snap)
}

/// The reasons, when the latest sample is measured, critical and fresh
/// (under 3 minutes old). A missing or stale sample is never critical, so a
/// dead guard can never freeze the fleet. Does not count a deferral.
pub fn critical_now() -> Option<String> {
    let p = slot().read().ok().and_then(|g| g.clone())?;
    let now = chrono::Utc::now().timestamp();
    (p.measured && p.level == Level::Critical && now - p.sampled_at <= 180).then(|| p.reasons.join("; "))
}

/// Free space on the amux home volume, from the last sample.
pub fn disk_free_gb() -> Option<f64> {
    slot().read().ok().and_then(|g| g.clone())?.readings.disk_free_gb
}

/// Should an AUTOMATED loop start new work right now? False only while
/// [`critical_now`]. A refusal is counted and logged (at most once a minute
/// per loop).
pub fn admit_automation(what: &str) -> bool {
    let Some(reasons) = critical_now() else { return true };
    let now = chrono::Utc::now().timestamp();
    if let Ok(mut d) = deferrals().lock() {
        *d.0.entry(what.to_string()).or_insert(0) += 1;
        let last = d.1.get(what).copied().unwrap_or(0);
        if now - last >= 60 {
            d.1.insert(what.to_string(), now);
            let total = d.0[what];
            tracing::warn!(target: "amux::host_guard", verdict = "host_pressure_deferred", loop_name = what,
                deferred_total = total, reasons = %reasons, measured = true, n_considered = 1,
                "host is critical; automated {what} skipped this tick and will retry");
        }
    }
    false
}

/// Did the guard hold `what` within the last `secs`? A loop it held looks the
/// same as a stopped loop from outside, so a check that reads silence asks here
/// first (AF-1155: eight minutes of held schedules filed as "gone silent").
pub fn deferred_within(what: &str, secs: i64) -> bool {
    let now = chrono::Utc::now().timestamp();
    deferrals()
        .lock()
        .is_ok_and(|d| d.1.get(what).is_some_and(|last| now - last <= secs))
}

// ---- probes ---------------------------------------------------------------

/// Absolute paths first: the server's launchd PATH has no /usr/sbin, so a bare
/// `sysctl` never ran on macOS and load and memory pressure were never read
/// (2026-10-16: `/pressure` answered level ok with load1/load5/mem_level null
/// while the host sat at load 20 with swap 88% used).
fn resolve(program: &str) -> Vec<&str> {
    match program {
        "sysctl" => vec!["/usr/sbin/sysctl", "sysctl"],
        "df" => vec!["/bin/df", "df"],
        "ps" => vec!["/bin/ps", "ps"],
        other => vec![other],
    }
}

fn run(program: &str, args: &[&str]) -> Option<String> {
    for exe in resolve(program) {
        if let Ok(out) = std::process::Command::new(exe).args(args).output() {
            if out.status.success() {
                return Some(String::from_utf8_lossy(&out.stdout).into_owned());
            }
        }
    }
    None
}

/// The probes that produced no reading, by name.
pub fn missing_probes(r: &Readings) -> Vec<&'static str> {
    let mut m = Vec::new();
    if r.load5.is_none() { m.push("load"); }
    if r.mem_level.is_none() { m.push("memory"); }
    if r.disk_free_gb.is_none() { m.push("disk"); }
    m
}

/// `{ 18.59 31.13 39.70 }` (macOS sysctl) or `18.59 31.13 39.70 ...` (/proc/loadavg).
pub fn parse_loadavg(s: &str) -> Option<(f64, f64)> {
    let mut it = s.split(|c: char| c.is_whitespace() || c == '{' || c == '}').filter(|t| !t.is_empty());
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

fn probe_load() -> Option<(f64, f64)> {
    run("sysctl", &["-n", "vm.loadavg"])
        .and_then(|s| parse_loadavg(&s))
        .or_else(|| std::fs::read_to_string("/proc/loadavg").ok().and_then(|s| parse_loadavg(&s)))
}

/// Linux: map MemAvailable/MemTotal onto the macOS 1/2/4 scale.
pub fn linux_mem_level(meminfo: &str) -> Option<u8> {
    let field = |k: &str| {
        meminfo.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<f64>().ok())
    };
    let (avail, total) = (field("MemAvailable:")?, field("MemTotal:")?);
    let pct = avail / total.max(1.0);
    Some(if pct < 0.05 { 4 } else if pct < 0.10 { 2 } else { 1 })
}

fn probe_mem_level() -> Option<u8> {
    run("sysctl", &["-n", "kern.memorystatus_vm_pressure_level"])
        .and_then(|s| s.trim().parse().ok())
        .or_else(|| std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| linux_mem_level(&s)))
}

/// `df -Pk <path>` last line, 4th column = available KiB.
pub fn parse_df_free_gb(s: &str) -> Option<f64> {
    let kb: f64 = s.lines().last()?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb / 1024.0 / 1024.0)
}

fn probe_disk_free_gb() -> Option<f64> {
    let home = crate::config::amux_home();
    run("df", &["-Pk", &home.to_string_lossy()]).and_then(|s| parse_df_free_gb(&s))
}

pub fn sample_readings() -> Readings {
    let (load1, load5) = probe_load().map(|(a, b)| (Some(a), Some(b))).unwrap_or((None, None));
    Readings {
        ncpu: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        load1,
        load5,
        mem_level: probe_mem_level(),
        disk_free_gb: probe_disk_free_gb(),
    }
}

// ---- runaway detection ------------------------------------------------------

/// ps `time`: `MM:SS.ss`, `HH:MM:SS` or `D-HH:MM:SS` (minutes can exceed 59).
pub fn parse_cputime(s: &str) -> Option<f64> {
    parse_clock(s)
}

/// ps `etime`: `[[D-]HH:]MM:SS`.
pub fn parse_etime(s: &str) -> Option<f64> {
    parse_clock(s)
}

fn parse_clock(s: &str) -> Option<f64> {
    let s = s.trim();
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().ok()?, r),
        None => (0.0, s),
    };
    let parts: Vec<f64> = rest.split(':').map(|p| p.parse::<f64>().ok()).collect::<Option<_>>()?;
    let secs = match parts.as_slice() {
        [m, sec] => m * 60.0 + sec,
        [h, m, sec] => h * 3600.0 + m * 60.0 + sec,
        _ => return None,
    };
    Some(days * 86400.0 + secs)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub cpu_s: f64,
    pub elapsed_s: f64,
    pub nice: i32,
    /// Resident memory, KiB.
    pub rss_kb: u64,
    /// ps `%cpu`: recent CPU share, 100 = one core.
    pub pcpu: f64,
    pub comm: String,
}

/// The one `ps` the tick runs. `comm` is last because it can hold spaces.
const PS_ARGS: &[&str] = &["-axo", "pid=,ppid=,time=,etime=,nice=,rss=,%cpu=,comm="];

/// Parse `ps -axo pid=,ppid=,time=,etime=,nice=,rss=,%cpu=,comm=`.
pub fn parse_ps(text: &str) -> Vec<Proc> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let ppid = it.next()?.parse().ok()?;
            let cpu_s = parse_cputime(it.next()?)?;
            let elapsed_s = parse_etime(it.next()?)?;
            let nice = it.next()?.parse().ok()?;
            let rss_kb = it.next()?.parse().ok()?;
            let pcpu = it.next()?.parse().ok()?;
            let comm = it.collect::<Vec<_>>().join(" ");
            Some(Proc { pid, ppid, cpu_s, elapsed_s, nice, rss_kb, pcpu, comm })
        })
        .collect()
}

/// Agent CLIs are the worker itself, not a tool it ran; never reniced.
pub(super) fn is_agent_cli(comm: &str) -> bool {
    let base = comm.rsplit('/').next().unwrap_or(comm);
    matches!(base, "claude" | "codex" | "gemini" | "opencode" | "muse" | "grok" | "tmux" | "amux-server-rs" | "amux-server" | "amux-tool-runner")
}

/// Worker tool processes that meet the runaway bar. `panes` maps a pane's
/// root pid to its worker name. Pure, so the criteria are testable.
pub fn find_runaways(procs: &[Proc], panes: &HashMap<u32, String>, min_secs: f64, avg_cores: f64) -> (Vec<(String, Proc, f64)>, usize) {
    let parent: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let owner = |mut pid: u32| -> Option<&String> {
        for _ in 0..64 {
            if let Some(w) = panes.get(&pid) {
                return Some(w);
            }
            pid = *parent.get(&pid)?;
            if pid <= 1 {
                return None;
            }
        }
        None
    };
    let mut considered = 0;
    let mut out = Vec::new();
    for p in procs {
        if panes.contains_key(&p.pid) || is_agent_cli(&p.comm) {
            continue;
        }
        let Some(worker) = owner(p.ppid) else { continue };
        considered += 1;
        if p.elapsed_s < min_secs {
            continue;
        }
        let avg = p.cpu_s / p.elapsed_s.max(1.0);
        if avg >= avg_cores {
            out.push((worker.clone(), p.clone(), avg));
        }
    }
    out.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    (out, considered)
}

/// tmux `#{session_name} #{pane_pid}` lines; amux sessions are `amux-<worker>`.
pub fn parse_panes(text: &str) -> HashMap<u32, String> {
    text.lines()
        .filter_map(|l| {
            let (sess, pid) = l.trim().rsplit_once(' ')?;
            let worker = sess.strip_prefix("amux-").unwrap_or(sess);
            Some((pid.parse().ok()?, worker.to_string()))
        })
        .collect()
}

// ---- utilization ------------------------------------------------------------
//
// Who is using the machine, from the same `ps` the runaway check reads. Every
// process is charged to exactly one place: the worker whose pane it runs
// under, or else its root ancestor (the topmost process below launchd), so
// the parts add up to the machine total. 2026-10-17, load 87 on 28 cores:
// the worker table summed to about 5 of the ~27 busy cores, and nothing said
// where the other 22 were (a Docker VM, `amux land` and pytest runs whose
// shell had exited, macOS daemons). A table that cannot show its remainder
// reads as the whole story.

/// One worker's processes, summed.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WorkerUse {
    pub name: String,
    pub cpu_percent: f64,
    pub rss_mb: f64,
    pub n_processes: usize,
}

/// One root process tree that no worker pane owns.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OtherUse {
    /// `vm` | `detached` | `apps` | `system` | `amux_server` | `amux_job`
    pub kind: String,
    pub root_pid: u32,
    pub command: String,
    pub cpu_percent: f64,
    pub rss_mb: f64,
    pub n_processes: usize,
    /// The busiest single process in the tree: what a fix should name. The
    /// root is often a shell or a service's main process using no CPU itself.
    pub top_pid: u32,
    pub top_command: String,
    pub top_cpu_percent: f64,
    /// That process's nice value; 10 or more is already low priority.
    pub top_nice: i32,
    /// That process's age. ps's %cpu is CPU time over age, so a process a
    /// second old can read 300% for a moment of real work.
    pub top_elapsed_s: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Utilization {
    pub n_processes: usize,
    /// 100 per logical core.
    pub capacity_percent: f64,
    pub cpu_percent_total: f64,
    pub workers_cpu_percent: f64,
    pub unattributed_cpu_percent: f64,
    /// Unattributed CPU by kind of root process.
    pub by_kind: BTreeMap<String, f64>,
    /// Every worker with a live pane, heaviest CPU first.
    pub workers: Vec<WorkerUse>,
    /// The heaviest root trees no worker owns.
    pub top_unattributed: Vec<OtherUse>,
    pub kinds: BTreeMap<String, String>,
    pub sample_ms: u64,
    pub sampled_at: i64,
}

const KINDS: &[(&str, &str)] = &[
    ("vm", "a virtual machine (Docker Desktop, colima, lima): its CPU is the containers inside, named by `docker stats`"),
    ("detached", "a process tree with no live parent: launchd agents, and processes left running after the shell or worker that started them exited"),
    ("apps", "a macOS app the owner runs (Chrome, Docker Desktop's UI, editors)"),
    ("system", "macOS itself: WindowServer, Spotlight, fseventsd, security scanning"),
    ("amux_server", "the amux server's own process"),
    ("amux_job", "a job the amux server runs for a worker or a schedule (shell schedules, shell runs, probes): its top command names it"),
];

/// What kind of root a process tree hangs from. `comm` is the executable path.
pub fn root_kind(comm: &str, pid: u32, self_pid: u32) -> &'static str {
    let base = comm.rsplit('/').next().unwrap_or(comm);
    if pid == self_pid || matches!(base, "amux-server-rs" | "amux-server") {
        "amux_server"
    } else if comm.contains("Virtualization.VirtualMachine") || base.starts_with("qemu-system") || matches!(base, "vfkit" | "krunkit") {
        "vm"
    } else if comm.starts_with("/Applications/") || comm.contains(".app/Contents/") && !comm.starts_with("/System/") {
        "apps"
    } else if ["/System/", "/usr/libexec/", "/usr/sbin/", "/sbin/", "/Library/Apple/"].iter().any(|p| comm.starts_with(p))
        || matches!(base, "kernel_task" | "launchd")
    {
        "system"
    } else {
        "detached"
    }
}

/// A per-user service manager (`systemd --user`, launchd) starts unrelated
/// services, so it is a boundary like pid 1, never a tree's root. On Linux
/// every process outside a pane hung from `systemd --user`, so the Host
/// strained panel charged an amux deploy build's rustc (181%) to "systemd"
/// and suggested renicing the service manager (2026-10-27).
pub fn is_service_manager(comm: &str) -> bool {
    matches!(comm.rsplit('/').next().unwrap_or(comm), "systemd" | "launchd")
}

/// Walk up from `pid` to a worker pane (`Ok(worker)`) or the topmost ancestor
/// below pid 1 (`Err(root)`). Shared by the CPU attribution and the memory
/// holders, so a process is charged to the same owner in both tables.
fn owner_of(by_pid: &HashMap<u32, &Proc>, panes: &HashMap<u32, String>, self_pid: u32, pid: u32) -> Result<String, u32> {
    let (mut cur, mut top) = (pid, pid);
    for _ in 0..64 {
        if let Some(w) = panes.get(&cur) {
            return Ok(w.clone());
        }
        match by_pid.get(&cur) {
            // The server is a boundary too: each job it runs (a shell
            // schedule, a shell run, a probe) is its own tree, so a lane's
            // watch script does not read as the server's CPU (mixpeek-dev,
            // 2026-11-29: 327% and 462% charged to amux-server-rs while its
            // own threads used 12% to 37% of a core).
            Some(p) if p.ppid > 1
                && p.ppid != cur
                && p.ppid != self_pid
                && !by_pid.get(&p.ppid).is_some_and(|pp| is_service_manager(&pp.comm)) =>
            {
                top = cur;
                cur = p.ppid;
            }
            Some(_) => return Err(cur),
            None => return Err(top),
        }
    }
    Err(cur)
}

/// The kind of tree `root` heads. `comm` is the root's executable path.
fn tree_kind(by_pid: &HashMap<u32, &Proc>, root: u32, comm: &str, self_pid: u32) -> &'static str {
    if root != self_pid && by_pid.get(&root).is_some_and(|r| r.ppid == self_pid) {
        "amux_job"
    } else {
        root_kind(comm, root, self_pid)
    }
}

/// Charge every process to a worker pane or a root tree. Pure, so the
/// attribution is testable without a machine.
pub fn utilization(procs: &[Proc], panes: &HashMap<u32, String>, ncpu: usize, self_pid: u32) -> Utilization {
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let owner = |pid: u32| owner_of(&by_pid, panes, self_pid, pid);
    let mut workers: HashMap<String, WorkerUse> = HashMap::new();
    let mut roots: HashMap<u32, OtherUse> = HashMap::new();
    let mut total = 0.0;
    for p in procs {
        // The sampler's own `ps`, a child of this server, is a few ms old when it
        // reads itself, so Linux's %cpu (cputime over lifetime) puts it at 100 to
        // 400% (mixpeek-dev, 2026-12-05: every sample showed a new ps pid as an
        // amux_job on a box the guard already read as critical). It is not load.
        if p.ppid == self_pid && p.comm.rsplit('/').next() == Some("ps") {
            continue;
        }
        total += p.pcpu;
        let rss = p.rss_kb as f64 / 1024.0;
        match owner(p.pid) {
            Ok(w) => {
                let e = workers.entry(w.clone()).or_insert(WorkerUse { name: w, cpu_percent: 0.0, rss_mb: 0.0, n_processes: 0 });
                e.cpu_percent += p.pcpu;
                e.rss_mb += rss;
                e.n_processes += 1;
            }
            Err(root) => {
                let comm = by_pid.get(&root).map(|r| r.comm.as_str()).unwrap_or(p.comm.as_str());
                let e = roots.entry(root).or_insert_with(|| OtherUse {
                    kind: tree_kind(&by_pid, root, comm, self_pid).to_string(),
                    root_pid: root,
                    command: comm.chars().take(160).collect(),
                    cpu_percent: 0.0,
                    rss_mb: 0.0,
                    n_processes: 0,
                    top_pid: p.pid,
                    top_command: p.comm.chars().take(160).collect(),
                    top_cpu_percent: p.pcpu,
                    top_nice: p.nice,
                    top_elapsed_s: p.elapsed_s,
                });
                if p.pcpu > e.top_cpu_percent {
                    e.top_pid = p.pid;
                    e.top_command = p.comm.chars().take(160).collect();
                    e.top_cpu_percent = p.pcpu;
                    e.top_nice = p.nice;
                    e.top_elapsed_s = p.elapsed_s;
                }
                e.cpu_percent += p.pcpu;
                e.rss_mb += rss;
                e.n_processes += 1;
            }
        }
    }
    let round = |x: f64| (x * 10.0).round() / 10.0;
    let mut workers: Vec<WorkerUse> = workers.into_values().map(|mut w| { w.cpu_percent = round(w.cpu_percent); w.rss_mb = round(w.rss_mb); w }).collect();
    workers.sort_by(|a, b| b.cpu_percent.partial_cmp(&a.cpu_percent).unwrap_or(std::cmp::Ordering::Equal).then(a.name.cmp(&b.name)));
    let mut by_kind: BTreeMap<String, f64> = KINDS.iter().map(|(k, _)| (k.to_string(), 0.0)).collect();
    for r in roots.values() {
        *by_kind.entry(r.kind.clone()).or_default() += r.cpu_percent;
    }
    for v in by_kind.values_mut() {
        *v = round(*v);
    }
    let mut others: Vec<OtherUse> = roots.into_values().map(|mut r| {
        r.cpu_percent = round(r.cpu_percent);
        r.rss_mb = round(r.rss_mb);
        r.top_cpu_percent = round(r.top_cpu_percent);
        r
    }).collect();
    others.sort_by(|a, b| b.cpu_percent.partial_cmp(&a.cpu_percent).unwrap_or(std::cmp::Ordering::Equal).then(a.root_pid.cmp(&b.root_pid)));
    others.truncate(10);
    let workers_cpu: f64 = workers.iter().map(|w| w.cpu_percent).sum();
    Utilization {
        n_processes: procs.len(),
        capacity_percent: (ncpu.max(1) * 100) as f64,
        cpu_percent_total: round(total),
        workers_cpu_percent: round(workers_cpu),
        unattributed_cpu_percent: round((total - workers_cpu).max(0.0)),
        by_kind,
        workers,
        top_unattributed: others,
        kinds: KINDS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        sample_ms: 0,
        sampled_at: chrono::Utc::now().timestamp(),
    }
}

/// One `ps` and one `tmux list-panes -a`: the whole input for both the
/// runaway check and the utilization. None when `ps` did not run.
fn sample_procs() -> Option<(Vec<Proc>, HashMap<u32, String>)> {
    let ps = run("ps", PS_ARGS)?;
    let mut panes = run("tmux", &["list-panes", "-a", "-F", "#{session_name} #{pane_pid}"]).map(|s| parse_panes(&s)).unwrap_or_default();
    let procs = parse_ps(&ps);
    add_tool_hosts(&mut panes, &procs);
    Some((procs, panes))
}

/// A worker's commands run under its tool host ([`crate::tool_host`]), not under
/// its pane, so the host counts as one more root of that worker.
fn add_tool_hosts(panes: &mut HashMap<u32, String>, procs: &[Proc]) {
    if panes.is_empty() {
        return; // no pane map: nothing here is attributed to workers
    }
    let is_host = |pid: u32| procs.iter().any(|p| p.pid == pid && crate::tool_host::is_runner(&p.comm));
    panes.extend(crate::tool_host::host_pids(&crate::config::amux_home(), is_host));
}

/// A sample at most `max_age_s` old: the tick's when fresh, else a new one.
/// Blocking (one `ps`); call from `spawn_blocking`.
pub fn utilization_fresh(max_age_s: i64) -> Option<Utilization> {
    let now = chrono::Utc::now().timestamp();
    if let Some(u) = current().and_then(|p| p.utilization).filter(|u| now - u.sampled_at <= max_age_s) {
        return Some(u);
    }
    let t = std::time::Instant::now();
    let (procs, panes) = sample_procs()?;
    let ncpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mut u = utilization(&procs, &panes, ncpu, std::process::id());
    u.sample_ms = t.elapsed().as_millis() as u64;
    Some(u)
}

// ---- memory holders (by footprint) -------------------------------------------
//
// AF-1683 / mixpeek/amux#505. From 2026-11-27 the Mac's swap sat at 97 to 98%
// for four days and the resources boundary refused 156 heavy commands. The
// holder was macOS's own fseventsd: 74 GB of footprint, 65 GB of it compressed
// or swapped, about 9.5 GB resident. Every amux table ranked memory by `ps`
// RSS, so it read as "large but not the problem", and the first diagnosis sent
// to the owner was "too many workers". Footprint (`top`'s MEM column, the
// kernel's phys_footprint, the number Activity Monitor shows) includes the
// compressed and swapped pages that RSS leaves out, so the holders here are
// ranked by it and each row carries both.

/// Seconds between footprint samples. One `top -l 1` costs about a second of
/// system CPU on a 1400-process Mac, so it runs every few ticks, not every tick.
fn footprint_every_secs() -> i64 { env_f64("AMUX_FOOTPRINT_SAMPLE_SECS", 120.0) as i64 }
/// A non-worker process holding at least this share of RAM by footprint...
pub fn hog_share() -> f64 { env_f64("AMUX_MEMORY_HOG_SHARE", 0.25) }
/// ...for at least this long fails `host.no_process_hoards_memory`.
pub fn hog_secs() -> i64 { env_f64("AMUX_MEMORY_HOG_SECS", 3600.0) as i64 }
/// A cleared hog stays listed this long so its incident heals by name.
const CLEARED_KEEP_S: i64 = 7200;
/// Holders published per sample.
const HOLDERS_KEEP: usize = 10;

/// One process, ranked by footprint.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MemoryHolder {
    pub pid: u32,
    /// Executable base name.
    pub name: String,
    /// Executable path, from `ps`.
    pub command: String,
    /// `worker` | `amux_server` | `amux_job` | `system` | `apps` | `vm` | `detached`
    pub kind: String,
    /// The worker whose pane it runs under, when `kind` is `worker`.
    pub worker: Option<String>,
    /// Resident plus compressed plus swapped: what Activity Monitor shows.
    pub footprint_mb: f64,
    /// `ps` RSS. Footprint minus this is what is compressed or swapped out.
    pub resident_mb: f64,
    /// macOS: top's CMPRS. Linux: VmSwap.
    pub compressed_mb: f64,
    pub share_of_ram: f64,
    /// Seconds this process has held at least `hog_share` of RAM; None below it.
    pub held_over_share_s: Option<i64>,
}

/// A process that held over the share for the window and is now gone or under it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ClearedHolder {
    pub key: String,
    pub cleared_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MemoryHolders {
    pub measured: bool,
    pub why_unmeasured: Option<String>,
    /// Processes whose footprint was read this sample.
    pub n_considered: usize,
    /// `top` (macOS) or `/proc` (Linux).
    pub source: String,
    pub ram_total_mb: Option<f64>,
    /// Largest footprint first, every kind including the system.
    pub holders: Vec<MemoryHolder>,
    /// One sentence naming the largest holder: what the resources boundary prints.
    pub largest: Option<String>,
    /// Non-worker processes over `hog_share` of RAM for `hog_secs` or more.
    pub hogs: Vec<MemoryHolder>,
    pub cleared: Vec<ClearedHolder>,
    pub hog_share: f64,
    pub hog_secs: i64,
    pub sample_ms: u64,
    pub sampled_at: i64,
}

/// What a kind is, in the words a refusal uses.
pub fn kind_phrase(kind: &str, worker: Option<&str>) -> String {
    match kind {
        "worker" => format!("worker {}", worker.unwrap_or("?")),
        "amux_server" => "the amux server".into(),
        "amux_job" => "a job the amux server runs".into(),
        "system" => "the system, not a worker".into(),
        "apps" => "an app the owner runs, not a worker".into(),
        "vm" => "a virtual machine".into(),
        _ => "a detached process no worker owns".into(),
    }
}

/// The incident key for one holder: name and pid, so a restarted daemon is a new incident.
pub fn holder_key(h: &MemoryHolder) -> String {
    format!("{}:{}", h.name, h.pid)
}

fn gb(mb: f64) -> String {
    format!("{:.1} GB", mb / 1024.0)
}

/// The sentence the boundary prints. Pure.
pub fn largest_sentence(h: &MemoryHolder) -> String {
    let off = (h.footprint_mb - h.resident_mb).max(0.0);
    format!(
        "Largest memory holder: {} (pid {}, {}) with a {} footprint, {} of it compressed or swapped, {} resident ({:.0}% of RAM).",
        h.name, h.pid, kind_phrase(&h.kind, h.worker.as_deref()), gb(h.footprint_mb), gb(off), gb(h.resident_mb), 100.0 * h.share_of_ram
    )
}

/// `top -l 1 -o mem -stats pid,mem,cmprs,command` rows: (pid, footprint MiB, compressed MiB).
/// MEM is phys_footprint, which already includes the compressed pages, so the
/// two are never added. Pure.
pub fn parse_top_footprint(text: &str) -> Vec<(u32, f64, f64)> {
    let mib = |f: &str| top_size_mib(f.trim_end_matches(['+', '-']));
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 4 {
                return None;
            }
            let pid = f[0].trim_end_matches('*').parse().ok()?;
            Some((pid, mib(f[1])?, mib(f[2])?))
        })
        .collect()
}

/// `1684M`, `74G`, `582K`, `0B` -> MiB.
fn top_size_mib(f: &str) -> Option<f64> {
    let (num, mult) = match f.chars().last()? {
        'B' => (&f[..f.len() - 1], 1.0 / 1048576.0),
        'K' => (&f[..f.len() - 1], 1.0 / 1024.0),
        'M' => (&f[..f.len() - 1], 1.0),
        'G' => (&f[..f.len() - 1], 1024.0),
        'T' => (&f[..f.len() - 1], 1048576.0),
        _ => return None,
    };
    num.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0).map(|v| v * mult)
}

/// Linux `/proc/<pid>/status`: (VmRSS + VmSwap, VmSwap) in MiB.
pub fn parse_proc_status_footprint(status: &str) -> Option<(f64, f64)> {
    let kb = |k: &str| status.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<f64>().ok());
    let rss = kb("VmRSS:")?;
    let swap = kb("VmSwap:").unwrap_or(0.0);
    Some(((rss + swap) / 1024.0, swap / 1024.0))
}

/// Rank `foot` (pid, footprint MiB, compressed MiB) and charge each process to
/// its owner from the same `ps` + panes the CPU table uses. Pure.
pub fn rank_holders(foot: &[(u32, f64, f64)], procs: &[Proc], panes: &HashMap<u32, String>, self_pid: u32, ram_total_mb: Option<f64>) -> Vec<MemoryHolder> {
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut out: Vec<MemoryHolder> = foot
        .iter()
        .map(|&(pid, fp, cmp)| {
            let me = by_pid.get(&pid);
            let command = me.map(|p| p.comm.clone()).unwrap_or_default();
            let (kind, worker) = match owner_of(&by_pid, panes, self_pid, pid) {
                Ok(w) => ("worker", Some(w)),
                Err(root) => {
                    let comm = by_pid.get(&root).map(|r| r.comm.as_str()).unwrap_or(command.as_str());
                    (tree_kind(&by_pid, root, comm, self_pid), None)
                }
            };
            let round = |x: f64| (x * 10.0).round() / 10.0;
            MemoryHolder {
                pid,
                name: command.rsplit('/').next().unwrap_or("").chars().take(60).collect::<String>(),
                command: command.chars().take(160).collect(),
                kind: kind.to_string(),
                worker,
                footprint_mb: round(fp),
                resident_mb: round(me.map(|p| p.rss_kb as f64 / 1024.0).unwrap_or(0.0)),
                compressed_mb: round(cmp),
                share_of_ram: ram_total_mb.filter(|t| *t > 0.0).map(|t| ((fp / t) * 1000.0).round() / 1000.0).unwrap_or(0.0),
                held_over_share_s: None,
            }
        })
        .filter(|h| !h.name.is_empty() || h.footprint_mb > 0.0)
        .collect();
    for h in &mut out {
        if h.name.is_empty() {
            h.name = format!("pid {}", h.pid);
        }
    }
    out.sort_by(|a, b| b.footprint_mb.partial_cmp(&a.footprint_mb).unwrap_or(std::cmp::Ordering::Equal).then(a.pid.cmp(&b.pid)));
    out
}

/// Since when each non-worker holder has been over `share` of RAM, keyed by
/// [`holder_key`], and which held ones cleared. Sets `held_over_share_s`;
/// returns (hogs held for `secs` or more, newly over the share, newly held
/// past `secs`, newly cleared). `streaks` maps a key to (since, reported held);
/// it and `cleared` are what the caller keeps between samples.
pub type Streaks = HashMap<String, (i64, bool)>;
pub fn track_hogs(
    holders: &mut [MemoryHolder],
    streaks: &mut Streaks,
    cleared: &mut Vec<ClearedHolder>,
    now: i64,
    share: f64,
    secs: i64,
) -> (Vec<MemoryHolder>, Vec<MemoryHolder>, Vec<MemoryHolder>, Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let (mut hogs, mut fresh, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for h in holders.iter_mut() {
        if h.kind == "worker" || h.share_of_ram < share {
            continue;
        }
        let key = holder_key(h);
        let entry = streaks.entry(key.clone()).or_insert_with(|| {
            fresh.push(h.clone());
            (now, false)
        });
        let since = entry.0;
        h.held_over_share_s = Some(now - since);
        seen.insert(key.clone());
        if now - since >= secs {
            if !entry.1 {
                entry.1 = true;
                held.push(h.clone());
            }
            cleared.retain(|c| c.key != key);
            hogs.push(h.clone());
        }
    }
    let mut gone = Vec::new();
    streaks.retain(|k, (_, was_held)| {
        let keep = seen.contains(k);
        if !keep && *was_held {
            gone.push(k.clone());
        }
        keep
    });
    for k in &gone {
        cleared.push(ClearedHolder { key: k.clone(), cleared_at: now });
    }
    cleared.retain(|c| now - c.cleared_at <= CLEARED_KEEP_S);
    (hogs, fresh, held, gone)
}

fn ram_total_mb() -> Option<f64> {
    run("sysctl", &["-n", "hw.memsize"])
        .and_then(|s| s.trim().parse::<f64>().ok().map(|b| b / 1048576.0))
        .or_else(|| {
            let m = std::fs::read_to_string("/proc/meminfo").ok()?;
            let kb: f64 = m.lines().find(|l| l.starts_with("MemTotal:"))?.split_whitespace().nth(1)?.parse().ok()?;
            Some(kb / 1024.0)
        })
}

/// Footprint per process: `top` on macOS (the largest 20 by MEM), `/proc` on Linux.
/// (pid, footprint MiB, compressed or swapped MiB) per process.
type Footprints = Vec<(u32, f64, f64)>;

fn sample_footprints(procs: &[Proc]) -> Result<(Footprints, &'static str), String> {
    if cfg!(target_os = "macos") {
        let out = run("top", &["-l", "1", "-n", "20", "-o", "mem", "-stats", "pid,mem,cmprs,command"])
            .ok_or_else(|| "top did not run".to_string())?;
        let rows = parse_top_footprint(&out);
        if rows.is_empty() {
            return Err("top returned no parseable process rows".into());
        }
        Ok((rows, "top"))
    } else {
        let rows: Vec<_> = procs
            .iter()
            .filter_map(|p| {
                let s = std::fs::read_to_string(format!("/proc/{}/status", p.pid)).ok()?;
                let (fp, sw) = parse_proc_status_footprint(&s)?;
                Some((p.pid, fp, sw))
            })
            .collect();
        if rows.is_empty() {
            return Err("no /proc/<pid>/status could be read".into());
        }
        Ok((rows, "proc"))
    }
}

type HogState = (Streaks, Vec<ClearedHolder>, Option<MemoryHolders>);

fn hog_state() -> &'static Mutex<HogState> {
    static S: OnceLock<Mutex<HogState>> = OnceLock::new();
    S.get_or_init(|| Mutex::new((HashMap::new(), Vec::new(), None)))
}

/// The latest footprint sample, resampled when older than
/// `AMUX_FOOTPRINT_SAMPLE_SECS`. Blocking; call from the tick's blocking task.
fn memory_holders_tick(procs: &[Proc], panes: &HashMap<u32, String>, self_pid: u32) -> Option<MemoryHolders> {
    let now = chrono::Utc::now().timestamp();
    let mut st = hog_state().lock().ok()?;
    if let Some(m) = &st.2 {
        if now - m.sampled_at < footprint_every_secs() {
            return Some(m.clone());
        }
    }
    let t = std::time::Instant::now();
    let ram = ram_total_mb();
    let (share, secs) = (hog_share(), hog_secs());
    let snap = match sample_footprints(procs) {
        Ok((rows, source)) => {
            let mut holders = rank_holders(&rows, procs, panes, self_pid, ram);
            let n = holders.len();
            let (streaks, cleared, _) = &mut *st;
            let (hogs, fresh, held, gone) = track_hogs(&mut holders, streaks, cleared, now, share, secs);
            for h in &fresh {
                tracing::warn!(target: "amux::host_guard", verdict = "memory_holder_over_share", pid = h.pid, name = %h.name,
                    kind = %h.kind, footprint_mb = h.footprint_mb, resident_mb = h.resident_mb, share_of_ram = h.share_of_ram,
                    measured = true, n_considered = n,
                    "{} (pid {}, {}) holds {:.0}% of RAM by footprint ({} footprint, {} resident)",
                    h.name, h.pid, kind_phrase(&h.kind, h.worker.as_deref()), 100.0 * h.share_of_ram, gb(h.footprint_mb), gb(h.resident_mb));
            }
            for h in &held {
                tracing::warn!(target: "amux::host_guard", verdict = "memory_holder_held", pid = h.pid, name = %h.name,
                    kind = %h.kind, footprint_mb = h.footprint_mb, share_of_ram = h.share_of_ram, held_s = h.held_over_share_s,
                    measured = true, n_considered = n, "{} has held over {:.0}% of RAM for {}s", h.name, 100.0 * share, secs);
            }
            for k in &gone {
                tracing::info!(target: "amux::host_guard", verdict = "memory_holder_cleared", key = %k, measured = true,
                    n_considered = n, "{k} no longer holds over {:.0}% of RAM", 100.0 * share);
            }
            holders.truncate(HOLDERS_KEEP);
            MemoryHolders {
                measured: true,
                why_unmeasured: if ram.is_none() { Some("total RAM unread, so share_of_ram is 0 and no hog can be judged".into()) } else { None },
                n_considered: n,
                source: source.into(),
                ram_total_mb: ram,
                largest: holders.first().map(largest_sentence),
                holders,
                hogs,
                cleared: st.1.clone(),
                hog_share: share,
                hog_secs: secs,
                sample_ms: t.elapsed().as_millis() as u64,
                sampled_at: now,
            }
        }
        Err(why) => {
            tracing::warn!(target: "amux::host_guard", verdict = "memory_holders_unmeasured", why = %why, measured = false,
                n_considered = 0, "process footprints could not be read, so no memory holder can be named");
            MemoryHolders {
                measured: false, why_unmeasured: Some(why), n_considered: 0, source: String::new(), ram_total_mb: ram,
                holders: vec![], largest: None, hogs: vec![], cleared: st.1.clone(), hog_share: share, hog_secs: secs,
                sample_ms: t.elapsed().as_millis() as u64, sampled_at: now,
            }
        }
    };
    st.2 = Some(snap.clone());
    Some(snap)
}

pub fn renice(pid: u32) -> Result<(), String> {
    let out = std::process::Command::new("renice")
        .args(["-n", &RENICE_TO.to_string(), "-p", &pid.to_string()])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().chars().take(120).collect())
    }
}

/// Processes under a worker pane (pane roots included) running above `to`,
/// with how many pane processes were considered. Agent CLIs are included: the
/// reserve is about the server outranking the fleet, not about one tool.
/// Never this server, a secondary amux server, or tmux. Pure.
pub fn reserve_targets(procs: &[Proc], panes: &HashMap<u32, String>, to: impl Fn(&str) -> i32, self_pid: u32) -> (Vec<(u32, i32)>, usize) {
    let parent: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let under_pane = |mut pid: u32| -> Option<&String> {
        for _ in 0..64 {
            if let Some(w) = panes.get(&pid) {
                return Some(w);
            }
            match parent.get(&pid) {
                Some(&pp) if pp > 1 => pid = pp,
                _ => return None,
            }
        }
        None
    };
    let mut considered = 0;
    let mut out = Vec::new();
    for p in procs {
        if p.pid == self_pid {
            continue;
        }
        let Some(worker) = under_pane(p.pid) else { continue };
        let base = p.comm.rsplit('/').next().unwrap_or(&p.comm);
        // A tool host stays at nice 0: a child can only be started at or below
        // its host's priority, and `high` means 0.
        if base.starts_with("amux-server") || base == "tmux" || crate::tool_host::is_runner(base) {
            continue;
        }
        considered += 1;
        let to = to(worker);
        if p.nice < to {
            out.push((p.pid, to));
        }
    }
    (out, considered)
}

fn set_nice(pid: u32, to: i32) -> Result<(), String> {
    // SAFETY: setpriority only changes another process's scheduling priority;
    // it reads and writes no memory of ours. Raising nice needs no privilege.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, to) };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error().to_string()) }
}

fn keep_reserve(procs: &[Proc], panes: &HashMap<u32, String>) -> Option<Reserve> {
    let to = worker_nice();
    if panes.is_empty() {
        return None;
    }
    if to == 0 {
        return Some(Reserve { nice: 0, n_considered: 0, lowered: 0, failed: 0, first_error: None });
    }
    // A worker set to `high` priority (AMUX_WORKER_PRIORITY) keeps nice 0.
    let home = crate::config::amux_home();
    let per: HashMap<&str, i32> = panes.values().map(|w| (w.as_str(), crate::tool_host::priority_of(&home, w).nice(to))).collect();
    let (targets, considered) = reserve_targets(procs, panes, |w| per.get(w).copied().unwrap_or(to), std::process::id());
    let (mut lowered, mut failed, mut first_error) = (0, 0, None);
    for (pid, to) in targets {
        match set_nice(pid, to) {
            Ok(()) => lowered += 1,
            Err(e) => {
                failed += 1;
                first_error.get_or_insert(e);
            }
        }
    }
    if lowered > 0 {
        tracing::info!(target: "amux::host_guard", verdict = "host_reserve_lowered", nice = to, lowered, failed,
            measured = true, n_considered = considered,
            "held {lowered} worker process(es) at nice {to} so the server keeps the CPU under load");
    }
    if failed > 0 {
        tracing::warn!(target: "amux::host_guard", verdict = "host_reserve_failed", nice = to, failed,
            error = first_error.as_deref().unwrap_or(""), measured = true, n_considered = considered,
            "could not lower {failed} worker process(es) to nice {to}");
    }
    Some(Reserve { nice: to, n_considered: considered, lowered, failed, first_error })
}

fn check_runaways(level: Level, procs: &[Proc], panes: &HashMap<u32, String>) -> (Vec<Runaway>, usize) {
    if panes.is_empty() {
        return (vec![], 0);
    }
    let (found, considered) = find_runaways(procs, panes, runaway_min_secs(), runaway_avg_cores());
    let act = level >= Level::Strained && renice_enabled();
    let runaways = found
        .into_iter()
        .take(50)
        .map(|(worker, p, avg)| {
            let action = if p.nice >= RENICE_TO {
                "already_low".to_string()
            } else if !act {
                "report_only".to_string()
            } else {
                match renice(p.pid) {
                    Ok(()) => {
                        tracing::warn!(target: "amux::host_guard", verdict = "host_runaway_reniced", worker = %worker, pid = p.pid,
                            command = %p.comm, avg_cores = format!("{avg:.2}"), elapsed_s = p.elapsed_s as u64, host = level.as_str(),
                            measured = true, n_considered = considered,
                            "worker tool process has averaged {avg:.2} cores for {}s; lowered its priority to nice {RENICE_TO}", p.elapsed_s as u64);
                        "reniced".to_string()
                    }
                    Err(e) => format!("renice_failed: {e}"),
                }
            };
            Runaway { worker, pid: p.pid, command: p.comm.chars().take(160).collect(), elapsed_s: p.elapsed_s as u64,
                      avg_cores: (avg * 100.0).round() / 100.0, nice: p.nice, action }
        })
        .collect();
    (runaways, considered)
}

/// A job the server runs above this much CPU is named once in the log, so a
/// sweep can see which schedule or shell run loaded the machine.
const HEAVY_JOB_PERCENT: f64 = 100.0;

/// A job's busiest process must be at least this old to be named: on
/// mixpeek-dev a sub-second `ps` read 300% (2026-11-29).
const HEAVY_JOB_MIN_AGE_S: f64 = 10.0;

/// Jobs over `HEAVY_JOB_PERCENT` not seen in the last tick, by root pid.
pub fn newly_heavy_jobs(u: &Utilization, seen: &mut std::collections::HashSet<u32>) -> Vec<OtherUse> {
    let heavy: Vec<&OtherUse> = u.top_unattributed.iter()
        .filter(|o| o.kind == "amux_job" && o.cpu_percent >= HEAVY_JOB_PERCENT && o.top_elapsed_s >= HEAVY_JOB_MIN_AGE_S)
        .collect();
    let fresh = heavy.iter().filter(|o| !seen.contains(&o.root_pid)).map(|o| (*o).clone()).collect();
    *seen = heavy.iter().map(|o| o.root_pid).collect();
    fresh
}

fn log_heavy_jobs(u: &Utilization) {
    static SEEN: OnceLock<Mutex<std::collections::HashSet<u32>>> = OnceLock::new();
    let Ok(mut seen) = SEEN.get_or_init(Default::default).lock() else { return };
    for o in newly_heavy_jobs(u, &mut seen) {
        tracing::warn!(target: "amux::host_guard", verdict = "amux_job_heavy", root_pid = o.root_pid, cpu_percent = o.cpu_percent,
            top_pid = o.top_pid, top_command = %o.top_command, n_processes = o.n_processes, measured = true, n_considered = u.n_processes,
            "a job the server runs is using {:.0}% CPU; it is charged to amux_job, not to the server", o.cpu_percent);
    }
}

// ---- tick -------------------------------------------------------------------

async fn tick() {
    let prev = slot().read().ok().and_then(|g| g.as_ref().map(|p| p.level));
    let (readings, (level, reasons), (runaways, considered), utilization, memory, reserve, process_starts, profile) = tokio::task::spawn_blocking(|| {
        let r = sample_readings();
        let c = classify(&r);
        let t = std::time::Instant::now();
        let (rw, u, m, res, starts, prof) = match sample_procs() {
            Some((procs, panes)) => {
                let rw = check_runaways(c.0, &procs, &panes);
                let res = keep_reserve(&procs, &panes);
                let mut u = utilization(&procs, &panes, r.ncpu, std::process::id());
                u.sample_ms = t.elapsed().as_millis() as u64;
                let m = memory_holders_tick(&procs, &panes, std::process::id());
                let starts = super::process_starts::sample(&procs, &panes);
                let prof = super::host_profile::sample(&procs, &panes);
                super::star_share::cores(&procs, &panes, &prof.workers);
                (rw, Some(u), m, res, starts, Some(prof))
            }
            None => ((vec![], 0), None, None, None, None, None),
        };
        (r, c, rw, u, m, res, starts, prof)
    })
    .await
    .unwrap_or_else(|_| (Readings::default(), (Level::Ok, vec![]), (vec![], 0), None, None, None, None, None));
    // The sample is what `amux resources` serves, so a slow one is the thing a
    // worker waits on at the worst moment (it took 71s per request before the
    // tick cached it, 2026-10-17).
    match &utilization {
        Some(u) if u.sample_ms > SLOW_SAMPLE_MS => tracing::warn!(target: "amux::host_guard", verdict = "host_utilization_slow",
            sample_ms = u.sample_ms, n_processes = u.n_processes, measured = true, n_considered = u.n_processes,
            "one ps + tmux sample took {}ms over {} processes", u.sample_ms, u.n_processes),
        None => tracing::warn!(target: "amux::host_guard", verdict = "host_utilization_unmeasured", measured = false,
            n_considered = 0, "ps did not run, so worker utilization is unknown this tick"),
        _ => {}
    }
    if let Some(u) = &utilization {
        log_heavy_jobs(u);
    }
    if let Some(s) = &process_starts {
        super::process_starts::log(s);
    }
    if let Some(p) = &profile {
        super::host_profile::log(p);
    }
    let measured = readings.load5.is_some() || readings.mem_level.is_some() || readings.disk_free_gb.is_some();
    let missing = missing_probes(&readings);
    if !missing.is_empty() {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(target: "amux::host_guard", verdict = "host_guard_probe_missing", missing = %missing.join(","),
                measured, n_considered = 3, "host guard judges pressure without these readings; a level of ok here is partial");
        }
    }
    if measured && prev != Some(level) {
        let from = prev.map(Level::as_str).unwrap_or("unknown");
        if level > Level::Ok {
            // Name the busiest process outside the workers, so a log sweep sees
            // what was using the machine, not only that it was busy.
            let top = utilization.as_ref().and_then(|u| u.top_unattributed.first());
            tracing::warn!(target: "amux::host_guard", verdict = "host_pressure_changed", from, to = level.as_str(),
                reasons = %reasons.join("; "), measured = true, n_considered = 3,
                top_unattributed_pid = top.map(|o| o.top_pid), top_unattributed_command = top.map(|o| o.top_command.as_str()),
                top_unattributed_cpu = top.map(|o| o.top_cpu_percent), top_unattributed_root = top.map(|o| o.command.as_str()),
                largest_memory_holder = memory.as_ref().and_then(|m| m.largest.as_deref()),
                "host pressure {from} -> {}", level.as_str());
        } else {
            tracing::info!(target: "amux::host_guard", verdict = "host_pressure_changed", from, to = level.as_str(),
                measured = true, n_considered = 3, "host pressure {from} -> ok");
        }
    }
    let snap = HostPressure {
        level,
        reasons,
        readings,
        measured,
        why_unmeasured: if !measured {
            Some("no probe (load, memory, disk) produced a reading".to_string())
        } else if !missing.is_empty() {
            Some(format!("partial: no {} reading, so the level ignores it", missing.join(" or ")))
        } else {
            None
        },
        n_considered: considered,
        runaways,
        utilization,
        memory,
        deferred: BTreeMap::new(),
        reserve,
        process_starts,
        profile,
        sampled_at: chrono::Utc::now().timestamp(),
    };
    if let Ok(mut g) = slot().write() {
        *g = Some(snap);
    }
}

/// Every 30s: the level has to be fresh for `admit_automation` to trust it.
pub fn spawn() -> super::PeriodicTask {
    super::spawn_periodic(JOB, 30, || async { tick().await })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_loop_reads_as_held_for_the_window_and_not_after() {
        let name = format!("test-loop-{}", ulid::Ulid::new());
        assert!(!deferred_within(&name, 300));
        let now = chrono::Utc::now().timestamp();
        deferrals().lock().unwrap().1.insert(name.clone(), now - 100);
        assert!(deferred_within(&name, 300));
        assert!(!deferred_within(&name, 60));
    }


    /// Live probe of THIS machine, report-only (level Ok never renices).
    /// `cargo test -p amux-server --lib -- --ignored host_guard_live_probe --nocapture`
    #[test]
    #[ignore]
    fn host_guard_live_probe() {
        let r = sample_readings();
        let (level, reasons) = classify(&r);
        let (procs, panes) = sample_procs().expect("ps runs on a real host");
        let (runaways, considered) = check_runaways(Level::Ok, &procs, &panes);
        let u = utilization(&procs, &panes, r.ncpu, std::process::id());
        println!("cpu {} of {}: workers {} unattributed {} {:?}", u.cpu_percent_total, u.capacity_percent, u.workers_cpu_percent, u.unattributed_cpu_percent, u.by_kind);
        println!("readings {r:?}\nlevel {level:?} {reasons:?}\nconsidered {considered}");
        for x in &runaways {
            println!("  {} pid {} {:.2} cores {}s nice {} [{}] {}", x.worker, x.pid, x.avg_cores, x.elapsed_s, x.nice, x.action, x.command);
        }
        let m = memory_holders_tick(&procs, &panes, std::process::id()).expect("a footprint sample");
        println!("memory {}", serde_json::to_string(&serde_json::json!({"memory": m})).unwrap_or_default());
        assert!(m.measured, "footprints read on a real host: {:?}", m.why_unmeasured);
        assert!(r.load5.is_some() && r.disk_free_gb.is_some(), "probes must read on a real host");
        assert!(runaways.iter().all(|x| x.action != "reniced"), "an ok-level check must never renice");
    }

    #[test]
    fn classify_takes_the_worst_reading_and_names_it() {
        let r = Readings { ncpu: 28, load1: Some(40.0), load5: Some(42.0), mem_level: Some(1), disk_free_gb: Some(565.0) };
        let (l, why) = classify(&r);
        assert_eq!(l, Level::Strained, "{why:?}");
        assert!(why[0].contains("1.50/core"), "{why:?}");
        let r = Readings { ncpu: 28, load5: Some(10.0), mem_level: Some(4), disk_free_gb: Some(565.0), ..Default::default() };
        assert_eq!(classify(&r).0, Level::Critical);
        let r = Readings { ncpu: 28, load5: Some(10.0), mem_level: Some(1), disk_free_gb: Some(5.0), ..Default::default() };
        let (l, why) = classify(&r);
        assert_eq!((l, why.len()), (Level::Critical, 1));
        assert!(why[0].contains("GiB free"));
        // A probe that did not run is not pressure.
        assert_eq!(classify(&Readings { ncpu: 8, ..Default::default() }), (Level::Ok, vec![]));
    }

    #[test]
    fn probe_parsers_read_real_formats() {
        assert_eq!(parse_loadavg("{ 18.59 31.13 39.70 }\n"), Some((18.59, 31.13)));
        assert_eq!(parse_loadavg("0.50 0.40 0.30 1/200 999"), Some((0.5, 0.4)));
        assert_eq!(parse_cputime("336:10.17"), Some(336.0 * 60.0 + 10.17));
        assert_eq!(parse_etime("03-19:48:29"), Some(3.0 * 86400.0 + 19.0 * 3600.0 + 48.0 * 60.0 + 29.0));
        assert_eq!(parse_etime("19:43"), Some(19.0 * 60.0 + 43.0));
        assert_eq!(parse_etime("garbage"), None);
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/disk3s5 1953000000 1300000000 592445440 70% /System/Volumes/Data\n";
        assert!((parse_df_free_gb(df).unwrap() - 565.0).abs() < 1.0);
        assert_eq!(linux_mem_level("MemTotal: 1000 kB\nMemAvailable: 30 kB\n"), Some(4));
        assert_eq!(linux_mem_level("MemTotal: 1000 kB\nMemAvailable: 500 kB\n"), Some(1));
    }

    #[test]
    fn only_long_hot_tool_processes_under_a_worker_pane_are_runaways() {
        let ps = "\
  100     1   0:01.00   02:00:00  0  2048   0.1 tmux
  200   100   5:00.00   02:00:00  0  1024   0.0 -bash
  201   200  30:00.00   02:00:00  0 409600 12.0 claude
  300   201  73:00.00   01:13:00  0  4096  99.0 grep
  301   201   0:10.00   01:13:00  0   512   0.0 sleep
  302   201   5:00.00   00:05:00  0 204800 150.0 cargo
  400     1 9000:00.00  03-00:00:00 0 8388608 250.0 VirtualMachine
";
        let procs = parse_ps(ps);
        assert_eq!(procs.len(), 7);
        let panes = parse_panes("amux-mixpeek-homepage-claude 200\nother 999\n");
        assert_eq!(panes.get(&200).map(String::as_str), Some("mixpeek-homepage-claude"));
        let (found, considered) = find_runaways(&procs, &panes, 900.0, 0.8);
        // grep (73 min at ~1 core) is found; sleep is idle, cargo too young,
        // claude is the agent itself, the VM is not under any worker.
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].0.as_str(), found[0].1.pid), ("mixpeek-homepage-claude", 300));
        assert_eq!(considered, 3);
    }

    #[test]
    fn the_reserve_lowers_every_pane_process_below_the_worker_nice_and_nothing_else() {
        // A pane (root 200) with the agent, a short rustc (the class the
        // runaway rule never caught), one already at 10 and one already at 5;
        // a secondary amux server and a tmux started from the pane; the tmux
        // server; this server (900) and its child; a Docker VM; Tailscale.
        let ps = "\
  100     1   0:01.00   02:00:00  0  2048   0.1 /usr/local/bin/tmux
  200   100   5:00.00   02:00:00  0  1024   0.0 -bash
  201   200  30:00.00   02:00:00  0 409600 12.0 claude
  202   201   0:20.00   00:00:20  0  4096 400.0 rustc
  203   201   9:00.00   01:00:00 10  4096  99.0 grep
  204   201   0:01.00   00:10:00  5   512   0.0 sleep
  205   201   0:01.00   00:10:00  0  9000   3.0 /Users/x/.local/bin/amux-server-rs
  206   201   0:01.00   00:10:00  0   900   0.0 tmux
  900     1  90:00.00   05:00:00  0 990000 85.0 /Users/x/.local/bin/amux-server-rs
  901   900   0:00.10   00:00:01  0   512   1.0 git
  400     1 9000:00.00  03-00:00:00 0 8388608 250.0 VirtualMachine
  500     1   9:00.00   03-00:00:00 0 20000   5.0 io.tailscale.ipn.macsys.network-extension
";
        let procs = parse_ps(ps);
        assert_eq!(procs.len(), 12);
        let panes = parse_panes("amux-w 200\n");
        let (mut got, considered) = reserve_targets(&procs, &panes, |_| 5, 900);
        got.sort();
        assert_eq!(pids(&got), vec![200, 201, 202], "the pane root, the agent and the short rustc; not the ones already at or below 5");
        assert_eq!(considered, 5, "200..204: the nested amux server and tmux are not counted");
        // A higher reserve reaches the process at 5, never the one at 10.
        let (mut got, _) = reserve_targets(&procs, &panes, |_| 8, 900);
        got.sort();
        assert_eq!(pids(&got), vec![200, 201, 202, 204]);
        // No panes, nothing to lower: the server, its jobs, VMs and Tailscale are never touched.
        assert_eq!(reserve_targets(&procs, &HashMap::new(), |_| 5, 900), (vec![], 0));
    }

    fn pids(got: &[(u32, i32)]) -> Vec<u32> {
        got.iter().map(|g| g.0).collect()
    }

    /// A worker's commands run under its tool host, a child of launchd. They are
    /// that worker's, at its own priority, and the host itself is left at 0 so
    /// `high` can mean 0.
    #[test]
    fn a_tool_hosts_processes_are_its_workers_and_keep_that_workers_priority() {
        let procs = parse_ps(
            "200 1 0:01 01:00 0 10 0.0 bash\n300 1 0:01 01:00 0 10 0.0 /h/bin/amux-tool-runner\n\
             301 300 0:01 01:00 0 10 50.0 rustc\n400 1 0:01 01:00 0 10 0.0 amux-tool-runner\n\
             401 400 0:01 01:00 0 10 9.0 python\n500 1 0:01 01:00 0 10 0.0 rustc\n");
        let panes = HashMap::from([(200, "slow".to_string()), (300, "slow".into()), (400, "fast".into())]);
        let (mut got, considered) = reserve_targets(&procs, &panes, |w| if w == "fast" { 0 } else { 5 }, 900);
        got.sort();
        assert_eq!((got, considered), (vec![(200, 5), (301, 5)], 3));
        let u = utilization(&procs, &panes, 4, 1);
        let cpu = |n: &str| u.workers.iter().find(|w| w.name == n).map(|w| w.cpu_percent);
        assert_eq!((cpu("slow"), cpu("fast")), (Some(50.0), Some(9.0)));
        assert!(!u.top_unattributed.iter().any(|o| [300, 400].contains(&o.root_pid)), "a host is not a detached tree");
    }

    #[test]
    fn utilization_charges_every_process_to_one_worker_or_root_and_the_parts_add_up() {
        // A worker's pane tree; a pytest left running under an `amux land`
        // whose shell exited (reparented to launchd); a Docker VM; a system
        // daemon; Chrome with a helper; the amux server itself (pid 900).
        let ps = "\
  100     1   0:01.00   02:00:00  0    2048   0.5 /usr/local/bin/tmux
  200   100   5:00.00   02:00:00  0    1024   0.0 -bash
  201   200  30:00.00   02:00:00  0  409600  12.0 claude
  302   201   5:00.00   00:05:00  0  204800 150.0 /Users/x/.rustup/toolchains/stable/bin/rustc
  500     1   0:01.00   00:05:00  0    4096   1.0 bash
  501   500   9:00.00   00:05:00  0  102400  80.0 /usr/local/bin/python3
  502   501   9:00.00   00:05:00  0  102400  70.0 /usr/local/bin/python3
  400     1 9000:00.00 03-00:00:00 0 8388608 250.0 /System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices/com.apple.Virtualization.VirtualMachine.xpc/Contents/MacOS/com.apple.Virtualization.VirtualMachine
  600     1  10:00.00 09-00:00:00 0   20480  20.0 /System/Library/Frameworks/CoreServices.framework/fseventsd
  700     1  10:00.00 01:00:00    0  512000  30.0 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome
  701   700  10:00.00 01:00:00    0  256000  60.0 /Applications/Google Chrome.app/Contents/Frameworks/Helper (Renderer)
  900     1  10:00.00 09-00:00:00 0  300000  40.0 /Users/x/.local/bin/amux-server-rs
";
        let procs = parse_ps(ps);
        assert_eq!(procs.len(), 12, "every line parses, paths with spaces included");
        let panes = parse_panes("amux-builder 200\n");
        let u = utilization(&procs, &panes, 28, 900);
        assert_eq!(u.capacity_percent, 2800.0);
        assert_eq!(u.cpu_percent_total, 713.5);
        // The worker owns its pane's whole tree, nothing above it.
        assert_eq!(u.workers.len(), 1);
        assert_eq!((u.workers[0].name.as_str(), u.workers[0].cpu_percent, u.workers[0].n_processes), ("builder", 162.0, 3));
        // Workers plus the remainder is the machine, so nothing is unaccounted.
        assert_eq!(u.workers_cpu_percent + u.unattributed_cpu_percent, u.cpu_percent_total);
        assert_eq!(u.by_kind["vm"], 250.0);
        assert_eq!(u.by_kind["detached"], 151.5, "the orphaned land tree (151) and the tmux server itself (0.5)");
        assert_eq!(u.by_kind["apps"], 90.0, "Chrome and its helper are one tree");
        assert_eq!(u.by_kind["system"], 20.0);
        assert_eq!(u.by_kind["amux_server"], 40.0);
        // The orphaned subtree is one row named by its root, not three pythons.
        let land = u.top_unattributed.iter().find(|o| o.root_pid == 500).expect("the detached tree is listed");
        assert_eq!((land.kind.as_str(), land.n_processes, land.cpu_percent), ("detached", 3, 151.0));
        assert_eq!(u.top_unattributed[0].kind, "vm", "heaviest first");
        assert!(u.kinds.contains_key("detached") && u.kinds.len() == u.by_kind.len(), "every kind is explained");
    }

    /// mixpeek-dev, 2026-11-29: `amux resources` read amux-server-rs at 327%
    /// and 462% while its own threads used 12% to 37% of a core. The rest was
    /// lanes' shell schedules and shell runs, which the server spawns.
    #[test]
    fn a_job_the_server_runs_is_its_own_tree_and_not_the_servers_cpu() {
        let ps = "\
  900     1  10:00.00 09-00:00:00 0  300000  40.0 /home/amux/.local/bin/amux-server-rs
  910   900   0:00.10   00:02:00  0    3000   0.0 /bin/bash
  911   910   9:00.00   00:02:00  0  900000 300.0 /usr/bin/python3
  920   900   0:00.10   00:00:01  0    3000  20.0 git
  930   900   0:00.90   00:00:00  0    3000 300.0 ps
";
        let procs = parse_ps(ps);
        let u = utilization(&procs, &HashMap::new(), 16, 900);
        assert_eq!(u.by_kind["amux_server"], 40.0, "the server carries only its own CPU: {:?}", u.top_unattributed);
        assert_eq!(u.by_kind["amux_job"], 320.0, "the sampler's own ps (pid 930, 300%) is not a job");
        assert!(!u.top_unattributed.iter().any(|o| o.root_pid == 930), "the sampler's ps is not listed");
        assert_eq!(u.cpu_percent_total, 360.0, "nor counted in the machine total");
        let job = u.top_unattributed.iter().find(|o| o.root_pid == 910).expect("the shell run is its own row");
        assert_eq!((job.kind.as_str(), job.n_processes, job.top_pid, job.top_command.as_str()), ("amux_job", 2, 911, "/usr/bin/python3"));
        assert!(u.top_unattributed.iter().any(|o| o.root_pid == 920 && o.kind == "amux_job"), "a probe is a job too");
        let mut seen = std::collections::HashSet::new();
        let first = newly_heavy_jobs(&u, &mut seen);
        assert_eq!(first.iter().map(|o| o.root_pid).collect::<Vec<_>>(), vec![910], "only the heavy job is named, not a ps a second old");
        assert!(newly_heavy_jobs(&u, &mut seen).is_empty(), "named once, not every tick");
    }

    /// Linux: `systemd --user` is the parent of the tmux server and of every
    /// service, so it must not become one tree that swallows them all, and the
    /// fix must name the process doing the work (2026-10-27: a deploy build's
    /// rustc at 181% was reported as "systemd", with a renice of pid 24876).
    #[test]
    fn a_service_manager_is_a_boundary_and_the_busiest_process_is_named() {
        let ps = "\
   50     1   0:10.00 21-00:00:00  0   12000   0.0 systemd
   60    50   0:01.00 21-00:00:00  0    4000   0.5 dbus-daemon
  100    50   0:05.00 21-00:00:00  0    3000   0.5 tmux: server
  200   100   0:01.00   02:00:00  0    1024   0.0 bash
  201   200  30:00.00   02:00:00  0  409600  12.0 claude
  800    50   0:00.10   00:06:00  0    3000   0.0 bash
  801   800   0:01.00   00:06:00 10   90000   1.0 cargo
  802   801  10:00.00   00:06:00 10 2400000 181.0 rustc
";
        let procs = parse_ps(ps);
        let u = utilization(&procs, &parse_panes("amux-w 200\n"), 4, 1);
        assert!(u.top_unattributed.iter().all(|o| o.root_pid != 50 || o.cpu_percent < 1.0),
            "the service manager carries only its own CPU: {:?}", u.top_unattributed);
        let build = u.top_unattributed.iter().find(|o| o.root_pid == 800).expect("the build is its own tree");
        assert_eq!((build.cpu_percent, build.n_processes), (182.0, 3));
        assert_eq!((build.top_pid, build.top_command.as_str(), build.top_cpu_percent, build.top_nice), (802, "rustc", 181.0, 10),
            "the fix names rustc and sees it is already low priority, not the bash root");
        assert_eq!(u.top_unattributed[0].root_pid, 800, "heaviest first");
        assert!(u.top_unattributed.iter().any(|o| o.root_pid == 100), "the tmux server is its own tree");
        assert!(u.top_unattributed.iter().any(|o| o.root_pid == 60), "dbus is its own tree");
        assert_eq!(u.workers.len(), 1, "a worker pane is still claimed before any boundary");
        assert!(is_service_manager("/usr/lib/systemd/systemd") && is_service_manager("launchd") && !is_service_manager("systemd-journal"));
    }

    #[test]
    fn automation_is_deferred_only_by_a_fresh_measured_critical_sample() {
        let now = chrono::Utc::now().timestamp();
        let set = |level: Level, measured: bool, age: i64| {
            *slot().write().unwrap() = Some(HostPressure {
                level, reasons: vec!["test".into()], readings: Readings::default(), measured,
                why_unmeasured: None, n_considered: 0, runaways: vec![], utilization: None, memory: None, deferred: BTreeMap::new(),
                reserve: None, process_starts: None,
 profile: None, sampled_at: now - age,
            });
        };
        set(Level::Strained, true, 0);
        assert!(admit_automation("t-loop"), "strained never blocks");
        set(Level::Critical, false, 0);
        assert!(admit_automation("t-loop"), "an unmeasured sample never blocks");
        set(Level::Critical, true, 600);
        assert!(admit_automation("t-loop"), "a stale sample never blocks (a dead guard must not freeze the fleet)");
        set(Level::Critical, true, 0);
        assert!(!admit_automation("t-loop"));
        assert!(current().unwrap().deferred.get("t-loop").copied().unwrap_or(0) >= 1, "a deferral is counted");
        *slot().write().unwrap() = None;
        assert!(admit_automation("t-loop"), "no sample admits");
    }

    /// AF-1683 (#505): the fseventsd specimen. A system daemon at 74 GB of
    /// footprint and 9.5 GB resident must rank above a worker's 12 GB rustc (more resident than it),
    /// be charged to the system, and be named with both numbers.
    fn fseventsd_box() -> (Vec<Proc>, HashMap<u32, String>, String) {
        let p = |pid: u32, ppid: u32, rss_kb: u64, comm: &str| Proc { pid, ppid, cpu_s: 0.0, elapsed_s: 9999.0, nice: 0, rss_kb, pcpu: 0.0, comm: comm.into() };
        let procs = vec![
            p(1, 0, 1000, "/sbin/launchd"),
            p(412, 1, 9_728 * 1024, "/usr/sbin/fseventsd"),
            p(700, 1, 2_000, "/bin/zsh"),
            p(701, 700, 12_000 * 1024, "/Users/x/.rustup/toolchains/stable/bin/rustc"),
            p(900, 1, 3_000 * 1024, "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        ];
        let panes: HashMap<u32, String> = [(700, "builder".to_string())].into();
        let top = "Processes: 1395 total\nPhysMem: 77G used\n\nPID    MEM   CMPRS COMMAND\n412    74G   65G   fseventsd\n701    12000M 0B   rustc\n900    3000M+ 12M-  Google Chrome\n";
        (procs, panes, top.to_string())
    }

    #[test]
    fn memory_holders_rank_by_footprint_and_name_the_system_daemon() {
        let (procs, panes, top) = fseventsd_box();
        let rows = parse_top_footprint(&top);
        assert_eq!(rows.len(), 3, "header and summary lines are skipped: {rows:?}");
        assert_eq!(rows[0], (412, 74.0 * 1024.0, 65.0 * 1024.0), "MEM is the footprint; CMPRS is inside it, never added");
        assert_eq!(rows[2].0, 900, "a +/- delta suffix still parses");
        let h = rank_holders(&rows, &procs, &panes, 4242, Some(96.0 * 1024.0));
        assert_eq!(h[0].name, "fseventsd");
        assert_eq!((h[0].kind.as_str(), h[0].worker.as_deref()), ("system", None));
        assert_eq!((h[0].footprint_mb, h[0].resident_mb), (75776.0, 9728.0), "footprint beside resident");
        assert_eq!((h[1].kind.as_str(), h[1].worker.as_deref()), ("worker", Some("builder")), "a worker's tool is the worker's");
        assert_eq!(h[2].kind, "apps");
        let line = largest_sentence(&h[0]);
        assert!(line.contains("fseventsd (pid 412, the system, not a worker)") && line.contains("74.0 GB footprint")
            && line.contains("64.5 GB of it compressed or swapped") && line.contains("9.5 GB resident") && line.contains("77% of RAM"), "{line}");
    }

    #[test]
    fn a_non_worker_over_the_share_is_a_hog_only_after_the_window_and_clears_by_name() {
        let (procs, panes, top) = fseventsd_box();
        let rows = parse_top_footprint(&top);
        let ram = Some(96.0 * 1024.0);
        let (mut streaks, mut cleared) = (Streaks::new(), Vec::new());
        let mut h = rank_holders(&rows, &procs, &panes, 4242, ram);
        let (hogs, fresh, held, gone) = track_hogs(&mut h, &mut streaks, &mut cleared, 1000, 0.25, 3600);
        assert!(hogs.is_empty() && held.is_empty() && gone.is_empty());
        assert_eq!(fresh.iter().map(|x| x.pid).collect::<Vec<_>>(), vec![412], "only the non-worker over 25% starts a streak");
        let mut h = rank_holders(&rows, &procs, &panes, 4242, ram);
        let (hogs, fresh, held, _) = track_hogs(&mut h, &mut streaks, &mut cleared, 4600, 0.25, 3600);
        assert_eq!((hogs.len(), held.len(), fresh.len()), (1, 1, 0));
        assert_eq!(hogs[0].held_over_share_s, Some(3600));
        let mut h = rank_holders(&rows, &procs, &panes, 4242, ram);
        let (hogs, _, held, _) = track_hogs(&mut h, &mut streaks, &mut cleared, 4700, 0.25, 3600);
        assert_eq!((hogs.len(), held.len()), (1, 0), "held is reported once, on the crossing");
        // A worker holding the same share is never a hog: shedding it is the boundary's job.
        let mut w = rank_holders(&[(701, 80_000.0, 0.0)], &procs, &panes, 4242, ram);
        let (hogs, fresh, _, _) = track_hogs(&mut w, &mut Streaks::new(), &mut Vec::new(), 1000, 0.25, 0);
        assert!(hogs.is_empty() && fresh.is_empty());
        // The daemon restarts: its key leaves the sample, and the clear is named.
        let mut h = rank_holders(&rows[1..], &procs, &panes, 4242, ram);
        let (hogs, _, _, gone) = track_hogs(&mut h, &mut streaks, &mut cleared, 4800, 0.25, 3600);
        assert!(hogs.is_empty());
        assert_eq!(gone, vec!["fseventsd:412".to_string()]);
        assert_eq!(cleared.len(), 1);
        assert_eq!(parse_proc_status_footprint("VmRSS:\t  2048 kB\nVmSwap:\t 1024 kB\n"), Some((3.0, 1.0)));
    }
}
