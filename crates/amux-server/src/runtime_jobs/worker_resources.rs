//! Per-worker resource sampling: CPU, RSS, process count per worker, stored
//! every 30s so "which worker was burning cores at 03:00" has an answer.
//!
//! Reuses the host_guard's tmux-pane-to-worker mapping, then aggregates per
//! worker and writes to `worker_resource_samples`. The same tick also checks
//! per-worker resource caps: a worker whose total RSS exceeds
//! `AMUX_WORKER_MAX_RSS_MB` gets a WARN log so the metrics endpoint can
//! surface it.
//!
//! Retention is 7 days by default (`AMUX_WORKER_METRICS_RETAIN_DAYS`).

use crate::api::AppState;
use crate::db::WriteOutcome;
use std::collections::HashMap;

use super::registry::ids;

const JOB: &str = ids::WORKER_RESOURCES;

fn env_u64(k: &str, default: u64) -> u64 {
    std::env::var(k)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn tick_secs() -> u64 {
    env_u64("AMUX_WORKER_RESOURCES_EVERY_SECS", 30).max(10)
}

fn retain_days() -> u64 {
    env_u64("AMUX_WORKER_METRICS_RETAIN_DAYS", 7).max(1)
}

fn global_max_rss_mb() -> u64 {
    env_u64("AMUX_WORKER_MAX_RSS_MB", 0)
}

fn max_concurrent_active() -> u64 {
    env_u64("AMUX_MAX_CONCURRENT_ACTIVE", 0)
}

/// One worker's aggregated resource snapshot.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct WorkerSnapshot {
    pub session: String,
    pub rss_kb: u64,
    pub cpu_pct: f64,
    pub n_procs: u32,
    pub n_threads: u32,
}

/// Walk the parent chain to find which worker owns a process.
/// Each pane's direct child with that child's children, sorted, per worker.
/// amux launches the provider through `sh -c "cd … && … claude …"`, so the
/// direct child is that `sh` and Claude is one level down; a provider started
/// directly is the direct child, and its own children inherit its environment.
fn provider_trees(parents: &HashMap<u32, u32>, panes: &HashMap<u32, String>) -> Vec<(String, Vec<u32>)> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, &ppid) in parents {
        children.entry(ppid).or_default().push(pid);
    }
    let mut trees = Vec::new();
    for (&shell, worker) in panes {
        let mut direct = children.get(&shell).cloned().unwrap_or_default();
        direct.sort_unstable();
        for child in direct {
            let mut tree = vec![child];
            let mut below = children.get(&child).cloned().unwrap_or_default();
            below.sort_unstable();
            tree.extend(below);
            trees.push((worker.clone(), tree));
        }
    }
    trees
}

fn find_owner<'a>(
    pid: u32,
    panes: &'a HashMap<u32, String>,
    parents: &HashMap<u32, u32>,
) -> Option<&'a String> {
    let mut p = pid;
    for _ in 0..64 {
        if let Some(w) = panes.get(&p) {
            return Some(w);
        }
        p = *parents.get(&p)?;
        if p <= 1 {
            return None;
        }
    }
    None
}

/// Tool host processes in `ps -axo pid=,ppid=,rss=,time=,etime=,nice=,comm=`.
/// `comm` is the last column and may hold spaces.
fn runner_pids(ps_text: &str) -> Vec<u32> {
    ps_text.lines().filter_map(|l| {
        let mut f = l.split_whitespace();
        let pid = f.next()?.parse().ok()?;
        crate::tool_host::is_runner(&f.skip(5).collect::<Vec<_>>().join(" ")).then_some(pid)
    }).collect()
}

/// Whether a worker's own commands run in its tool host, which is where its
/// priority is applied (2026-12-25: a worker set to high had started before the
/// host existed, its commands ran beside everyone's, and nothing said so).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Reach {
    /// The pane's child: a restart changes it, and then nothing is known yet.
    agent: u32,
    /// None until one of its commands has been seen running.
    in_host: Option<bool>,
}

fn reach_map() -> &'static std::sync::Mutex<HashMap<String, Reach>> {
    static M: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Reach>>> = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

/// Whether `worker`'s commands run in its tool host, from the last sample that
/// saw one. None when none has been seen since it started.
pub fn commands_in_host(worker: &str) -> Option<bool> {
    reach_map().lock().unwrap_or_else(|e| e.into_inner()).get(worker).and_then(|r| r.in_host)
}

/// Read each worker's [`Reach`] from `ps -axww -o pid=,ppid=,command=`.
///
/// Claude's commands begin by sourcing its shell snapshot. In a worker's pane,
/// that text on a shell is a command running outside the host, and on
/// `amux-tool-runner tool-run` it is one the host runs. A `tool-run --exec` is
/// safe-cargo.sh, `amux land` or the pre-push hook moving itself there, which
/// says nothing about the worker's other commands. The environment is not read:
/// `ps e` does not show it reliably. With no command running, the last answer
/// stands while the agent is the same process.
fn reach_of(ps_text: &str, panes: &HashMap<u32, String>, before: &HashMap<String, Reach>) -> HashMap<String, Reach> {
    let rows: Vec<(u32, u32, &str)> = ps_text.lines().filter_map(|l| {
        let (pid, rest) = l.trim_start().split_once(char::is_whitespace)?;
        let (ppid, command) = rest.trim_start().split_once(char::is_whitespace)?;
        Some((pid.parse().ok()?, ppid.parse().ok()?, command.trim_start()))
    }).collect();
    let parents: HashMap<u32, u32> = rows.iter().map(|&(pid, ppid, _)| (pid, ppid)).collect();
    let mut out: HashMap<String, Reach> = HashMap::new();
    for &(pid, ppid, _) in &rows {
        if let Some(w) = panes.get(&ppid) {
            let r = out.entry(w.clone()).or_insert(Reach { agent: pid, in_host: None });
            r.agent = r.agent.min(pid);
        }
    }
    for &(_, ppid, command) in rows.iter().filter(|r| r.2.contains("shell-snapshots/snapshot-")) {
        let Some(r) = find_owner(ppid, panes, &parents).and_then(|w| out.get_mut(w)) else { continue };
        // On its way there: the wrapper lives for milliseconds, then runs `tool-run`.
        if command.split("shell-snapshots/").next().is_some_and(|before| before.contains("amux-tool-shell")) {
            continue;
        }
        let hosted = command.split_once(" tool-run ").is_some_and(|(exe, _)| crate::tool_host::is_runner(exe) && !exe.contains("shell-snapshots/"));
        // One command outside it is enough: the priority does not reach that one.
        r.in_host = Some(hosted && r.in_host != Some(false));
    }
    for (w, r) in out.iter_mut().filter(|(_, r)| r.in_host.is_none()) {
        r.in_host = before.get(w).filter(|b| b.agent == r.agent).and_then(|b| b.in_host);
    }
    out
}

fn sample_reach(panes: &HashMap<u32, String>) {
    if !cfg!(target_os = "macos") {
        return; // the host exists on macOS only
    }
    let Some(ps) = std::process::Command::new("ps").args(["-axww", "-o", "pid=,ppid=,command="]).output().ok()
        .filter(|o| o.status.success()) else { return };
    let mut m = reach_map().lock().unwrap_or_else(|e| e.into_inner());
    *m = reach_of(&String::from_utf8_lossy(&ps.stdout), panes, &m);
}

/// Of `(worker, is it high, is it reached)`, the high workers whose priority does
/// not reach their commands and that `told` has not named. One is named again
/// only after it was reached or lowered.
fn newly_unreached(now: &[(String, bool, Option<bool>)], told: &mut std::collections::HashSet<String>) -> Vec<String> {
    let mut new = Vec::new();
    for (w, high, reached) in now {
        match (*high, *reached) {
            (true, Some(false)) => if told.insert(w.clone()) { new.push(w.clone()) },
            (true, None) => {}
            _ => { told.remove(w); }
        }
    }
    new
}

/// Say it once when a high worker's commands do not get its priority. Blocking.
fn note_unreached(snapshots: &[WorkerSnapshot]) {
    static TOLD: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    let home = crate::config::amux_home();
    let now: Vec<_> = snapshots.iter()
        .map(|s| (s.session.clone(), crate::tool_host::priority_of(&home, &s.session) == crate::tool_host::Priority::High, commands_in_host(&s.session)))
        .collect();
    let mut told = TOLD.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    for w in newly_unreached(&now, &mut told) {
        tracing::warn!(target: "amux::worker_resources", verdict = "worker_priority_not_in_force", worker = %w,
            measured = true, n_considered = now.len(),
            why = crate::tool_host::unreached_reason(&home, &w),
            "{w} is set to high priority and its commands do not get it");
    }
}

/// Every process: its program's name and the worker it runs for ("" when none). Blocking.
/// The Networking tab charges traffic and open ports to workers with it (api/network).
pub(crate) fn process_owners() -> Option<HashMap<u32, (String, String)>> {
    let read = |cmd: &str, args: &[&str]| std::process::Command::new(cmd).args(args).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let ps = read("ps", &["-axo", "pid=,ppid=,rss=,time=,etime=,nice=,comm="])?;
    let mut panes = read("tmux", &["list-panes", "-a", "-F", "#{session_name} #{pane_pid}"]).map(|t| super::host_guard::parse_panes(&t)).unwrap_or_default();
    let runners = runner_pids(&ps);
    panes.extend(crate::tool_host::host_pids(&crate::config::amux_home(), |pid| runners.contains(&pid)));
    Some(owners_in(&ps, &panes))
}

fn owners_in(ps: &str, panes: &HashMap<u32, String>) -> HashMap<u32, (String, String)> {
    let rows: Vec<(u32, u32, String)> = ps.lines().filter_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        let comm = w.get(6..)?.join(" ");
        Some((w[0].parse().ok()?, w[1].parse().ok()?, comm.rsplit('/').next().unwrap_or("").trim_start_matches('-').to_string()))
    }).collect();
    let parents: HashMap<u32, u32> = rows.iter().map(|r| (r.0, r.1)).collect();
    rows.into_iter().map(|(pid, _, name)| (pid, (name, find_owner(pid, panes, &parents).cloned().unwrap_or_default()))).collect()
}

/// Sample every worker's resource usage from ps + tmux pane mapping.
pub fn sample_workers() -> Vec<WorkerSnapshot> {
    let ps_out = std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid=,rss=,time=,etime=,nice=,comm="])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());

    let pane_out = std::process::Command::new("tmux")
        .args(["list-panes", "-a", "-F", "#{session_name} #{pane_pid}"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());

    let (Some(ps_text), Some(pane_text)) = (ps_out, pane_out) else {
        return Vec::new();
    };

    let mut panes = super::host_guard::parse_panes(&pane_text);
    if panes.is_empty() {
        return Vec::new();
    }
    sample_reach(&panes); // the panes alone, before the hosts join them below
    // A worker's commands run under its tool host, not its pane.
    let runners = runner_pids(&ps_text);
    let is_host = |pid: u32| runners.contains(&pid);
    panes.extend(crate::tool_host::host_pids(&crate::config::amux_home(), is_host));

    // First pass: build parent map and collect RSS per pid
    let mut parents: HashMap<u32, u32> = HashMap::new();
    let mut pid_rss: HashMap<u32, u64> = HashMap::new();

    for line in ps_text.lines() {
        let mut it = line.split_whitespace();
        let pid: u32 = match it.next().and_then(|s| s.parse().ok()) {
            Some(v) => v,
            None => continue,
        };
        let ppid: u32 = match it.next().and_then(|s| s.parse().ok()) {
            Some(v) => v,
            None => continue,
        };
        let rss_kb: u64 = match it.next().and_then(|s| s.parse().ok()) {
            Some(v) => v,
            None => continue,
        };
        parents.insert(pid, ppid);
        pid_rss.insert(pid, rss_kb);
    }

    // Record which Claude config folder each worker's provider runs under (read
    // once per process tree), so transcript readers follow a wrapper's
    // CLAUDE_CONFIG_DIR.
    for (worker, tree) in provider_trees(&parents, &panes) {
        crate::api::claude_config::observe_tree(&worker, &tree);
    }

    // Map pids to workers and aggregate
    let mut by_worker: HashMap<String, WorkerSnapshot> = HashMap::new();
    for (&pid, &rss) in &pid_rss {
        let w = if let Some(w) = panes.get(&pid) {
            w.clone()
        } else if let Some(w) = find_owner(
            parents.get(&pid).copied().unwrap_or(0),
            &panes,
            &parents,
        ) {
            w.clone()
        } else {
            continue;
        };

        let snap = by_worker.entry(w.clone()).or_insert_with(|| WorkerSnapshot {
            session: w,
            ..Default::default()
        });
        snap.rss_kb += rss;
        snap.n_procs += 1;
    }

    // Second ps call for instantaneous CPU%
    if let Some(cpu_out) = std::process::Command::new("ps")
        .args(["-axo", "pid=,pcpu="])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    {
        for line in cpu_out.lines() {
            let mut it = line.split_whitespace();
            let pid: u32 = match it.next().and_then(|s| s.parse().ok()) {
                Some(v) => v,
                None => continue,
            };
            let cpu: f64 = match it.next().and_then(|s| s.parse().ok()) {
                Some(v) => v,
                None => continue,
            };
            if cpu < 0.01 {
                continue;
            }

            let w = if let Some(w) = panes.get(&pid) {
                w.clone()
            } else if let Some(w) = find_owner(
                parents.get(&pid).copied().unwrap_or(0),
                &panes,
                &parents,
            ) {
                w.clone()
            } else {
                continue;
            };

            if let Some(snap) = by_worker.get_mut(&w) {
                snap.cpu_pct += cpu;
            }
        }
    }

    by_worker.into_values().collect()
}

/// Store one tick's samples and prune past retention. `write_async` already
/// runs this inside the writer's BEGIN IMMEDIATE, so it must not open its own
/// transaction: the first version did, and every batch failed with "cannot
/// start a transaction within a transaction", leaving the table empty.
fn insert_samples(
    conn: &rusqlite::Connection,
    snapshots: &[WorkerSnapshot],
    retain: u64,
) -> rusqlite::Result<WriteOutcome> {
    for s in snapshots {
        conn.execute(
            "INSERT INTO worker_resource_samples \
             (session, rss_kb, cpu_pct, n_procs, n_threads) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                s.session,
                s.rss_kb as i64,
                s.cpu_pct,
                s.n_procs,
                s.n_threads
            ],
        )?;
    }
    conn.execute(
        "DELETE FROM worker_resource_samples WHERE ts < datetime('now', ?1)",
        [format!("-{retain} days")],
    )?;
    Ok(WriteOutcome {
        applied: true,
        events: vec![],
    })
}

async fn tick(state: AppState) {
    let snapshots = tokio::task::spawn_blocking(|| {
        let snapshots = sample_workers();
        note_unreached(&snapshots);
        snapshots
    })
    .await
    .unwrap_or_default();

    if snapshots.is_empty() {
        return;
    }
    *last_tick().lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), snapshots.clone()));

    let (st, names) = (state.clone(), snapshots.iter().map(|s| s.session.clone()).collect::<Vec<_>>());
    if let Err(error) = tokio::task::spawn_blocking(move || super::turn_pace::refresh(&st, &names)).await {
        tracing::warn!(job = JOB, %error, verdict = "turn_pace_refresh_failed", "the last turn pace stays in force");
    }

    let max_rss = global_max_rss_mb();
    for s in &snapshots {
        let rss_mb = s.rss_kb / 1024;
        if max_rss > 0 && rss_mb > max_rss {
            tracing::warn!(
                target: "amux::worker_resources",
                verdict = "worker_rss_over_limit",
                worker = %s.session,
                rss_mb = rss_mb,
                limit_mb = max_rss,
                measured = true,
                n_considered = snapshots.len(),
                "worker {} RSS {} MB exceeds cap {} MB",
                s.session, rss_mb, max_rss
            );
        }
    }

    let n = snapshots.len();
    let retain = retain_days();
    let outcome = state
        .store
        .write_async(move |conn| insert_samples(conn, &snapshots, retain))
        .await;

    if let Err(e) = outcome {
        tracing::warn!(job = JOB, %e, "worker-resources sample batch was not stored");
    } else {
        tracing::debug!(job = JOB, workers = n, "sampled worker resources");
    }
}

pub fn spawn(state: AppState) -> super::PeriodicTask {
    super::spawn_periodic(JOB, tick_secs(), move || {
        let st = state.clone();
        async move { tick(st).await }
    })
}

/// The last tick's sample and when it was taken.
type LastTick = std::sync::Mutex<Option<(std::time::Instant, Vec<WorkerSnapshot>)>>;

fn last_tick() -> &'static LastTick {
    static L: LastTick = LastTick::new(None);
    &L
}

/// The tick's sample when it is current, else a new one, which starts two `ps`
/// and a tmux and made each open of the page wait about a second.
pub fn latest() -> Vec<WorkerSnapshot> {
    let held = last_tick().lock().unwrap_or_else(|e| e.into_inner()).clone();
    match held {
        Some((at, s)) if at.elapsed().as_secs() <= tick_secs() + 15 => s,
        _ => sample_workers(),
    }
}

/// The concurrent-worker cap, for board_drive and the API.
pub fn max_concurrent() -> u64 {
    max_concurrent_active()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_host_is_known_by_its_command_with_or_without_a_path() {
        let ps = "  300     1  1024   0:01.00     01:00  0 amux-tool-runner\n  301   300  1024   0:01.00     01:00  5 /usr/bin/rustc\n\
                    302     1  1024   0:01.00     01:00  0 /Users/a b/.amux/bin/amux-tool-runner\n  303     1  1   0:01.00     01:00  0 /x/amux-server-rs\n";
        assert_eq!(runner_pids(ps), vec![300, 302]);
    }

    /// The three shapes seen on a real host on 2026-12-25.
    #[test]
    fn a_priority_reaches_a_worker_only_when_its_commands_run_in_its_host() {
        let panes: HashMap<u32, String> = [(10, "old"), (20, "new"), (30, "idle"), (40, "wrapped")].map(|(p, w)| (p, w.to_string())).into();
        let snap = "source /Users/a/.claude/shell-snapshots/snapshot-bash-x.sh 2>/dev/null || true && eval 'sleep 9'";
        let runner = "/Users/a/.amux/bin/amux-tool-runner";
        let ps = format!("   11    10 claude --resume x\n   12    11 /bin/bash -c {snap}\n   13    12 sleep 9\n\
                          21    20 claude\n   22    21 {runner} tool-run {snap}\n\
                          31    30 claude\n   32    31 caffeinate -i\n\
                          41    40 claude\n   42    41 /bin/bash -c {snap}\n   43    42 {runner} tool-run --exec /bin/bash x.sh\n\
                          50     1 {runner} tool-host new /Users/a/.amux\n   51    50 /bin/bash -c {snap}\n");
        let first = reach_of(&ps, &panes, &HashMap::new());
        let of = |m: &HashMap<String, Reach>, w: &str| m[w].in_host;
        assert_eq!(of(&first, "old"), Some(false), "a command run directly");
        assert_eq!(of(&first, "new"), Some(true));
        assert_eq!(of(&first, "idle"), None, "no command seen is not an answer");
        assert_eq!(of(&first, "wrapped"), Some(false), "one build moved into the host does not cover the rest");
        let named = reach_of(&format!("11 10 claude\n12 11 /bin/bash -c {snap}; {runner} tool-run x\n"), &panes, &first);
        assert_eq!(of(&named, "old"), Some(false), "a shell that only names the runner is still a shell");
        let starting = reach_of(&format!("11 10 claude\n12 11 /bin/sh /Users/a/.amux/bin/amux-tool-shell {snap}\n"), &panes, &HashMap::new());
        assert_eq!(of(&starting, "old"), None, "the wrapper about to enter the host is not a direct command");
        // Between commands the answer stands; a restarted agent starts over.
        let quiet = reach_of("11 10 claude\n 99 20 claude\n", &panes, &first);
        assert_eq!((of(&quiet, "old"), of(&quiet, "new")), (Some(false), None));
        assert!(!quiet.contains_key("idle"), "a worker that is gone is forgotten");
    }

    #[test]
    fn a_high_worker_not_reached_is_named_once_until_that_changes() {
        let mut told = std::collections::HashSet::new();
        let mut say = |high, reached| newly_unreached(&[("w".to_string(), high, reached)], &mut told).len();
        assert_eq!([say(true, Some(false)), say(true, Some(false)), say(true, None), say(true, Some(false))], [1, 0, 0, 0]);
        assert_eq!([say(true, Some(true)), say(true, Some(false))], [0, 1], "reached, then not again");
        assert_eq!([say(false, Some(false)), say(true, Some(false))], [0, 1], "lowered, then raised again");
        assert_eq!(say(false, Some(false)), 0, "a normal worker is not named");
    }

    #[test]
    fn a_process_is_named_and_charged_to_the_worker_above_it() {
        let ps = "  200     1  10 0:01.00 01:00 0 -zsh\n  201   200  10 0:01.00 01:00 0 /opt/my tools/node\n  400     1  10 0:01.00 01:00 0 /sbin/launchd\n";
        let o = owners_in(ps, &HashMap::from([(200, "shop".to_string())]));
        assert_eq!(o[&201], ("node".into(), "shop".into()));
        assert_eq!(o[&400], ("launchd".into(), String::new()));
    }

    #[test]
    fn find_owner_walks_parent_chain() {
        let mut panes = HashMap::new();
        panes.insert(200u32, "test-worker".to_string());
        let mut parents = HashMap::new();
        parents.insert(300u32, 201u32);
        parents.insert(201u32, 200u32);
        parents.insert(200u32, 100u32);
        assert_eq!(
            find_owner(300, &panes, &parents).map(String::as_str),
            Some("test-worker")
        );
        assert_eq!(find_owner(400, &panes, &parents), None);
    }

    #[test]
    fn a_provider_under_the_launch_shell_is_in_its_workers_tree() {
        // tv-player on a real host, 2026-11-17: pane zsh 32837 runs
        // `/bin/sh -c "cd … && … claude …"` (35143), and Claude is 35144.
        let mut panes = HashMap::new();
        panes.insert(32837u32, "tv-player".to_string());
        let mut parents = HashMap::new();
        parents.insert(35143u32, 32837u32);
        parents.insert(35144u32, 35143u32);
        parents.insert(35200u32, 35144u32); // an MCP server under Claude: too deep
        parents.insert(99u32, 1u32); // not in any pane
        assert_eq!(provider_trees(&parents, &panes), vec![("tv-player".to_string(), vec![35143, 35144])]);
    }

    #[test]
    fn max_concurrent_defaults_to_zero() {
        // A temp home clears every key the machine's server.env could have
        // leaked into this process (AF-1007: this Mac sets it to 60).
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        assert_eq!(max_concurrent_active(), 0);
    }

    #[tokio::test]
    async fn a_tick_batch_is_stored_through_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("wr.db")).unwrap();
        let snaps = vec![WorkerSnapshot {
            session: "w1".into(),
            rss_kb: 2048,
            cpu_pct: 1.5,
            n_procs: 3,
            n_threads: 9,
        }];
        store
            .write_async(move |conn| insert_samples(conn, &snaps, 7))
            .await
            .expect("the batch must commit inside the writer's transaction");
        let n: i64 = store
            .read()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM worker_resource_samples WHERE session='w1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }
}
