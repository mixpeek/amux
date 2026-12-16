//! macOS process health sweep (2026-08-30).
//!
//! Five categories of runaway process cost the owner a power cycle or a restart
//! and have no other reaper:
//!
//! 1. **Orphaned Ray workers** (`ray::*`). Ray actors that outlive their
//!    cluster — detached actors in particular — pin worker processes forever.
//!    `ray stop` itself does not kill them. If the raylet is gone and these are
//!    still present, they are zombies: no work will ever reach them, but they
//!    hold CPU slots, memory, and file descriptors. Safe to kill when:
//!    the raylet is not running AND the worker has been running for longer than
//!    a short grace period (covers the teardown window).
//!
//! 2. **Orphaned `rustc` debug processes** that outlived their parent cargo run.
//!    Only relevant when a `cargo check` or `cargo test` was interrupted mid-
//!    flight. Detected by: parent PID is 1 (reparented to init = orphan) and
//!    the command line includes the debug target dir.
//!
//! 3. **Orphaned Playwright Chrome roots** using a Playwright temporary
//!    profile whose launcher is gone. Browser-owned profiles are handled by
//!    `browser_reaper`; this covers launcher crashes before ownership exists.
//!
//! 4. **Ghost Claude Code processes** — `claude` processes whose tmux pane no
//!    longer exists. The existing `ghost_rescue.rs` handles the amux-managed
//!    subset; this watches the raw-count ceiling (AMUX_MAC_HEALTH_MAX_CLAUDE)
//!    and logs when it is exceeded so the operator knows before the OOM.
//!
//! 5. **True process-table zombies** (`state=Z`). The child is already dead, so
//!    signalling it cannot clean anything. Parent PID does not establish who
//!    owns its exit status: a fleet probe or Tokio Child may still be waiting.
//!    The sweep reports zombies; only the spawning caller reaps its child.
//!
//! 6. **SIP-protected indexing daemons pegged hot** (`fseventsd`, `ecosystemd`,
//!    `ecosystemanalyti`, `mds*`). the earlier resident-memory ranking had already
//!    caught `fseventsd` holding 8.8GB in one process, and the 2026-09-11
//!    memory-exhaustion incident (swap 20.7/21.5GB, `fseventsd` 100%+ CPU for
//!    over 11 days uninterrupted) confirmed it cannot be reaped the way
//!    categories 1-5 are: `csrutil status` reports SIP enabled and the binary
//!    itself is flagged `restricted`, so no signal (including from root)
//!    touches it, and no amount of watching changes that. What DOES help is
//!    upstream of the daemon: it is busy because Spotlight is indexing
//!    high-churn directories (`~/Dev`, `~/.amux`, this fleet's scratchpad
//!    tmp), and this machine's separate process-health tool (`procwarden`)
//!    had been logging exactly that recommendation into its own
//!    `~/.procwarden/maintain.log` for a while — "add its churn source to
//!    maintenance.spotlight_exclude" — with nobody ever filling the config in,
//!    because a log line nobody is grepping for is not a fix (ethos rule 6).
//!    Dropping a `.metadata_never_index` sentinel file is the standard
//!    per-directory Spotlight opt-out: it needs no root, cannot lose data, and
//!    is fully reversible (delete the file). It only stops the indexer from
//!    ENTERING new churn from that path — a live backlog already queued still
//!    has to drain, so this is not instant.
//!
//! WHAT THIS WILL NOT DO:
//! - Kill a process whose state it cannot verify. Silence is not dead.
//! - Kill processes the raylet is still using (raylet running = ray is live).
//! - Kill rustc processes whose parent is NOT pid 1 (they may still be running).
//! - Take any action on processes it cannot identify by full command line.
//! - Reap a zombie: its spawning caller owns the exit status, even in this server.
//!
//! SAFE: every termination is SIGTERM, not SIGKILL, and every target class has
//! a predicate that cannot be satisfied by a legitimate process doing real work.

use std::time::Duration;

const JOB: &str = "mac-health";
const ZOMBIE_LOG_SAMPLE: usize = 8;

fn tick_secs() -> u64 {
    std::env::var("AMUX_MAC_HEALTH_TICK_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1800) // 30 minutes
}

/// Maximum number of `claude` processes before a WARN fires.
/// Default 60 — matches the observed fleet size plus headroom.
fn max_claude() -> usize {
    std::env::var("AMUX_MAC_HEALTH_MAX_CLAUDE")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(60)
}

/// How old an orphaned ray:: worker must be (seconds) before it is eligible
/// for reaping. Guards against killing workers during a graceful shutdown.
fn ray_orphan_grace_s() -> u64 {
    std::env::var("AMUX_MAC_HEALTH_RAY_GRACE_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(120)
}

fn rustc_orphan_grace_s() -> u64 {
    std::env::var("AMUX_MAC_HEALTH_RUSTC_GRACE_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(600)
}

fn zombie_grace_s() -> u64 {
    std::env::var("AMUX_MAC_HEALTH_ZOMBIE_GRACE_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(60)
}

/// True when a local raylet process is running.
/// Uses [r]aylet trick so the grep cannot match itself.
fn raylet_running() -> bool {
    std::process::Command::new("pgrep")
        .args(["-f", "[r]aylet"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Returns (pid, elapsed_seconds, command_excerpt) for each `ray::` worker
/// process whose parent is no longer the raylet (i.e., reparented to PID 1
/// or whose ppid doesn't exist in the process table).
///
/// Only called when `raylet_running()` is false — when the raylet is alive,
/// every ray:: worker is legitimate.
fn orphaned_ray_workers(grace_s: u64) -> Vec<(u32, u64, String)> {
    // ps -A -o pid,ppid,etime,command= outputs one line per process.
    // We filter for lines starting with "ray::" (detached actor workers).
    // etime format: [[DD-]HH:]MM:SS
    let Ok(out) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,etime=,command="])
        .output()
    else {
        return vec![];
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut result = Vec::new();
    for line in text.lines() {
        let Some((pid, ppid, etime, cmd_owned)) = ps_row(line) else {
            continue;
        };
        let cmd = cmd_owned.as_str();
        if !cmd.starts_with("ray::") {
            continue;
        }
        // Parse etime to seconds. Format: [[DD-]HH:]MM:SS
        let elapsed_s = parse_etime(etime).unwrap_or(0);
        if elapsed_s < grace_s {
            continue;
        }
        // ppid == 1 = reparented to init (orphan). Also catch ppid that is no
        // longer in the process table (the raylet exited).
        if ppid == 1 || !pid_exists(ppid) {
            result.push((pid, elapsed_s, cmd.chars().take(60).collect()));
        }
    }
    result
}

fn pid_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Parse ps etime field [[DD-]HH:]MM:SS into total seconds.
pub(crate) fn parse_etime(s: &str) -> Option<u64> {
    // Split on '-' first (days), then on ':'
    let (days, rest) = if let Some((d, r)) = s.split_once('-') {
        (d.parse::<u64>().ok()?, r)
    } else {
        (0, s)
    };
    let parts: Vec<&str> = rest.split(':').collect();
    match parts.as_slice() {
        [mm, ss] => Some(days * 86400 + mm.parse::<u64>().ok()? * 60 + ss.parse::<u64>().ok()?),
        [hh, mm, ss] => Some(
            days * 86400
                + hh.parse::<u64>().ok()? * 3600
                + mm.parse::<u64>().ok()? * 60
                + ss.parse::<u64>().ok()?,
        ),
        _ => None,
    }
}

/// Parse one `ps -o pid=,ppid=,etime=,command=` row into (pid, ppid, etime, command).
///
/// SPLIT ON WHITESPACE RUNS, NOT SINGLE SPACES (AMUX-3972). `ps` RIGHT-ALIGNS
/// its numeric columns, so a real row begins with padding:
///
///   "  5923     1     05:28 /Applications/Google Chrome.app/..."
///
/// The previous code was `line.splitn(4, ' ').filter(|s| !s.is_empty())`, which
/// consumes the first three SINGLE spaces — all of them padding — and yields
/// ["", "5923", "", "   1     05:28 /Applications/..."]. Filtering the empties
/// happens AFTER splitn has already committed its split points, so the result
/// has 2 elements, `parts.len() < 4` fires, and the row is skipped. Every row,
/// every pass. Measured on this box: 45 matching Chrome rows, 0 parsed.
///
/// The filter READS like it handles padding and cannot. That is why this is a
/// function now: the identical block existed at two call sites (the ray-worker
/// sweep and the orphaned-Chrome reaper) and both were dead in the same way.
///
/// The command is re-joined on single spaces. Every caller does `contains` on a
/// substring with no whitespace runs in it, so that is lossless for this use.
fn ps_row(line: &str) -> Option<(u32, u32, &str, String)> {
    let mut it = line.split_whitespace();
    let pid = it.next()?.parse::<u32>().ok()?;
    let ppid = it.next()?.parse::<u32>().ok()?;
    let etime = it.next()?;
    let cmd = it.collect::<Vec<&str>>().join(" ");
    if cmd.is_empty() {
        return None;
    }
    Some((pid, ppid, etime, cmd))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HealthProcess {
    pid: u32,
    ppid: u32,
    state: String,
    elapsed_s: u64,
    command: String,
}

fn health_process_rows(text: &str) -> Vec<HealthProcess> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let state = fields.next()?.to_string();
            let elapsed_s = parse_etime(fields.next()?)?;
            let command = fields.collect::<Vec<_>>().join(" ");
            if command.is_empty() {
                return None;
            }
            Some(HealthProcess {
                pid,
                ppid,
                state,
                elapsed_s,
                command,
            })
        })
        .collect()
}

fn health_process_snapshot() -> Option<Vec<HealthProcess>> {
    let out = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,state=,etime=,command="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(health_process_rows(&String::from_utf8_lossy(&out.stdout)))
}

fn orphaned_debug_rustc(rows: &[HealthProcess], grace_s: u64) -> Vec<HealthProcess> {
    rows.iter()
        .filter(|p| {
            p.ppid == 1
                && p.elapsed_s >= grace_s
                && (p.command.starts_with("rustc ") || p.command.contains("/rustc "))
                && p.command.contains("--out-dir")
                && p.command.contains("target/debug")
        })
        .cloned()
        .collect()
}

fn owned_zombie_children(
    rows: &[HealthProcess],
    grace_s: u64,
    server_pid: u32,
) -> (Vec<u32>, Vec<HealthProcess>) {
    let mut owned = Vec::new();
    let mut visible = Vec::new();
    for child in rows
        .iter()
        .filter(|p| p.state.starts_with('Z') && p.elapsed_s >= grace_s)
    {
        visible.push(child.clone());
        if child.ppid == server_pid {
            owned.push(child.pid);
        }
    }
    (owned, visible)
}

fn zombie_log_sample(zombies: &[HealthProcess]) -> String {
    zombies
        .iter()
        .take(ZOMBIE_LOG_SAMPLE)
        .map(|p| format!("pid={}/ppid={}/age={}s", p.pid, p.ppid, p.elapsed_s))
        .collect::<Vec<_>>()
        .join(", ")
}

// `etime` measures process lifetime, not time spent as a zombie. Even an
// aged child may have just exited with a caller still waiting. A global waitpid
// steals that status (CI: pool recovery probes failed with ECHILD), so this
// observer must never reap any child, including one with our own parent PID.
fn report_zombie_children(rows: &[HealthProcess], grace_s: u64, server_pid: u32) -> (usize, usize) {
    let (owned, zombies) = owned_zombie_children(rows, grace_s, server_pid);
    if !zombies.is_empty() {
        tracing::warn!(
            job = JOB,
            measured = true,
            n_considered = zombies.len(),
            owned_by_this_server = owned.len(),
            foreign_parent = zombies.len().saturating_sub(owned.len()),
            sample = %zombie_log_sample(&zombies),
            sample_limit = ZOMBIE_LOG_SAMPLE,
            verdict = "zombie_waiter_status_preserved",
            "mac-health: zombies are report-only; the spawning caller owns each exit status"
        );
    }
    (zombies.len(), owned.len())
}

/// Minimum age (seconds) before an orphaned Playwright Chrome is eligible for
/// reaping. Short grace covers the window between Chrome launch and the parent
/// Playwright process registering the PID. Default 300s (5 minutes).
fn playwright_chrome_grace_s() -> u64 {
    std::env::var("AMUX_MAC_HEALTH_PLAYWRIGHT_GRACE_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(300)
}

/// Returns the PIDs of orphaned Playwright-launched Chrome processes.
///
/// Shape: `--user-data-dir=/var/folders/…/T/.tmp*/playwright-auth/profile`
/// with PPID == 1 (parent Playwright process exited, Chrome reparented to
/// init). Each Playwright session spawns ~8-9 Chrome helper processes; we
/// only kill the root (PPID=1) and let the helpers die naturally.
fn orphaned_playwright_chromes(grace_s: u64) -> (Vec<(u32, u64)>, usize) {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,etime=,command="])
        .output()
    else {
        // 0 parsed: `ps` itself failed, so the sweep did not run. The caller
        // WARNs on this rather than reading it as a clean machine.
        return (vec![], 0);
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut result = Vec::new();
    // HOW MANY ROWS THE PROBE COULD ACTUALLY READ (AMUX-3972, ethos rule 4).
    //
    // The old parse skipped 100% of rows and the job logged "no orphaned
    // Playwright Chrome processes" — at 15:15:24 on 2026-08-31, with SIX live.
    // A zero that means "none exist" and a zero that means "I could not read a
    // single line" printed the same sentence, so the reaper looked healthy for
    // as long as it was dead. Publishing the population makes those two
    // different outputs.
    let mut parsed = 0usize;
    for line in text.lines() {
        let Some((pid, ppid, etime, cmd_owned)) = ps_row(line) else {
            continue;
        };
        parsed += 1;
        if ppid != 1 {
            continue; // only reap the root; helpers die with it
        }
        let cmd = cmd_owned.as_str();
        // Must be a Chrome process with a Playwright temp-profile user-data-dir.
        let is_chrome = cmd.contains("Google Chrome") || cmd.contains("Chromium");
        let has_playwright_tmpdir =
            cmd.contains("/T/.tmp") && cmd.contains("playwright-auth/profile");
        if !is_chrome || !has_playwright_tmpdir {
            continue;
        }
        let elapsed_s = parse_etime(etime).unwrap_or(0);
        if elapsed_s >= grace_s {
            result.push((pid, elapsed_s));
        }
    }
    (result, parsed)
}

/// Count running `claude` processes and warn if over threshold.
///
/// `None` means the count could not be taken — which is NOT zero, and the two
/// must not share a rendering (ethos rule 4).
///
/// THIS RETURNED 0 FOREVER. It ran `pgrep -c -x claude`, and macOS pgrep has
/// no `-c`: the command printed its usage to stderr, exited non-zero, and
/// `.unwrap_or(0)` turned that into a count of zero. So the ceiling below could
/// never be crossed and the warning could never fire. Measured 2026-09-10 with
/// 78 real claude processes against a max of 60: the tick logged
/// `claude_count=0 max_claude=60` while the host sat at 95% swap and macOS was
/// killing workers. A check that cannot fail is not a check (ethos rule 7).
fn check_claude_count(max: usize) -> Option<usize> {
    let out = std::process::Command::new("pgrep")
        .args(["-x", "claude"])
        .output()
        .ok()?;
    // pgrep exits 1 with no output when nothing matches, which IS a real zero.
    // Any other failure is an un-measured count and must stay None.
    let code = out.status.code().unwrap_or(-1);
    if code > 1 {
        tracing::warn!(
            job = JOB, code, stderr = %String::from_utf8_lossy(&out.stderr).trim(),
            "mac-health: could not count claude processes — the ceiling is UNENFORCED \
             until this is fixed, and a zero here would be a lie"
        );
        return None;
    }
    let count = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count();
    if count > max {
        tracing::warn!(
            job = JOB,
            count,
            max,
            "mac-health: claude process count exceeds ceiling. \
             This many processes compete for memory and CPU. \
             Check for ghost lanes with `amux ls` and stop idle ones."
        );
    }
    Some(count)
}

/// Where sysctl actually is, most-specific first. `/usr/sbin` is absent from
/// launchd's PATH; the bare name is kept last so a non-standard host still works.
const SYSCTL_PATHS: [&str; 2] = ["/usr/sbin/sysctl", "sysctl"];

/// Swap percentage in use, or None when it cannot be read.
fn swap_used_pct() -> Option<f64> {
    // ABSOLUTE PATH, BECAUSE LAUNCHD'S PATH IS NOT A SHELL'S.
    // This server runs under launchd with
    // PATH=~/.cargo/bin:~/.local/bin:/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin
    // — no /usr/sbin, which is where sysctl lives. Bare `sysctl` therefore
    // failed to spawn and the probe returned None on every tick: the first
    // deploy of this arm logged `swap_pct=-1 swap_measured=false` while the
    // host really was at 95%. It is the documented launchd-PATH trap in
    // CLAUDE.md, hit again. pgrep, ps and tmux all resolve on that PATH, which
    // is why only this one broke.
    let out = SYSCTL_PATHS
        .iter()
        .find_map(|bin| {
            std::process::Command::new(bin)
                .args(["-n", "vm.swapusage"])
                .output()
                .ok()
        })
        .filter(|o| o.status.success())?;
    parse_swap_pct(&String::from_utf8_lossy(&out.stdout))
}

/// Parse `sysctl -n vm.swapusage` into a used-percentage.
///
/// Split out from `swap_used_pct` so the two causes of None can be told apart
/// in a test: this one cannot spawn anything, so a None from here is a PARSE
/// failure and nothing else.
///
/// NO SWAP CONFIGURED IS A MEASUREMENT, NOT A FAILURE. macOS allocates swap
/// lazily, so a host that has never needed it reports
/// `total = 0.00M  used = 0.00M  free = 0.00M  (encrypted)`. sysctl ran, both
/// numbers parsed, and the truthful answer is 0% in use. This used to return
/// None on `total <= 0.0` — correct arithmetic, wrong semantics, because it
/// collapsed a HEALTHY host into the same value as the launchd-PATH bug above,
/// where sysctl never spawns at all. The caller logs `swap_measured=false` and
/// `swap_pct=-1` for both, so blind and idle were indistinguishable in exactly
/// the field that exists to tell them apart.
///
/// Measured 2026-09-23: this host reports total = 0.00M, and
/// `swap_and_consumers_report_absence_rather_than_a_false_zero` failed on
/// origin/main for that reason — the prescribed pre-push suite was red for
/// every lane, on a healthy machine.
///
/// None is now reserved for "could not read it", which is what that test
/// asserts against.
fn parse_swap_pct(text: &str) -> Option<f64> {
    // "total = 32768.00M  used = 31284.00M  free = 1484.00M  (encrypted)"
    let grab = |key: &str| -> Option<f64> {
        let at = text.find(key)?;
        text[at + key.len()..]
            .trim_start_matches(|c: char| c == '=' || c.is_whitespace())
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .next()?
            .parse::<f64>()
            .ok()
    };
    let (total, used) = (grab("total")?, grab("used")?);
    if total <= 0.0 {
        return Some(0.0);
    }
    Some(used / total * 100.0)
}

/// tmux sessions created by an amux TEST harness, older than `grace_s`.
///
/// These are the amux-owned share of memory pressure and nothing else reaps
/// them: they carry no registered worker, so no lane owns them, and each holds
/// a claude process. Measured 2026-09-10 on a host at 96% swap: 40 such panes
/// alive, 25 of them leaked by amux's own lifecycle e2e spec across earlier
/// runs, together holding 19 claude processes.
///
/// Scoped to prefixes a harness mints, never to a worker name. A real lane is
/// somebody's work in progress and is not this job's to end.
fn stale_test_panes(grace_s: u64) -> Vec<String> {
    let out = std::process::Command::new("tmux")
        .args(["list-sessions", "-F", "#{session_name} #{session_created}"])
        .output();
    let Ok(out) = out else { return Vec::new() };
    if !out.status.success() {
        return Vec::new();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (name, created) = line.rsplit_once(' ')?;
            let created = created.trim().parse::<u64>().ok()?;
            harness_pane_is_stale(name, created, now, grace_s, |bare| {
                crate::api::session_verbs::env_path(bare).exists()
            })
            .then(|| name.to_string())
        })
        .collect()
}

/// Prefixes only a test harness mints for its throwaway panes.
const HARNESS_PREFIXES: [&str; 3] = ["e2e-", "board-reviewer-", "callback-b-"];

/// The one rule for what the pressure arm may kill: a pane a harness minted,
/// old enough that no run still owns it, that NO registered worker owns.
///
/// The prefix alone is not proof. 2026-11-17: an owner named a real worker
/// `e2e-audit`, and at 85% swap this job killed it mid-task 30 minutes after
/// it started ("reaped a stale test pane", pane=amux-e2e-audit). A worker's
/// `sessions/<name>.env` is what makes it a lane; harness panes have none.
fn harness_pane_is_stale(
    session: &str,
    created: u64,
    now: u64,
    grace_s: u64,
    registered: impl Fn(&str) -> bool,
) -> bool {
    let Some(bare) = session.strip_prefix("amux-") else {
        return false;
    };
    if !HARNESS_PREFIXES.iter().any(|p| bare.starts_with(p)) {
        return false;
    }
    if now.saturating_sub(created) < grace_s {
        return false;
    }
    if registered(bare) {
        tracing::info!(
            job = JOB,
            pane = session,
            verdict = "harness_prefix_worker_spared",
            measured = true,
            n_considered = 1,
            "mac-health: a pane with a test-harness prefix belongs to a registered worker; not reaping it"
        );
        return false;
    }
    true
}

fn test_pane_grace_s() -> u64 {
    std::env::var("AMUX_TEST_PANE_GRACE_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1800)
}

fn mem_reap_swap_pct() -> f64 {
    std::env::var("AMUX_MEM_REAP_SWAP_PCT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(85.0)
}

/// SIP-protected indexing daemons worth watching — the same list procwarden's
/// `maintenance.watch_daemons` already uses. `ps comm` truncates long names,
/// so these are prefix-matched (`ecosystemanalyti`, not the full
/// `ecosystemanalyticsd`).
const INDEXING_DAEMON_NAMES: [&str; 7] = [
    "fseventsd",
    "ecosystemd",
    "ecosystemanalyti",
    "mds",
    "mds_stores",
    "mdworker",
    "mdworker_shared",
];

fn indexing_daemon_cpu_above() -> f64 {
    std::env::var("AMUX_MAC_HEALTH_DAEMON_CPU_ABOVE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(80.0)
}

/// `ps comm` truncates long names, so this is a prefix match against
/// [`INDEXING_DAEMON_NAMES`], not an exact one.
fn is_indexing_daemon(name: &str) -> bool {
    INDEXING_DAEMON_NAMES.iter().any(|w| name.starts_with(w))
}

/// Whether a `.metadata_never_index` sentinel can plausibly quiet this daemon.
///
/// THE ARM ABOVE CANNOT REACH `fseventsd`, AND SAYING SO IS THE POINT.
/// `.metadata_never_index` is a SPOTLIGHT opt-out: it stops `mds`/`mds_stores`
/// from ENTERING a path into the index. `fseventsd` is a different daemon that
/// journals filesystem events for the whole volume, and it does that whether or
/// not Spotlight indexes the path. Measured 2026-09-14: `~/Dev` is fully
/// excluded (`mdfind -onlyin ~/Dev -count` = 0) while `fseventsd` sat at
/// 108-112% CPU for a fifteenth consecutive day. The exclusion is still worth
/// doing for the mds family; it is simply not a lever on this one.
///
/// Without this split the tick logs "every known churn source is already
/// excluded" beside `fseventsd=108%`, which reads as "the remedy is applied and
/// working" when the remedy was never connected to that daemon. Two lanes have
/// now spent time adding exclusions expecting fseventsd to fall.
fn spotlight_exclusion_can_reach(name: &str) -> bool {
    !name.starts_with("fseventsd")
}

/// `(name, %cpu)` for every watched indexing daemon currently above the
/// threshold. CPU discovery is separate from the compressed-memory snapshot.
fn hot_indexing_daemons(above: f64) -> Vec<(String, f64)> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-eo", "%cpu=,comm="])
        .output()
    else {
        return Vec::new();
    };
    let mut out_rows = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let line = line.trim();
        let Some((cpu, comm)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(cpu) = cpu.trim().parse::<f64>() else {
            continue;
        };
        let name = comm.trim().rsplit('/').next().unwrap_or(comm.trim());
        if cpu > above && is_indexing_daemon(name) {
            out_rows.push((name.to_string(), cpu));
        }
    }
    out_rows
}

/// Directories whose Spotlight churn feeds the indexing daemons above.
/// `/private/tmp/claude-<uid>` is computed rather than hardcoded, because the
/// literal `501` in the incident that prompted this is this host's uid, not a
/// constant — a different uid would make a hardcoded path silently do nothing.
fn spotlight_exclude_paths() -> Vec<std::path::PathBuf> {
    if let Ok(raw) = std::env::var("AMUX_MAC_HEALTH_SPOTLIGHT_EXCLUDE") {
        return raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| std::path::PathBuf::from(shellexpand_home(s)))
            .collect();
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/Users/owner".into());
    let uid = std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let mut v = vec![
        std::path::PathBuf::from(format!("{home}/Dev")),
        std::path::PathBuf::from(format!("{home}/.amux")),
    ];
    if let Some(uid) = uid {
        v.push(std::path::PathBuf::from(format!(
            "/private/tmp/claude-{uid}"
        )));
    }
    v
}

fn shellexpand_home(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/Users/owner".into());
        format!("{home}/{rest}")
    } else {
        s.to_string()
    }
}

/// Drops the sentinel if the directory exists and does not already have one.
/// `Ok(true)` = newly excluded this call, `Ok(false)` = already excluded or
/// not a directory (both are "nothing to do", not an error).
fn ensure_spotlight_excluded(dir: &std::path::Path) -> Result<bool, String> {
    if !dir.is_dir() {
        return Ok(false);
    }
    let sentinel = dir.join(".metadata_never_index");
    if sentinel.exists() {
        return Ok(false);
    }
    std::fs::File::create(&sentinel)
        .map(|_| true)
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// 7. A translated process tree on Apple Silicon (MO-3622).
//
// Measured 2026-09-26 with the 15-minute load at 167% of 28 cores: 88% of the
// ~300 process spawns per second on the box ran under Rosetta, and a translated
// spawn costs about 12x the CPU of a native one (400 spawns: 7.7 CPU-s vs 0.65).
// Nothing announced it. The tmux server here is an Intel-only build, so every
// pane it starts prefers x86_64 and every universal binary below it (bash, git,
// grep, awk, python3) runs translated; `claude` itself is arm64 and made no
// difference, because the preference is inherited down the tree, not chosen per
// binary. It looked like "too much work" because the cost hides inside `sys`
// time and in oahd/trustd/syspolicyd/XProtect waking on every exec.
//
// The signal is the census itself, logged every tick, plus one WARN per
// cooldown naming who is translated. It does not act: switching a tree native
// means restarting the tmux server or launching lanes under `arch`, which is the
// owner's call.
// ---------------------------------------------------------------------------

/// `P_TRANSLATED` in `p_flag` (sys/proc.h), which is what `ps -o flags=` prints
/// in hex. Verified against `sysctl sysctl.proc_translated` on the same pids.
const P_TRANSLATED: u32 = 0x0002_0000;

/// A census of one `ps -A -o flags=,comm=` snapshot.
#[derive(Debug, PartialEq, Eq)]
struct TranslatedCensus {
    total: usize,
    translated: usize,
    /// Most-common translated command names first, at most eight.
    top: Vec<(String, usize)>,
}

impl TranslatedCensus {
    fn share_pct(&self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        100.0 * self.translated as f64 / self.total as f64
    }
}

fn parse_translated_census(text: &str) -> TranslatedCensus {
    let mut total = 0usize;
    let mut translated = 0usize;
    let mut by_comm: std::collections::BTreeMap<String, usize> = Default::default();
    for line in text.lines() {
        let line = line.trim_start();
        let Some((flags, comm)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(flags) = u32::from_str_radix(flags, 16) else {
            continue;
        };
        let comm = comm.trim();
        if comm.is_empty() {
            continue;
        }
        total += 1;
        if flags & P_TRANSLATED != 0 {
            translated += 1;
            let name = comm.rsplit('/').next().unwrap_or(comm);
            *by_comm.entry(name.to_string()).or_default() += 1;
        }
    }
    let mut top: Vec<(String, usize)> = by_comm.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(8);
    TranslatedCensus {
        total,
        translated,
        top,
    }
}

/// `None` = not measured: not an Apple Silicon build (an aarch64 macOS server
/// proves the host is Apple Silicon; anywhere else there is no Rosetta), or `ps`
/// failed.
fn rosetta_census() -> Option<TranslatedCensus> {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return None;
    }
    let out = std::process::Command::new("ps")
        .args(["-A", "-o", "flags=,comm="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_translated_census(&String::from_utf8_lossy(
        &out.stdout,
    )))
}

fn rosetta_warn_min_procs() -> usize {
    std::env::var("AMUX_ROSETTA_WARN_MIN_PROCS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(40)
}

fn rosetta_warn_min_share_pct() -> f64 {
    std::env::var("AMUX_ROSETTA_WARN_MIN_SHARE_PCT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(10.0)
}

/// How long between WARNs. The census line is logged every tick regardless; the
/// WARN is the nudge, and a nudge that fires every 30 minutes forever is noise.
const ROSETTA_WARN_COOLDOWN_S: u64 = 6 * 3600;

static ROSETTA_LAST_WARN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Pure decision: is a WARN due for this census at `now` (unix seconds)?
fn rosetta_warn_due(
    census: &TranslatedCensus,
    min_procs: usize,
    min_share_pct: f64,
    last_warn_s: u64,
    now_s: u64,
) -> bool {
    // A census with nothing translated is never "a translated tree", whatever
    // the operator set the thresholds to.
    census.translated > 0
        && census.translated >= min_procs
        && census.share_pct() >= min_share_pct
        && now_s.saturating_sub(last_warn_s) >= ROSETTA_WARN_COOLDOWN_S
}

fn note_rosetta_census(census: &TranslatedCensus) {
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = ROSETTA_LAST_WARN.load(std::sync::atomic::Ordering::Relaxed);
    if !rosetta_warn_due(
        census,
        rosetta_warn_min_procs(),
        rosetta_warn_min_share_pct(),
        last,
        now_s,
    ) {
        return;
    }
    ROSETTA_LAST_WARN.store(now_s, std::sync::atomic::Ordering::Relaxed);
    tracing::warn!(
        job = JOB,
        verdict = "rosetta_translated_tree",
        measured = true,
        n_considered = census.total,
        translated = census.translated,
        share_pct = census.share_pct() as i64,
        top = ?census.top,
        "mac-health: an Apple Silicon host is running much of its process tree under Rosetta; \
         every spawn there costs ~12x the CPU of a native one (MO-3622). Usual cause: an \
         Intel-only tmux server, whose panes hand x86_64 down to every universal binary. \
         Check `sysctl -n sysctl.proc_translated` in a lane shell and `file $(which tmux)`"
    );
}

fn one_pass() {
    let grace = ray_orphan_grace_s();
    let pw_grace = playwright_chrome_grace_s();
    let rustc_grace = rustc_orphan_grace_s();
    let zombie_grace = zombie_grace_s();
    let max_claude = max_claude();

    // --- Ray orphan sweep ---
    if !raylet_running() {
        let orphans = orphaned_ray_workers(grace);
        if !orphans.is_empty() {
            tracing::warn!(
                job = JOB,
                count = orphans.len(),
                grace_s = grace,
                "mac-health: orphaned ray:: workers with no live raylet — sending SIGTERM"
            );
            for (pid, age_s, cmd) in &orphans {
                tracing::info!(
                    job = JOB, pid, age_s, cmd = %cmd,
                    "mac-health: SIGTERM orphaned ray:: worker"
                );
                let _ = std::process::Command::new("kill")
                    .args([&pid.to_string()])
                    .output();
            }
        } else {
            tracing::debug!(job = JOB, "mac-health: no orphaned ray:: workers");
        }
    } else {
        tracing::debug!(
            job = JOB,
            "mac-health: raylet running, skipping ray orphan sweep"
        );
    }

    // --- Orphaned rustc + true zombie sweep ---
    let mut rustc_reaped = 0usize;
    let mut zombies_seen = 0usize;
    let mut zombies_owned_reported = 0usize;
    match health_process_snapshot() {
        Some(rows) if !rows.is_empty() => {
            let rustc = orphaned_debug_rustc(&rows, rustc_grace);
            for process in &rustc {
                tracing::warn!(
                    job = JOB,
                    pid = process.pid,
                    age_s = process.elapsed_s,
                    "mac-health: SIGTERM orphaned debug rustc whose cargo parent is gone"
                );
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &process.pid.to_string()])
                    .output();
            }
            rustc_reaped = rustc.len();

            (zombies_seen, zombies_owned_reported) =
                report_zombie_children(&rows, zombie_grace, std::process::id());
        }
        _ => tracing::warn!(
            job = JOB,
            "mac-health: process-state snapshot unreadable; rustc/zombie cleanup did NOT run"
        ),
    }

    // --- Orphaned Playwright Chrome sweep ---
    let (pw_orphans, pw_rows_parsed) = orphaned_playwright_chromes(pw_grace);
    if pw_rows_parsed == 0 {
        // `ps -A` on a live machine always has rows. Zero parsed means the
        // PROBE is broken, not that the machine is quiet — say so loudly rather
        // than reporting a clean sweep.
        tracing::warn!(
            job = JOB,
            "mac-health: parsed 0 rows from `ps -A` — the orphan sweep did NOT run. \
             This is a broken probe, not a clean machine (AMUX-3972)."
        );
    }
    if !pw_orphans.is_empty() {
        tracing::warn!(
            job = JOB,
            count = pw_orphans.len(),
            grace_s = pw_grace,
            "mac-health: orphaned Playwright temp-profile Chrome processes — sending SIGTERM"
        );
        for (pid, age_s) in &pw_orphans {
            tracing::info!(
                job = JOB,
                pid,
                age_s,
                "mac-health: SIGTERM orphaned Playwright Chrome root"
            );
            let _ = std::process::Command::new("kill")
                .args([&pid.to_string()])
                .output();
        }
    } else {
        tracing::debug!(
            job = JOB,
            rows_parsed = pw_rows_parsed,
            "mac-health: no orphaned Playwright Chrome processes"
        );
    }

    // --- Memory pressure: reap what amux owns, and NAME the rest ---
    let swap_pct = swap_used_pct();
    let mut panes_reaped = 0usize;
    if swap_pct.is_some_and(|p| p >= mem_reap_swap_pct()) {
        for name in stale_test_panes(test_pane_grace_s()) {
            let st = crate::backend::tmux::session_target(&name);
            if std::process::Command::new("tmux")
                .args(["kill-session", "-t", &st])
                .status()
                .is_ok_and(|st| st.success())
            {
                panes_reaped += 1;
                tracing::info!(job = JOB, pane = %name, "mac-health: reaped a stale test pane under memory pressure");
            }
        }
        let memory = super::memory_consumers::snapshot();
        tracing::warn!(
            job = JOB,
            measured = memory.measured,
            n_considered = memory.n_considered,
            memory_metric = memory.metric,
            why_unmeasured = ?memory.why_unmeasured,
            swap_pct = swap_pct.unwrap_or(-1.0) as i64,
            threshold_pct = mem_reap_swap_pct() as i64,
            panes_reaped,
            top_consumers = ?memory.consumers,
            knob = "AMUX_MEM_REAP_SWAP_PCT",
            "mac-health: host is under memory pressure — reaped amux's own stale test panes. \
             Anything named above that is not amux's is a human's call, not this job's."
        );
    }

    // --- SIP-protected indexing daemons: exclude their known churn sources ---
    // Unlike the arm above, this does not wait for swap pressure: excluding a
    // directory from Spotlight has no downside, so the right time to do it is
    // as soon as the daemon that would benefit is hot, not after the host is
    // already at 85%+ swap. It is idempotent (the sentinel either exists or
    // it does not) and safe to run every tick.
    let hot_daemons = hot_indexing_daemons(indexing_daemon_cpu_above());
    let mut spotlight_newly_excluded = Vec::new();
    if !hot_daemons.is_empty() {
        for p in spotlight_exclude_paths() {
            match ensure_spotlight_excluded(&p) {
                Ok(true) => spotlight_newly_excluded.push(p.display().to_string()),
                Ok(false) => {}
                Err(e) => tracing::debug!(
                    job = JOB, path = %p.display(), error = %e,
                    "mac-health: spotlight-exclude failed"
                ),
            }
        }
        let daemons_str = hot_daemons
            .iter()
            .map(|(n, c)| format!("{n}={c:.0}%"))
            .collect::<Vec<_>>()
            .join(" ");
        if !spotlight_newly_excluded.is_empty() {
            tracing::warn!(
                job = JOB,
                daemons = %daemons_str,
                excluded = %spotlight_newly_excluded.join(", "),
                "mac-health: SIP-protected indexing daemon(s) hot — dropped .metadata_never_index \
                 in known churn sources (non-destructive, reversible; can't kill fseventsd — SIP \
                 blocks it — so this starves the churn instead; an already-queued backlog still \
                 drains on its own, this is not instant)"
            );
        } else {
            tracing::debug!(
                job = JOB, daemons = %daemons_str,
                "mac-health: indexing daemon(s) hot but every known churn source is already excluded"
            );
        }
        // Say which of the hot daemons this arm CANNOT help, every time it runs.
        // Otherwise the two lines above are the only signal and both imply the
        // lever applies to everything in `daemons_str`.
        let unreachable = hot_daemons
            .iter()
            .filter(|(n, _)| !spotlight_exclusion_can_reach(n))
            .map(|(n, c)| format!("{n}={c:.0}%"))
            .collect::<Vec<_>>();
        if !unreachable.is_empty() {
            tracing::warn!(
                job = JOB,
                daemons = %unreachable.join(" "),
                measured = true,
                verdict = "spotlight_exclusion_cannot_reach_daemon",
                "mac-health: these hot daemons are NOT addressable by Spotlight exclusion — they                  journal volume events regardless of what is indexed. Adding more exclude paths                  will not lower them. fseventsd is also SIP-protected (csrutil enabled, binary                  flagged restricted), so no signal reaches it either: a reboot on the owner's                  schedule is the only thing that clears it (MO-3326)"
            );
        }
    }

    // --- Rosetta census (MO-3622) ---
    let rosetta = rosetta_census();
    if let Some(census) = &rosetta {
        note_rosetta_census(census);
    }

    // --- Claude process count ---
    let claude_count = check_claude_count(max_claude);
    tracing::info!(
        job = JOB,
        claude_count = claude_count.map(|c| c as i64).unwrap_or(-1),
        // The discriminator the old line lacked: a real 0 and a failed probe
        // rendered identically, so nobody could tell a quiet host from a blind
        // one. -1 is never a process count.
        claude_count_measured = claude_count.is_some(),
        max_claude,
        swap_pct = swap_pct.unwrap_or(-1.0) as i64,
        swap_measured = swap_pct.is_some(),
        panes_reaped,
        ray_alive = raylet_running(),
        playwright_chromes_reaped = pw_orphans.len(),
        rustc_reaped,
        zombies_seen,
        zombies_reaped = 0usize,
        zombies_owned_reported,
        indexing_daemons_hot = hot_daemons.len(),
        spotlight_newly_excluded = spotlight_newly_excluded.len(),
        // -1 is never a count: not an Apple Silicon build, or ps failed.
        translated_procs = rosetta.as_ref().map(|r| r.translated as i64).unwrap_or(-1),
        translated_of = rosetta.as_ref().map(|r| r.total as i64).unwrap_or(-1),
        translated_measured = rosetta.is_some(),
        "mac-health tick"
    );
}

pub fn spawn() -> super::PeriodicTask {
    let interval = Duration::from_secs(tick_secs());
    super::spawn_periodic_every(JOB, interval, || async {
        tokio::task::spawn_blocking(one_pass).await.ok();
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The predicate this whole arm hinges on: only the SIP-protected
    /// indexing daemons it can't reap by any other means should match, not
    /// every process whose name happens to contain a substring.
    #[test]
    fn indexing_daemon_matching_is_prefix_not_substring() {
        for name in [
            "fseventsd",
            "ecosystemd",
            "ecosystemanalyticsd",
            "mds",
            "mds_stores",
            "mdworker",
            "mdworker_shared",
        ] {
            assert!(
                is_indexing_daemon(name),
                "{name} must match — it's what this arm exists to find"
            );
        }
        for name in ["rustc", "Chrome", "claude", "xecosystemd", "notmds"] {
            assert!(
                !is_indexing_daemon(name),
                "{name} must NOT match — a substring hit would exclude the wrong host state"
            );
        }
    }

    #[test]
    fn ensure_spotlight_excluded_is_idempotent_and_leaves_a_real_sentinel() {
        let dir = tempfile::tempdir().expect("tempdir");
        // First call: the directory is unmarked, so this drops the sentinel.
        assert_eq!(ensure_spotlight_excluded(dir.path()), Ok(true));
        assert!(dir.path().join(".metadata_never_index").exists());
        // Second call on the same directory: already excluded, nothing to do.
        // A job that re-touches this every 30-minute tick without noticing
        // would generate a WARN line every tick forever, which is exactly the
        // kind of noise ethos rule 5 is about.
        assert_eq!(ensure_spotlight_excluded(dir.path()), Ok(false));
    }

    #[test]
    fn ensure_spotlight_excluded_skips_non_directories_without_erroring() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist");
        assert_eq!(ensure_spotlight_excluded(&missing), Ok(false));
        let file = dir.path().join("a-file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(ensure_spotlight_excluded(&file), Ok(false));
    }

    #[test]
    fn shellexpand_home_only_touches_a_leading_tilde_slash() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/Users/owner".into());
        assert_eq!(shellexpand_home("~/Dev"), format!("{home}/Dev"));
        assert_eq!(
            shellexpand_home("/private/tmp/claude-501"),
            "/private/tmp/claude-501"
        );
        // A bare `~` with no trailing slash is not the pattern this function
        // promises to handle — must pass through unchanged, not panic.
        assert_eq!(shellexpand_home("~"), "~");
    }

    #[test]
    fn etime_parses_correctly() {
        assert_eq!(parse_etime("01:30"), Some(90));
        assert_eq!(parse_etime("01:01:00"), Some(3660));
        assert_eq!(parse_etime("1-02:00:00"), Some(93600));
        assert_eq!(parse_etime("00:05"), Some(5));
        // Malformed -> None, not a panic.
        assert_eq!(parse_etime("bad"), None);
    }

    #[test]
    fn a_registered_worker_with_a_harness_prefix_is_never_reaped() {
        // 2026-11-17: `e2e-audit` was a real worker, killed at 85% swap 30
        // minutes after it started. Its sessions/<name>.env is what makes it a
        // lane; the harness panes beside it have none.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/e2e-audit.env"), "CC_DIR=\"/tmp\"\n").unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let registered = |bare: &str| crate::api::session_verbs::env_path(bare).exists();
        let (now, grace) = (10_000, 1_800);
        assert!(
            !harness_pane_is_stale("amux-e2e-audit", 0, now, grace, registered),
            "a registered worker is somebody's work in progress"
        );
        assert!(
            harness_pane_is_stale("amux-e2e-life-desktop-1788996104537", 0, now, grace, registered),
            "an unregistered harness pane is still reaped"
        );
    }

    #[test]
    fn the_pressure_arm_reaps_only_harness_panes_and_only_when_stale() {
        // The rule this job must not get wrong: a real lane is somebody's work
        // in progress. Only prefixes a HARNESS mints are eligible, and only
        // once they are old enough that no run still owns them. This calls the
        // shipped rule; a copy of its prefix list here stayed green while the
        // rule killed a registered worker named e2e-audit (2026-11-17).
        let (now, grace) = (10_000, 1_800);
        let eligible =
            |bare: &str| harness_pane_is_stale(&format!("amux-{bare}"), 0, now, grace, |_| false);

        // Real workers, including ones whose names merely CONTAIN a harness
        // word — a prefix test and a substring test differ exactly here.
        for lane in [
            "amux",
            "backend",
            "mixpeek-orchestrator",
            "amux-testing-e2e",
            "gtm-e2e-runner",
            "my-callback-b-worker",
        ] {
            assert!(
                !eligible(lane),
                "{lane} is a real lane and must never be reaped"
            );
        }
        for harness in [
            "e2e-life-desktop-1788996104537",
            "board-reviewer-ios-safari-1788976843246",
            "callback-b-desktop-1788849272894",
        ] {
            assert!(
                eligible(harness),
                "{harness} is harness scaffolding and should be eligible"
            );
        }

        // Age gates independently of the name: a pane from a RUNNING test is
        // not stale, and reaping it would kill the run that owns it.
        let fresh = now - grace + 1;
        assert!(!harness_pane_is_stale("amux-e2e-life-desktop-1", fresh, now, grace, |_| false));
        assert!(harness_pane_is_stale("amux-e2e-life-desktop-1", now - grace, now, grace, |_| false));
        // Only amux's own panes, never another tmux user's.
        assert!(!harness_pane_is_stale("e2e-life-desktop-1", 0, now, grace, |_| false));
        assert!(
            test_pane_grace_s() > 0,
            "a zero grace would reap panes belonging to a live run"
        );
        assert!(mem_reap_swap_pct() > 0.0 && mem_reap_swap_pct() <= 100.0);
    }

    #[test]
    fn swap_and_consumers_report_absence_rather_than_a_false_zero() {
        // Both feed a decision to KILL things, so "could not measure" must not
        // arrive as a number. swap_used_pct returns Option and the tick logs
        // swap_measured beside it; the ranking says so in words.
        // On macOS this MUST measure. Returning None here is the launchd-PATH
        // bug: /usr/sbin is not on the server's PATH, so a bare `sysctl` never
        // spawns and the arm silently never fires. Asserting Some is what
        // makes that a red test instead of a quiet -1 in a log nobody reads.
        #[cfg(target_os = "macos")]
        {
            let p = swap_used_pct().expect("swap must be measurable on macOS — check SYSCTL_PATHS");
            assert!((0.0..=100.0).contains(&p), "swap pct out of range: {p}");
        }
        // The memory snapshot has its own native and malformed-output controls.
    }

    /// The two causes of None, pinned apart. Without these, the fix to
    /// `total <= 0.0` is invisible and a later "simplification" back to None
    /// reads as harmless.
    #[test]
    fn a_host_with_no_swap_file_reports_zero_percent_not_unmeasurable() {
        // What this machine actually prints, verbatim.
        let real = "total = 0.00M  used = 0.00M  free = 0.00M  (encrypted)";
        assert_eq!(
            parse_swap_pct(real),
            Some(0.0),
            "no swap configured is 0% in use, not blind"
        );
    }

    #[test]
    fn a_host_with_swap_in_use_still_reports_the_percentage() {
        // The control. A fix that returned Some(0.0) unconditionally would pass
        // the test above and silently disable the reaping arm on a host at 95%.
        let hot = "total = 1024.00M  used = 512.00M  free = 512.00M  (encrypted)";
        assert_eq!(parse_swap_pct(hot), Some(50.0));
        let full = "total = 32768.00M  used = 31284.00M  free = 1484.00M  (encrypted)";
        assert!(parse_swap_pct(full).is_some_and(|p| p > 95.0));
    }

    #[test]
    fn output_that_cannot_be_parsed_is_still_none() {
        // None must keep meaning "could not read it" — that is what the
        // launchd-PATH assertion below relies on.
        assert_eq!(parse_swap_pct(""), None);
        assert_eq!(parse_swap_pct("sysctl: unknown oid 'vm.swapusage'"), None);
        assert_eq!(parse_swap_pct("total = M  used = M"), None);
    }

    #[test]
    fn ray_orphan_grace_filters_young_processes() {
        // parse_etime + grace check: a 60s-old worker with a 120s grace is kept.
        let age = parse_etime("01:00").unwrap_or(0);
        assert!(age < 120, "60s < 120s grace, should not be reaped");
        let age2 = parse_etime("03:00").unwrap_or(0);
        assert!(age2 >= 120, "180s >= 120s grace, eligible");
    }

    #[test]
    fn orphaned_debug_rustc_is_reaped_but_live_and_release_builds_are_not() {
        let rows = health_process_rows(
            " 101 1 S 11:00 /toolchain/bin/rustc crate.rs --out-dir /repo/target/debug/deps\n\
             102 99 S 11:00 /toolchain/bin/rustc crate.rs --out-dir /repo/target/debug/deps\n\
             103 1 S 11:00 /toolchain/bin/rustc crate.rs --out-dir /repo/target/release/deps\n\
             104 1 S 00:20 /toolchain/bin/rustc crate.rs --out-dir /repo/target/debug/deps",
        );
        let selected = orphaned_debug_rustc(&rows, 600);
        assert_eq!(
            selected.iter().map(|p| p.pid).collect::<Vec<_>>(),
            vec![101]
        );
    }

    #[test]
    fn zombie_report_classifies_parent_relationship_without_cleanup() {
        let rows = health_process_rows(
            " 200 1 S 20:00 /opt/amux/bin/amux-server\n\
             201 200 Z 05:00 [helper] <defunct>\n\
             300 1 S 20:00 /Applications/Other.app/other\n\
             301 300 Z 05:00 [child] <defunct>\n\
             401 1 Z 05:00 [orphan] <defunct>\n\
             402 200 Z 00:10 [young] <defunct>",
        );
        let (owned, zombies) = owned_zombie_children(&rows, 60, 200);
        assert_eq!(owned, vec![201]);
        assert_eq!(
            zombies.iter().map(|p| p.pid).collect::<Vec<_>>(),
            vec![201, 301, 401]
        );
    }

    #[test]
    fn zombie_report_preserves_real_child_exit_status_for_its_waiter() {
        struct OwnedChild(std::process::Child);
        impl Drop for OwnedChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = OwnedChild(
            std::process::Command::new("sh")
                .args(["-c", "exit 37"])
                .spawn()
                .expect("spawn real child"),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let rows = loop {
            let rows = health_process_snapshot()
                .expect("measure real process state")
                .into_iter()
                .filter(|p| p.pid == child.0.id())
                .collect::<Vec<_>>();
            if rows.iter().any(|p| p.state.starts_with('Z')) {
                break rows;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child did not reach observable zombie state"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(report_zombie_children(&rows, 0, std::process::id()), (1, 1));
        assert_eq!(
            child
                .0
                .wait()
                .expect("health observer must not steal wait status")
                .code(),
            Some(37)
        );
    }

    #[test]
    fn zombie_warning_sample_is_bounded_but_keeps_ownership_context() {
        let rows = (0..12)
            .map(|n| HealthProcess {
                pid: 100 + n,
                ppid: 200 + n,
                state: "Z".into(),
                elapsed_s: 300 + u64::from(n),
                command: "[child] <defunct>".into(),
            })
            .collect::<Vec<_>>();
        let sample = zombie_log_sample(&rows);
        assert_eq!(sample.split(", ").count(), ZOMBIE_LOG_SAMPLE);
        assert!(sample.contains("pid=100/ppid=200/age=300s"));
        assert!(
            !sample.contains("pid=108/"),
            "the log sample must stay bounded: {sample}"
        );
    }

    #[test]
    fn malformed_and_empty_process_snapshots_fail_closed() {
        assert!(health_process_rows("").is_empty());
        assert!(health_process_rows("not a ps row\n1 nope Z 1:00 cmd").is_empty());
        let rows = health_process_rows(" 5 1 ? bad /toolchain/bin/rustc --out-dir /x/target/debug");
        assert!(orphaned_debug_rustc(&rows, 0).is_empty());
        assert_eq!(owned_zombie_children(&rows, 0, 1), (Vec::new(), Vec::new()));
    }
}

#[cfg(test)]
mod ps_row_tests {
    use super::*;

    /// A REAL row, captured verbatim from `ps -A -o pid=,ppid=,etime=,command=`
    /// on 2026-08-31 while eight orphaned Chromes were live. The leading spaces
    /// are the whole point: `ps` right-aligns pid and ppid, and it was that
    /// padding the old `splitn(4, ' ')` consumed.
    const REAL_ROW: &str =
        " 5923     1       10:41 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome \
--user-data-dir=/var/folders/0x/T/.tmpLbY4NA/playwright-auth/profile";

    /// GUARDS THE FIXTURE ITSELF. If someone "tidies" the leading whitespace out
    /// of REAL_ROW, every assertion below still passes and stops testing the bug
    /// — the padding IS the input under test.
    #[test]
    fn the_fixture_is_actually_padded_or_it_tests_nothing() {
        assert!(
            REAL_ROW.starts_with(' '),
            "REAL_ROW must keep ps's right-alignment padding; without it this \
             module cannot fail on the defect it exists for"
        );
        // And the old predicate really is defeated by it, so the cell below is
        // not merely asserting that a correct parser is correct.
        let old: Vec<&str> = REAL_ROW.splitn(4, ' ').filter(|s| !s.is_empty()).collect();
        assert!(
            old.len() < 4,
            "the pre-AMUX-3972 parse must FAIL on this row (got {} parts) — if it \
             succeeds, this fixture no longer reproduces the bug",
            old.len()
        );
    }

    #[test]
    fn a_padded_ps_row_parses_into_its_four_fields() {
        let (pid, ppid, etime, cmd) = ps_row(REAL_ROW).expect("a real ps row must parse");
        assert_eq!(pid, 5923);
        assert_eq!(ppid, 1);
        assert_eq!(etime, "10:41");
        assert!(
            cmd.starts_with("/Applications/Google Chrome.app/"),
            "cmd was: {cmd}"
        );
        // The command must survive intact through the re-join, or the reaper's
        // `contains` checks silently stop matching.
        assert!(cmd.contains("playwright-auth/profile"), "cmd was: {cmd}");
        assert!(cmd.contains("/T/.tmp"), "cmd was: {cmd}");
    }

    #[test]
    fn the_reaper_selects_that_row_end_to_end() {
        // The predicate the reaper actually applies, against the real row.
        let (_, ppid, _, cmd) = ps_row(REAL_ROW).unwrap();
        assert_eq!(ppid, 1, "orphaned to init");
        assert!(cmd.contains("Google Chrome"));
        assert!(cmd.contains("/T/.tmp") && cmd.contains("playwright-auth/profile"));
    }

    /// The arm drops Spotlight sentinels and then reports on daemons it cannot
    /// affect. This pins WHICH ones it cannot, because the whole failure mode is
    /// a log line that reads as "remedy applied and working" over a daemon the
    /// remedy never touched. If someone adds fseventsd back to the reachable
    /// set, this goes red rather than the fleet quietly re-learning it.
    #[test]
    fn spotlight_exclusion_is_not_claimed_to_reach_fseventsd() {
        // Not reachable: journals volume events regardless of what is indexed,
        // verified 2026-09-14 with ~/Dev fully excluded and fseventsd at 110%.
        assert!(!spotlight_exclusion_can_reach("fseventsd"));
        // `ps comm` truncation must not smuggle it back in as "reachable".
        assert!(!spotlight_exclusion_can_reach("fseventsd_foo"));
        // The mds family IS reachable — that is why the arm still exists, and a
        // change that made this blanket-false would quietly disable a real fix.
        for reachable in [
            "mds",
            "mds_stores",
            "mdworker",
            "mdworker_shared",
            "ecosystemd",
        ] {
            assert!(
                spotlight_exclusion_can_reach(reachable),
                "{reachable} is addressable by a Spotlight exclusion and must stay so"
            );
        }
    }

    #[test]
    fn rows_without_a_command_are_rejected_rather_than_half_parsed() {
        assert!(ps_row("  123   1   00:01").is_none(), "no command field");
        assert!(ps_row("").is_none());
        assert!(
            ps_row("not a ps row at all").is_none(),
            "pid must be numeric"
        );
    }

    // ---- MO-3622: the translated-tree census can fail -----------------------

    #[test]
    fn translated_census_reads_the_p_translated_bit_from_ps_flags() {
        // Real `ps -A -o flags=,comm=` shapes from the affected host: 0x34004 is
        // a translated bash, 0x4004 a native launchd, 0x34084 a translated git.
        let text = "  4004 /sbin/launchd\n\
                    34004 bash\n\
                    34004 /bin/bash\n\
                    34084 /usr/bin/git\n\
                    4004 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome\n\
                    34004 /Applications/Some Tool.app/Contents/MacOS/Some Tool\n\
                    not-hex bash\n\
                    4004\n\
                    \n";
        let c = parse_translated_census(text);
        assert_eq!(c.total, 6, "unparseable rows are not counted as processes");
        assert_eq!(c.translated, 4);
        assert_eq!(
            c.top[0],
            ("bash".to_string(), 2),
            "basename groups /bin/bash with bash"
        );
        assert!(c.top.contains(&("git".to_string(), 1)));
        // A name with spaces survives whole.
        assert!(c.top.contains(&("Some Tool".to_string(), 1)));
        assert!((c.share_pct() - 66.666).abs() < 0.01);
    }

    #[test]
    fn a_native_host_is_never_flagged() {
        let text = "4004 /sbin/launchd\n4004 bash\n4004 git\n";
        let c = parse_translated_census(text);
        assert_eq!(c.translated, 0);
        assert!(!rosetta_warn_due(&c, 0, 0.0, 0, 10_000_000));
        assert_eq!(parse_translated_census("").share_pct(), 0.0);
    }

    #[test]
    fn rosetta_warn_needs_count_share_and_an_expired_cooldown() {
        let c = TranslatedCensus {
            total: 1000,
            translated: 200,
            top: vec![],
        };
        let now = 10_000_000;
        assert!(rosetta_warn_due(&c, 40, 10.0, 0, now));
        // Too few translated processes in absolute terms.
        assert!(!rosetta_warn_due(&c, 300, 10.0, 0, now));
        // Too small a share of a big table.
        assert!(!rosetta_warn_due(&c, 40, 25.0, 0, now));
        // Inside the cooldown: the census line still logs, the nudge does not.
        assert!(!rosetta_warn_due(&c, 40, 10.0, now - 60, now));
        assert!(rosetta_warn_due(
            &c,
            40,
            10.0,
            now - ROSETTA_WARN_COOLDOWN_S,
            now
        ));
    }
}
