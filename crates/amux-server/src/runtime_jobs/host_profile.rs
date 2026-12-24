//! What the machine's CPU, disk and network were really doing, and who was
//! kept waiting for them.
//!
//! # Why this exists
//!
//! Load average says how many threads want to run, not whether they could. On
//! 2026-12-24 the Mac read "critical, load 6 per core" for days while 30 to 37%
//! of its CPU sat idle, because macOS was squeezing every worker into one CPU
//! group ([`crate::tool_host`]). Nothing amux recorded could show that: no idle
//! figure, no per-group figure, and no measure of a worker waiting. It took four
//! hand-written samplers. The same hour the server was reading 60 to 108 MB/s
//! from a 25 GB database with a 900 MB write-ahead log, which nothing showed
//! either.
//!
//! # What it measures, each host guard tick (30 s)
//!
//! - **CPU**: busy, system and idle share, apart for performance and efficiency
//!   cores. A machine that is "full" with idle performance cores is squeezed.
//! - **Got and wanted**, per worker and per CPU group: cores used, and cores
//!   worth of time its threads were ready to run (`ri_runnable_time`). The
//!   difference is time spent waiting for a turn.
//! - **Short-lived programs**: busy cores no process alive at the tick accounts
//!   for. `process_starts` says what starts them.
//! - **Disk and network**: device totals, and the programs moving the most data.
//! - **The database**: its size and its write-ahead log's.
//!
//! Counters are read twice and subtracted, so the first tick has no figures and
//! says so. A process of another user cannot be read and is not counted.
//! `GET /api/metrics/host/pressure` serves the latest as `profile`;
//! `GET /api/metrics/host/history` serves the series.

use super::host_guard::Proc;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const GROUPS_KEEP: usize = 12;
const DISK_KEEP: usize = 8;
/// A group is squeezed when it got under half of what it wanted, it wanted at
/// least this many cores, and this share of the machine was idle meanwhile.
const SQUEEZE_WANTED: f64 = 4.0;
const SQUEEZE_IDLE: f64 = 20.0;

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Cpu {
    pub busy_percent: f64,
    pub system_percent: f64,
    pub idle_percent: f64,
    /// Busy share of the fast cores and of the slow ones, where they differ.
    pub performance_busy_percent: Option<f64>,
    pub efficiency_busy_percent: Option<f64>,
    pub cores: usize,
}

/// One worker, or one CPU group.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Share {
    pub name: String,
    /// Cores it used.
    pub cores: f64,
    /// Cores it would have used with no waiting.
    pub wanted_cores: f64,
    /// Share of its ready time spent waiting for a CPU.
    pub waiting_percent: f64,
    pub read_mb_s: f64,
    pub write_mb_s: f64,
    /// Memory footprint now: resident plus compressed and swapped.
    pub memory_mb: f64,
    pub processes: usize,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct DiskUser {
    pub pid: u32,
    pub command: String,
    pub worker: Option<String>,
    pub read_mb_s: f64,
    pub write_mb_s: f64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Io {
    /// Reads and writes a second on the internal disk, and what they moved.
    pub disk_ops_s: Option<f64>,
    pub disk_mb_s: Option<f64>,
    pub net_in_mb_s: Option<f64>,
    pub net_out_mb_s: Option<f64>,
    pub top_disk: Vec<DiskUser>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Database {
    pub size_mb: f64,
    /// The write-ahead log's file. It keeps its largest size until it is
    /// truncated, so this is a high-water mark, not what waits to be written.
    pub wal_mb: f64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Profile {
    pub measured: bool,
    pub why_unmeasured: Option<String>,
    pub window_s: f64,
    /// Processes read at both ends or started in between.
    pub n_considered: usize,
    pub cpu: Option<Cpu>,
    /// CPU groups, most wanted first.
    pub groups: Vec<Share>,
    pub workers: Vec<Share>,
    /// Busy cores that no process alive now accounts for.
    pub short_lived_cores: Option<f64>,
    /// One sentence when a group is held back while the machine has CPU to give.
    pub squeezed: Option<String>,
    pub io: Io,
    pub database: Option<Database>,
}

/// One process's counters since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Counters {
    pub start: u64,
    pub cpu_s: f64,
    pub ready_s: f64,
    pub read: u64,
    pub written: u64,
    /// Footprint now, not since the start.
    pub footprint: u64,
    /// The macOS coalition it is scheduled in.
    pub group: u64,
}

fn r1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

impl Share {
    fn add(&mut self, d: &Counters) {
        self.cores += d.cpu_s;
        self.wanted_cores += d.ready_s.max(d.cpu_s);
        self.read_mb_s += d.read as f64 / 1e6;
        self.write_mb_s += d.written as f64 / 1e6;
        self.memory_mb += d.footprint as f64 / 1e6;
        self.processes += 1;
    }

    fn finish(mut self, secs: f64) -> Share {
        self.waiting_percent = if self.wanted_cores > 0.0 { r1(100.0 * (1.0 - self.cores / self.wanted_cores)) } else { 0.0 };
        self.cores = r2(self.cores / secs);
        self.wanted_cores = r2(self.wanted_cores / secs);
        self.read_mb_s = r1(self.read_mb_s / secs);
        self.write_mb_s = r1(self.write_mb_s / secs);
        self.memory_mb = self.memory_mb.round();
        self
    }
}

/// What each process did between two readings. One that started in between
/// counts from zero, and a reused pid is a new process.
pub fn deltas(before: &HashMap<u32, Counters>, now: &HashMap<u32, Counters>) -> HashMap<u32, Counters> {
    now.iter()
        .map(|(pid, n)| {
            let b = before.get(pid).filter(|b| b.start == n.start).copied().unwrap_or_default();
            (*pid, Counters {
                start: n.start,
                cpu_s: (n.cpu_s - b.cpu_s).max(0.0),
                ready_s: (n.ready_s - b.ready_s).max(0.0),
                read: n.read.saturating_sub(b.read),
                written: n.written.saturating_sub(b.written),
                footprint: n.footprint,
                group: n.group,
            })
        })
        .collect()
}

/// One CPU group while it is summed: whose commands are in it, and the process
/// that was ready to run longest, which names a group no worker is in.
#[derive(Default)]
struct Group<'a> {
    share: Share,
    workers: HashSet<&'a str>,
    busiest: (f64, u32),
}

/// Turn one window's deltas into shares. Pure.
pub fn build(d: &HashMap<u32, Counters>, procs: &[Proc], panes: &HashMap<u32, String>, secs: f64, cpu: Option<Cpu>, mut io: Io) -> Profile {
    let secs = secs.max(0.001);
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let owner = |mut pid: u32| -> Option<&String> {
        for _ in 0..64 {
            if let Some(w) = panes.get(&pid) {
                return Some(w);
            }
            pid = by_pid.get(&pid)?.ppid;
            if pid <= 1 {
                return None;
            }
        }
        None
    };
    let base = |pid: u32| by_pid.get(&pid).map(|p| p.comm.rsplit('/').next().unwrap_or(&p.comm).chars().take(40).collect::<String>());
    let mut workers: BTreeMap<&str, Share> = BTreeMap::new();
    let mut groups: BTreeMap<u64, Group> = BTreeMap::new();
    let mut disk: Vec<DiskUser> = Vec::new();
    for (&pid, c) in d {
        let w = owner(pid);
        if let Some(w) = w {
            workers.entry(w).or_default().add(c);
        }
        if c.group != 0 {
            let g = groups.entry(c.group).or_default();
            g.share.add(c);
            g.workers.extend(w.map(|w| w.as_str()));
            if c.ready_s >= g.busiest.0 {
                g.busiest = (c.ready_s, pid);
            }
        }
        let (rd, wr) = (c.read as f64 / 1e6 / secs, c.written as f64 / 1e6 / secs);
        if rd + wr >= 0.5 {
            disk.push(DiskUser { pid, command: base(pid).unwrap_or_default(), worker: w.cloned(), read_mb_s: r1(rd), write_mb_s: r1(wr) });
        }
    }
    disk.sort_by(|a, b| (b.read_mb_s + b.write_mb_s).total_cmp(&(a.read_mb_s + a.write_mb_s)));
    disk.truncate(DISK_KEEP);
    io.top_disk = disk;
    let used: f64 = d.values().map(|c| c.cpu_s).sum::<f64>() / secs;
    let mut groups: Vec<Share> = groups.into_values().map(|Group { share: mut s, workers: who, busiest }| {
        s.name = match who.len() {
            0 => base(busiest.1).unwrap_or_else(|| "?".into()),
            1 => who.into_iter().next().unwrap_or_default().to_string(),
            n => format!("{n} workers sharing one group"),
        };
        s.finish(secs)
    }).collect();
    groups.sort_by(|a, b| b.wanted_cores.total_cmp(&a.wanted_cores));
    let idle = cpu.as_ref().map(|c| c.idle_percent);
    let squeezed = groups.iter().find(|g| g.wanted_cores >= SQUEEZE_WANTED && g.cores < g.wanted_cores / 2.0)
        .zip(idle.filter(|i| *i >= SQUEEZE_IDLE))
        .map(|(g, idle)| format!("{} got {:.1} of the {:.1} cores it could use while {idle:.0}% of the CPU was idle", g.name, g.cores, g.wanted_cores));
    groups.truncate(GROUPS_KEEP);
    let mut workers: Vec<Share> = workers.into_iter().map(|(n, mut s)| { s.name = n.to_string(); s.finish(secs) }).collect();
    workers.sort_by(|a, b| b.wanted_cores.total_cmp(&a.wanted_cores));
    Profile {
        measured: true,
        why_unmeasured: None,
        window_s: r1(secs),
        n_considered: d.len(),
        short_lived_cores: cpu.as_ref().map(|c| r1((c.busy_percent / 100.0 * c.cores as f64 - used).max(0.0))),
        cpu,
        groups,
        workers,
        squeezed,
        io,
        database: None,
    }
}

/// Per-core busy, system and total ticks since boot.
type Ticks = Vec<[u64; 3]>;

/// Shares over a window. `fast` says which cores are performance cores; empty
/// where all are alike. Pure.
pub fn cpu_share(a: &Ticks, b: &Ticks, fast: &[bool]) -> Option<Cpu> {
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let d: Vec<[f64; 3]> = a.iter().zip(b).map(|(x, y)| std::array::from_fn(|i| y[i].wrapping_sub(x[i]) as f64)).collect();
    let share = |i: usize, keep: &dyn Fn(usize) -> bool| -> Option<f64> {
        let (n, t) = d.iter().enumerate().filter(|(c, _)| keep(*c)).fold((0.0, 0.0), |s, (_, v)| (s.0 + v[i], s.1 + v[2]));
        (t > 0.0).then(|| r1(100.0 * n / t))
    };
    let split = fast.len() == d.len() && fast.contains(&true) && fast.contains(&false);
    let busy = share(0, &|_| true)?;
    Some(Cpu {
        busy_percent: busy,
        system_percent: share(1, &|_| true)?,
        idle_percent: r1(100.0 - busy),
        performance_busy_percent: if split { share(0, &|c| fast[c]) } else { None },
        efficiency_busy_percent: if split { share(0, &|c| !fast[c]) } else { None },
        cores: d.len(),
    })
}

/// `iostat -I -K <disk>`'s last line: `KB/t xfrs MB ...` totals since boot.
pub fn parse_iostat(text: &str) -> Option<(f64, f64)> {
    let mut it = text.lines().rev().find(|l| !l.trim().is_empty())?.split_whitespace().skip(1);
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

/// `netstat -ibn`: bytes in and out over the physical interfaces (`en*`), each
/// counted once on its link row.
pub fn parse_netstat(text: &str) -> Option<(f64, f64)> {
    let head: Vec<&str> = text.lines().next()?.split_whitespace().collect();
    let from_end = |n: &str| head.iter().rposition(|h| *h == n).map(|i| head.len() - i);
    let (i, o) = (from_end("Ibytes")?, from_end("Obytes")?);
    let mut sum = (0.0, 0.0);
    for l in text.lines().skip(1).filter(|l| l.starts_with("en") && l.contains("<Link#")) {
        let v: Vec<&str> = l.split_whitespace().collect();
        // An address column can be blank, so columns are counted from the right.
        let at = |k: usize| v.len().checked_sub(k).and_then(|x| v[x].parse::<f64>().ok());
        if let (Some(a), Some(b)) = (at(i), at(o)) {
            sum = (sum.0 + a, sum.1 + b);
        }
    }
    Some(sum)
}

struct Reading {
    at: Instant,
    procs: HashMap<u32, Counters>,
    ticks: Option<Ticks>,
    disk: Option<(f64, f64)>,
    net: Option<(f64, f64)>,
}

/// This tick's profile. The first call only takes the starting readings.
pub fn sample(procs: &[Proc], panes: &HashMap<u32, String>) -> Profile {
    static PREV: OnceLock<Mutex<Option<Reading>>> = OnceLock::new();
    let now = Reading { at: Instant::now(), procs: os::processes(), ticks: os::ticks(), disk: os::disk(), net: os::net() };
    let mut slot = PREV.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let database = database(&crate::config::amux_home());
    let Some(before) = slot.replace(now) else {
        return Profile { why_unmeasured: Some("first reading; rates need two".into()), database, ..Default::default() };
    };
    let now = slot.as_ref().expect("just stored");
    let secs = now.at.duration_since(before.at).as_secs_f64();
    let rate = |a: Option<(f64, f64)>, b: Option<(f64, f64)>| {
        a.zip(b).map(|(a, b)| ((b.0 - a.0).max(0.0) / secs.max(0.001), (b.1 - a.1).max(0.0) / secs.max(0.001)))
    };
    let disk = rate(before.disk, now.disk).map(|d| (d.0.round(), r1(d.1)));
    let net = rate(before.net, now.net).map(|n| (r2(n.0 / 1e6), r2(n.1 / 1e6)));
    let io = Io { disk_ops_s: disk.map(|d| d.0), disk_mb_s: disk.map(|d| d.1), net_in_mb_s: net.map(|n| n.0), net_out_mb_s: net.map(|n| n.1), top_disk: vec![] };
    let cpu = before.ticks.as_ref().zip(now.ticks.as_ref()).and_then(|(a, b)| cpu_share(a, b, os::fast_cores()));
    enforce_memory(&now.procs, procs, panes);
    let mut p = build(&deltas(&before.procs, &now.procs), procs, panes, secs, cpu, io);
    p.database = database;
    if p.n_considered == 0 && p.cpu.is_none() {
        p.measured = false;
        p.why_unmeasured = Some("neither CPU ticks nor process counters could be read".into());
    }
    p
}

/// A worker over its memory limit: how much its commands hold and the one to stop.
#[derive(Debug, Clone, PartialEq)]
pub struct Over {
    pub worker: String,
    pub held_gb: f64,
    pub limit_gb: f64,
    pub pid: u32,
    pub command: String,
    pub pid_gb: f64,
}

/// Workers whose commands together hold more than `limit(worker)` GB. The agent
/// itself, its shells and amux's own programs are neither counted nor stopped:
/// the limit is about what a worker runs. Pure.
pub fn over_memory(now: &HashMap<u32, Counters>, procs: &[Proc], panes: &HashMap<u32, String>, limit: impl Fn(&str) -> Option<f64>) -> Vec<Over> {
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut held: BTreeMap<&str, (f64, f64, u32)> = BTreeMap::new();
    for p in procs {
        let base = p.comm.rsplit('/').next().unwrap_or(&p.comm).trim_start_matches('-');
        if panes.contains_key(&p.pid) || super::host_guard::is_agent_cli(&p.comm) || matches!(base, "bash" | "sh" | "zsh") {
            continue;
        }
        let mut at = p.pid;
        let who = (0..64).find_map(|_| {
            let hit = panes.get(&at);
            at = by_pid.get(&at).map(|p| p.ppid).unwrap_or(0);
            hit
        });
        let (Some(w), Some(c)) = (who, now.get(&p.pid)) else { continue };
        let gb = c.footprint as f64 / 1e9;
        let h = held.entry(w).or_default();
        h.0 += gb;
        if gb > h.1 {
            (h.1, h.2) = (gb, p.pid);
        }
    }
    held.into_iter().filter_map(|(w, (total, top, pid))| {
        let l = limit(w)?;
        (total > l).then(|| Over { worker: w.to_string(), held_gb: r1(total), limit_gb: l, pid, pid_gb: r1(top),
            command: by_pid[&pid].comm.rsplit('/').next().unwrap_or("").chars().take(60).collect() })
    }).collect()
}

/// `AMUX_WORKER_MEM_LIMIT_GB`: over it for two ticks running, the worker's
/// largest command is asked to stop; still there on the next, it is killed. Off
/// unless someone set it. `AMUX_WORKER_MEM_GB` stays what it was, a statement of
/// what the worker expects to need.
fn enforce_memory(now: &HashMap<u32, Counters>, procs: &[Proc], panes: &HashMap<u32, String>) {
    static LAST: OnceLock<Mutex<HashMap<String, (u32, u32)>>> = OnceLock::new();
    let home = crate::config::amux_home();
    let limit = |w: &str| crate::api::session_verbs::scoped_setting_in(&home, w, "AMUX_WORKER_MEM_LIMIT_GB")
        .and_then(|v| v.trim().parse::<f64>().ok()).filter(|g| g.is_finite() && *g > 0.0);
    let mut last = LAST.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let mut next = HashMap::new();
    for o in over_memory(now, procs, panes, limit) {
        let (ticks, asked) = last.get(&o.worker).copied().unwrap_or((0, 0));
        if ticks == 0 {
            next.insert(o.worker, (1, 0));
            continue;
        }
        let sig = if asked == o.pid { libc::SIGKILL } else { libc::SIGTERM };
        let why = format!("this worker's commands held {} GB, over its {} GB memory limit, so its largest ({}, {} GB) was stopped. \
            Raise the limit in the worker's Configurations, or use less memory.", o.held_gb, o.limit_gb, o.command, o.pid_gb);
        crate::tool_host::note_stopped(&home, &o.worker, &why);
        // SAFETY: signals one process of this user that was read this tick.
        let ok = unsafe { libc::kill(o.pid as i32, sig) } == 0;
        tracing::warn!(target: "amux::host_guard", verdict = "worker_memory_limit", worker = %o.worker, pid = o.pid, command = %o.command,
            held_gb = o.held_gb, limit_gb = o.limit_gb, signal = sig, ok, measured = true, n_considered = procs.len(), "{why}");
        next.insert(o.worker, (ticks + 1, o.pid));
    }
    *last = next;
}

fn database(home: &std::path::Path) -> Option<Database> {
    let mb = |n: &str| std::fs::metadata(home.join(n)).ok().map(|m| r1(m.len() as f64 / 1e6));
    Some(Database { size_mb: mb("amux.db")?, wal_mb: mb("amux.db-wal").unwrap_or(0.0) })
}

/// Say when a group starts and stops being held back, once each.
pub fn log(p: &Profile) {
    static WAS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !p.measured {
        return;
    }
    let is = p.squeezed.is_some();
    if WAS.swap(is, std::sync::atomic::Ordering::Relaxed) == is {
        return;
    }
    match &p.squeezed {
        Some(why) => tracing::warn!(target: "amux::host_guard", verdict = "host_cpu_squeezed", why = %why, measured = true, n_considered = p.n_considered,
            "macOS is holding a CPU group back while cores sit idle: load reads high, but the machine is not full"),
        None => tracing::info!(target: "amux::host_guard", verdict = "host_cpu_unsqueezed", measured = true, n_considered = p.n_considered,
            "no CPU group is held back any more"),
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::{Counters, Ticks};
    use std::collections::HashMap;
    use std::sync::OnceLock;

    pub fn run(prog: &str, args: &[&str]) -> Option<String> {
        let o = std::process::Command::new(prog).args(args).output().ok().filter(|o| o.status.success())?;
        Some(String::from_utf8_lossy(&o.stdout).into_owned())
    }

    /// Seconds in one tick of the clock `ri_*_time` count in.
    fn tick_s() -> f64 {
        static T: OnceLock<f64> = OnceLock::new();
        *T.get_or_init(|| {
            #[repr(C)]
            struct Tb { numer: u32, denom: u32 }
            extern "C" { fn mach_timebase_info(t: *mut Tb) -> i32; }
            let mut t = Tb { numer: 1, denom: 1 };
            // SAFETY: fills the two integers of a struct laid out as the kernel's.
            unsafe { mach_timebase_info(&mut t) };
            t.numer as f64 / t.denom.max(1) as f64 / 1e9
        })
    }

    fn group(pid: i32) -> u64 {
        // struct proc_pidcoalitioninfo { uint64_t coalition_id[2]; uint64_t reserved[3]; }
        const PROC_PIDCOALITIONINFO: i32 = 20;
        let mut b = [0u64; 8];
        // SAFETY: the kernel writes at most the size given.
        let n = unsafe { libc::proc_pidinfo(pid, PROC_PIDCOALITIONINFO, 0, b.as_mut_ptr().cast(), std::mem::size_of_val(&b) as i32) };
        if n > 0 { b[0] } else { 0 }
    }

    pub fn processes() -> HashMap<u32, Counters> {
        let mut pids = vec![0i32; 16384];
        // SAFETY: the buffer's size in bytes is passed; the return is a count.
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as i32) };
        pids.truncate(n.max(0) as usize);
        let t = tick_s();
        pids.into_iter().filter(|p| *p > 0).filter_map(|pid| {
            // SAFETY: a zeroed struct of the flavor asked for; the call fails for
            // another user's process or one that has ended.
            let u = unsafe {
                let mut u: libc::rusage_info_v4 = std::mem::zeroed();
                if libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&mut u as *mut libc::rusage_info_v4).cast()) != 0 {
                    return None;
                }
                u
            };
            Some((pid as u32, Counters {
                start: u.ri_proc_start_abstime,
                cpu_s: (u.ri_user_time + u.ri_system_time) as f64 * t,
                ready_s: u.ri_runnable_time as f64 * t,
                read: u.ri_diskio_bytesread,
                written: u.ri_diskio_byteswritten,
                footprint: u.ri_phys_footprint,
                group: group(pid),
            }))
        }).collect()
    }

    pub fn ticks() -> Option<Ticks> {
        extern "C" {
            fn mach_host_self() -> u32;
            fn host_processor_info(host: u32, flavor: i32, n: *mut u32, info: *mut *mut u32, count: *mut u32) -> i32;
            fn vm_deallocate(task: u32, addr: usize, size: usize) -> i32;
            static mach_task_self_: u32;
        }
        // SAFETY: host_processor_info allocates `info` (n cores, four 32-bit tick
        // counts each: user, system, idle, nice), which is given back below.
        unsafe {
            let (mut n, mut info, mut count) = (0u32, std::ptr::null_mut::<u32>(), 0u32);
            static HOST: OnceLock<u32> = OnceLock::new();
            if host_processor_info(*HOST.get_or_init(|| mach_host_self()), 2, &mut n, &mut info, &mut count) != 0 || info.is_null() {
                return None;
            }
            let v = std::slice::from_raw_parts(info, count as usize);
            let out = v.chunks_exact(4).take(n as usize).map(|c| {
                let [user, system, idle, nice] = [c[0], c[1], c[2], c[3]].map(u64::from);
                [user + system + nice, system, user + system + nice + idle]
            }).collect();
            vm_deallocate(mach_task_self_, info as usize, count as usize * 4);
            Some(out)
        }
    }

    /// Which logical cores are performance cores, from the device tree, whose
    /// order is the kernel's core numbering.
    pub fn fast_cores() -> &'static [bool] {
        static C: OnceLock<Vec<bool>> = OnceLock::new();
        C.get_or_init(|| run("/usr/sbin/ioreg", &["-r", "-n", "cpus", "-p", "IODeviceTree", "-l", "-w0"]).map(|t| super::parse_cluster_types(&t)).unwrap_or_default())
    }

    pub fn disk() -> Option<(f64, f64)> {
        super::parse_iostat(&run("/usr/sbin/iostat", &["-I", "-K", "disk0"])?)
    }

    pub fn net() -> Option<(f64, f64)> {
        super::parse_netstat(&run("/usr/sbin/netstat", &["-ibn"])?)
    }
}

#[cfg(not(target_os = "macos"))]
mod os {
    use super::{Counters, Ticks};
    use std::collections::HashMap;

    pub fn processes() -> HashMap<u32, Counters> {
        HashMap::new()
    }
    pub fn ticks() -> Option<Ticks> {
        super::parse_proc_stat(&std::fs::read_to_string("/proc/stat").ok()?)
    }
    pub fn fast_cores() -> &'static [bool] {
        &[]
    }
    pub fn disk() -> Option<(f64, f64)> {
        None
    }
    pub fn net() -> Option<(f64, f64)> {
        None
    }
}

/// `ioreg` prints each core's `cluster-type` (`<"P">` or `<"E">`) under its
/// `cpu<N>` node; true for performance, ordered by N.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_cluster_types(text: &str) -> Vec<bool> {
    let mut found: BTreeMap<u32, bool> = BTreeMap::new();
    let mut at = None;
    for l in text.lines() {
        if let Some(rest) = l.split("+-o cpu").nth(1) {
            at = rest.split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse().ok());
        }
        if let (Some(n), Some(v)) = (at, l.split("\"cluster-type\" = <\"").nth(1)) {
            found.insert(n, v.starts_with('P') || v.starts_with('M'));
        }
    }
    found.into_values().collect()
}

/// `/proc/stat`'s `cpuN` rows as busy, system and total.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_proc_stat(text: &str) -> Option<Ticks> {
    let v: Ticks = text.lines()
        .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(|b| b.is_ascii_digit()))
        .filter_map(|l| {
            let n: Vec<u64> = l.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
            // user nice system idle iowait irq softirq steal
            (n.len() >= 5).then(|| {
                let total: u64 = n.iter().take(8).sum();
                [total - n[3] - n[4], n[2], total]
            })
        })
        .collect();
    (!v.is_empty()).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(start: u64, cpu_s: f64, ready_s: f64, read: u64, group: u64) -> Counters {
        Counters { start, cpu_s, ready_s, read, written: 0, footprint: 0, group }
    }

    fn cpu(busy: f64) -> Cpu {
        Cpu { busy_percent: busy, idle_percent: 100.0 - busy, cores: 10, ..Default::default() }
    }

    #[test]
    fn a_window_counts_what_happened_in_it_and_a_reused_pid_is_a_new_process() {
        let before = HashMap::from([(1, c(5, 100.0, 200.0, 1_000, 1)), (2, c(6, 50.0, 60.0, 0, 1))]);
        let now = HashMap::from([(1, c(5, 103.0, 210.0, 5_000, 1)), (2, c(9, 1.0, 2.0, 7, 1)), (3, c(8, 0.5, 0.5, 0, 1))]);
        let d = deltas(&before, &now);
        assert_eq!(d[&1], c(5, 3.0, 10.0, 4_000, 1));
        assert_eq!(d[&2], c(9, 1.0, 2.0, 7, 1), "pid 2 was reused: its counts start at zero");
        assert_eq!(d[&3].cpu_s, 0.5);
    }

    #[test]
    fn workers_in_one_group_that_wait_while_cores_idle_are_named_as_squeezed() {
        // Two workers under one tmux, 10 s: together 20 s of CPU, ready for 120 s.
        let procs = super::super::host_guard::parse_ps(
            "10 1 0:01 01:00 0 10 0.0 bash\n11 10 0:01 01:00 0 10 0.0 /x/rustc\n20 1 0:01 01:00 0 10 0.0 bash\n21 20 0:01 01:00 0 10 0.0 python\n30 1 0:01 01:00 0 10 0.0 /Apps/Chrome\n");
        let panes = HashMap::from([(10, "a".to_string()), (20, "b".to_string())]);
        let d = HashMap::from([(11, c(1, 15.0, 100.0, 50_000_000, 7)), (21, c(1, 5.0, 20.0, 0, 7)), (30, c(1, 10.0, 10.0, 0, 9))]);
        let p = build(&d, &procs, &panes, 10.0, Some(cpu(60.0)), Io::default());
        assert_eq!(p.groups[0].name, "2 workers sharing one group");
        assert_eq!((p.groups[0].cores, p.groups[0].wanted_cores), (2.0, 12.0));
        assert_eq!(p.groups[1].name, "Chrome");
        assert_eq!(p.workers.iter().map(|w| (w.name.as_str(), w.cores, w.waiting_percent)).collect::<Vec<_>>(), vec![("a", 1.5, 85.0), ("b", 0.5, 75.0)]);
        assert_eq!(p.squeezed.as_deref(), Some("2 workers sharing one group got 2.0 of the 12.0 cores it could use while 40% of the CPU was idle"));
        assert_eq!(p.short_lived_cores, Some(3.0), "6 busy cores, 3 of them accounted for");
        assert_eq!((p.io.top_disk[0].command.as_str(), p.io.top_disk[0].read_mb_s), ("rustc", 5.0));
        // The same waiting on a machine with no idle CPU is a full machine.
        assert_eq!(build(&d, &procs, &panes, 10.0, Some(cpu(95.0)), Io::default()).squeezed, None);
        // Each worker in its own group carries its own name.
        let d = HashMap::from([(11, c(1, 15.0, 16.0, 0, 7)), (21, c(1, 5.0, 5.0, 0, 8))]);
        let p = build(&d, &procs, &panes, 10.0, Some(cpu(60.0)), Io::default());
        assert_eq!(p.groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(p.squeezed, None);
    }

    #[test]
    fn a_memory_limit_counts_a_workers_commands_and_names_the_largest() {
        let procs = super::super::host_guard::parse_ps(
            "10 1 0:01 01:00 0 10 0.0 -bash\n11 10 0:01 01:00 0 10 0.0 /x/claude\n12 11 0:01 01:00 0 10 0.0 node\n\
             20 1 0:01 01:00 0 10 0.0 /h/amux-tool-runner\n21 20 0:01 01:00 0 10 0.0 /bin/bash\n22 21 0:01 01:00 0 10 0.0 /x/rustc\n\
             30 1 0:01 01:00 0 10 0.0 bash\n31 30 0:01 01:00 0 10 0.0 python\n40 1 0:01 01:00 0 10 0.0 Chrome\n");
        let panes = HashMap::from([(10, "a".to_string()), (20, "a".to_string()), (30, "b".to_string())]);
        let gb = |g: f64| Counters { footprint: (g * 1e9) as u64, ..Default::default() };
        let now = HashMap::from([(10, gb(1.0)), (11, gb(50.0)), (12, gb(2.0)), (20, gb(1.0)), (21, gb(1.0)), (22, gb(7.0)), (31, gb(9.0)), (40, gb(90.0))]);
        let over = |l: f64| over_memory(&now, &procs, &panes, |w| (w == "a").then_some(l));
        assert_eq!(over(8.0), vec![Over { worker: "a".into(), held_gb: 9.0, limit_gb: 8.0, pid: 22, command: "rustc".into(), pid_gb: 7.0 }],
            "2 GB of node and 7 of rustc; the agent's 50 GB and its shells are not its commands");
        assert!(over(9.0).is_empty(), "at the limit is not over it");
        assert!(over_memory(&now, &procs, &panes, |_| None).is_empty(), "no limit set, nothing stopped");
    }

    #[test]
    fn cpu_shares_split_fast_and_slow_cores_only_where_they_differ() {
        let a: Ticks = vec![[0, 0, 0], [100, 10, 200]];
        let b: Ticks = vec![[100, 50, 100], [150, 20, 300]];
        let s = cpu_share(&a, &b, &[false, true]).unwrap();
        assert_eq!((s.busy_percent, s.idle_percent, s.system_percent), (75.0, 25.0, 30.0));
        assert_eq!((s.efficiency_busy_percent, s.performance_busy_percent), (Some(100.0), Some(50.0)));
        assert_eq!(cpu_share(&a, &b, &[]).unwrap().performance_busy_percent, None);
        assert_eq!(cpu_share(&a, &a, &[]), None, "no time passed is not 0% busy");
        assert_eq!(cpu_share(&a, &vec![[1, 1, 1]], &[]), None);
    }

    #[test]
    fn the_tools_it_reads_are_parsed_as_they_print() {
        assert_eq!(parse_iostat("              disk0       cpu    load average\n    KB/t xfrs   MB  us sy id   1m   5m   15m\n   14.10 4259403548 58652356.91  41 36 23  130.41 115.14 119.86\n"), Some((4259403548.0, 58652356.91)));
        assert_eq!(parse_iostat("KB/t xfrs MB\n"), None);
        let net = "Name       Mtu   Network       Address            Ipkts Ierrs     Ibytes    Opkts Oerrs     Obytes  Coll\n\
                   lo0        16384 <Link#1>                          10     0        999       10     0        999     0\n\
                   en0        1500  <Link#15>   aa:bb:cc:dd:ee:ff  5     0       1000        6     0       2000     0\n\
                   en0        1500  192.168.1     192.168.1.4       5     -       1000        6     -       2000     -\n\
                   en1        1500  <Link#16>                          5     0         50        6     0         60     0\n";
        assert_eq!(parse_netstat(net), Some((1050.0, 2060.0)));
        let io = "+-o cpus\n  +-o cpu0@0  <class>\n  |   \"cluster-type\" = <\"E\">\n  +-o cpu2@2  <class>\n  |   \"cluster-type\" = <\"P\">\n  +-o cpu1@1\n      \"cluster-type\" = <\"P\">\n";
        assert_eq!(parse_cluster_types(io), vec![false, true, true]);
        assert_eq!(parse_proc_stat("cpu  9 9 9 9 9\ncpu0 10 0 5 80 5 0 0 0 0 0\nintr 1\n"), Some(vec![[15, 5, 100]]));
    }

    /// The real probes on this host: two readings around a burst of work.
    #[test]
    fn a_live_sample_sees_this_process_working() {
        assert!(os::ticks().is_some_and(|t| !t.is_empty()));
        if cfg!(target_os = "macos") {
            let me = std::process::id();
            let a = os::processes();
            let t = Instant::now();
            while t.elapsed().as_millis() < 300 {
                std::hint::black_box(t.elapsed());
            }
            let d = deltas(&a, &os::processes());
            assert!(d[&me].cpu_s > 0.0 && d[&me].ready_s >= d[&me].cpu_s * 0.5 && d[&me].group != 0, "{:?}", d[&me]);
            assert!(os::disk().is_some() && os::net().is_some());
        }
    }
}
