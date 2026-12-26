//! Finished work that nobody is landing is taken up again (owner, 2026-12-26, MSG-168123:
//! "driven to completion = through the full pipeline (release)").
//!
//! `docs/design/set-and-forget-landing.md` left one hole open (section D): a worker that
//! committed and never ran `amux land`, or whose land ended without an answer, reads
//! finished. On 2026-12-25 `re-doing-z4uk` had 22 commits of the owner's tab cleanup and said
//! it would resubmit them after two background jobs. The Mac restarted, both jobs were gone,
//! and it sat idle outside every queue. That day 48 lanes held commits that were not on main.
//!
//! The question is asked of git, never of what a worker said: which commits at the tip of any
//! checkout carry a worker's `Amux-Session` and are not on origin/main, by name or by subject
//! (a land replays a commit under a new sha). For each such worker the pass reads its queue
//! (a live land), its last land's last words, its uncommitted files and whether it is at
//! work. Idle, nothing landing, and not told about this tip yet: it is told once what is
//! left and what stopped it, and `amux unreleased` shows it the same at any time. It lands its own work: this
//! job starts no land, edits no checkout, and approves nothing.
//!
//! Told twice for the same tip and still idle, it is left alone: then the blocker and the
//! next action stand in Pipelines (`run/unreleased.json`, read by `pipelines_trail`) until
//! the work is live or its requests are closed (`amux requests close`).
//!
//! `AMUX_RELEASE_KEEPER_EVERY_S=0` turns the pass off, `AMUX_AUTO_RESUME=0` (worker, group or
//! global) turns off only the message.

use super::registry::ids;
use super::{spawn_periodic, PeriodicTask};
use crate::api::session_verbs as sv;
use crate::api::AppState;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const JOB: &str = ids::RELEASE_KEEPER;
/// Work older than this is history, not something under way.
const SINCE_DAYS: u32 = 7;
/// A worker may commit for a while before it lands; it is asked half this long after it came to rest.
const SETTLED_S: i64 = 20 * 60;
/// Between the two times one tip is told.
const AGAIN_S: i64 = 3 * 3600;
const TELL_MAX: u32 = 2;
/// Workers told in one pass, so the first pass after a long gap does not start them all.
const PER_PASS: usize = 3;
const GIT_BUDGET: Duration = Duration::from_secs(60);

/// One commit of a worker's that is not on main.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Unlanded {
    pub sha: String,
    pub at: i64,
    pub subject: String,
    pub worker: String,
    /// `MSG-` ids it cites.
    pub requests: Vec<String>,
}

/// What one worker still has to release.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Unreleased {
    pub worker: String,
    pub repo: String,
    pub checkout: Option<String>,
    pub commits: Vec<Unlanded>,
    /// Tracked files changed and not committed in that checkout. None: not read.
    pub uncommitted: Option<usize>,
    pub landing: bool,
    pub blocker: String,
    pub next: String,
    #[serde(default)]
    pub told: u32,
    #[serde(default)]
    pub told_at: i64,
}

impl Unreleased {
    fn tip(&self) -> &str {
        self.commits.first().map_or("", |c| c.sha.as_str())
    }
    pub(crate) fn requests(&self) -> BTreeSet<&str> {
        self.commits.iter().flat_map(|c| c.requests.iter().map(String::as_str)).collect()
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Record {
    pub measured_at: i64,
    pub measured: bool,
    pub n_considered: usize,
    pub workers: Vec<Unreleased>,
}

fn record_path(home: &Path) -> PathBuf {
    home.join("run").join("unreleased.json")
}

/// The last pass, for Pipelines. Default (`measured: false`) when there is none.
pub(crate) fn read(home: &Path) -> Record {
    std::fs::read(record_path(home)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn write(home: &Path, r: &Record) {
    let (path, body) = (record_path(home), serde_json::to_vec_pretty(r).unwrap_or_default());
    let tmp = path.with_extension("tmp");
    if let Err(error) = std::fs::create_dir_all(home.join("run")).and_then(|()| std::fs::write(&tmp, body)).and_then(|()| std::fs::rename(&tmp, &path)) {
        tracing::warn!(%error, measured = true, n_considered = r.workers.len(), verdict = "unreleased_not_saved", "what is not released could not be written down");
    }
}

fn settled_s() -> i64 {
    crate::config::env_i64("AMUX_RELEASE_KEEPER_SETTLE_S", SETTLED_S)
}

async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let run = tokio::process::Command::new("git").arg("-C").arg(dir).args(args).env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    let out = tokio::time::timeout(GIT_BUDGET, run).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `git worktree list --porcelain` as (path, head).
pub(crate) fn heads(porcelain: &str) -> Vec<(PathBuf, String)> {
    porcelain.split("\n\n").filter_map(|b| {
        let get = |k: &str| b.lines().find_map(|l| l.strip_prefix(k));
        Some((PathBuf::from(get("worktree ")?), get("HEAD ")?.to_string()))
    }).collect()
}

const FORMAT: &str = "--format=%H%x1f%ct%x1f%s%x1f%(trailers:key=Amux-Session,valueonly,separator=%x2c)%x1f%(trailers:key=Amux-Request,valueonly,separator=%x2c)";

/// Commits by worker, newest first, without those whose subject is on main already.
pub(crate) fn by_worker(log: &str, on_main: &HashSet<&str>) -> BTreeMap<String, Vec<Unlanded>> {
    let mut out: BTreeMap<String, Vec<Unlanded>> = BTreeMap::new();
    for l in log.lines() {
        let f: Vec<&str> = l.split('\x1f').collect();
        let [sha, at, subject, worker, requests] = f[..] else { continue };
        let worker = worker.split(',').next().unwrap_or("").trim();
        if worker.is_empty() || on_main.contains(subject) {
            continue;
        }
        let requests = requests.split([',', ' ']).map(str::trim).filter(|r| r.starts_with("MSG-")).map(String::from).collect();
        out.entry(worker.into()).or_default().push(Unlanded { sha: sha.into(), at: at.parse().unwrap_or(0), subject: subject.into(), worker: worker.into(), requests });
    }
    for v in out.values_mut() {
        v.sort_by_key(|c| std::cmp::Reverse(c.at));
    }
    out
}

/// The last thing a worker's land said, when it is about this work: (when, words).
fn last_land(logs: &Path, worker: &str) -> Option<(i64, String)> {
    // `<UTC time>-<worker>-detached.log`; the time has no dash, so the name is exact.
    let tail = format!("-{worker}-detached.log");
    let name = std::fs::read_dir(logs).ok()?.flatten().filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.strip_suffix(&tail).is_some_and(|t| !t.contains('-'))).max()?;
    let path = logs.join(name);
    let at = std::fs::metadata(&path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    let text = crate::api::pipelines_trail::tail(&path, 64 << 10).ok()?;
    let said = text.lines().rev().find_map(|l| l.strip_prefix("amux land:")).unwrap_or("").trim();
    Some((at, said.chars().take(300).collect()))
}

/// Is a land of this worker's under way? A record in `land-pending` names it on line 8 and
/// its process at the end of the ticket on line 4.
fn landing(home: &Path, worker: &str) -> bool {
    crate::api::work::landing_count(home, worker) > 0
        || std::fs::read_dir(home.join("land-pending")).into_iter().flatten().flatten().any(|e| {
            let text = std::fs::read_to_string(e.path()).unwrap_or_default();
            let l: Vec<&str> = text.lines().map(str::trim).collect();
            l.get(7) == Some(&worker) && l[3].rsplit('-').next().and_then(|p| p.parse::<i32>().ok()).is_some_and(super::shell_detached::pid_alive)
        })
}

/// What stopped it, and what comes next, in words for a person and for the worker.
pub(crate) fn blocker(newest_commit: i64, land: Option<&(i64, String)>, landing: bool) -> (String, String) {
    if landing {
        return ("nothing: it is being landed".into(), "wait for the land".into());
    }
    match land {
        Some((at, said)) if *at >= newest_commit && !said.is_empty() =>
            (format!("its last land stopped: {said}"), "fix what stopped the land, then land it again".into()),
        Some((at, _)) if *at >= newest_commit =>
            ("its last land ended without saying why".into(), "check whether it landed, then land it again".into()),
        _ => ("it is committed and was never sent to land".into(), "bring it up to main, check it and land it".into()),
    }
}

pub(crate) fn words(u: &Unreleased) -> String {
    let asked: Vec<&str> = u.requests().into_iter().collect();
    let of = if asked.is_empty() { String::new() } else { format!(" for {}", asked.join(", ")) };
    let list: Vec<String> = u.commits.iter().take(12).map(|c| format!("- {} {}", &c.sha[..c.sha.len().min(9)], c.subject)).collect();
    let more = u.commits.len().saturating_sub(12);
    let more = if more > 0 { format!("\n- and {more} more") } else { String::new() };
    let place = u.checkout.as_deref().map(|c| format!("\n\nCheckout: {c}")).unwrap_or_default();
    let dirty = match u.uncommitted {
        Some(n) if n > 0 => format!(" It also has {n} changed file(s) that are not committed: they may be the rest of this work."),
        _ => String::new(),
    };
    let n = u.commits.len();
    // Facts and a tool, not a procedure (owner, 2026-12-26: "give more tooling to the agents
    // rather than create rails"): how to go on is the worker's to decide.
    format!(
        "[amux] Your work{of} is not released: {n} commit(s) are not on main and nothing is landing them. What stopped it: {}.\n\n{}{more}{place}{dirty}\n\n\
         Background jobs you were waiting for have ended. `amux unreleased` shows this again with what is current. Go on from this work rather than starting it over; \
         sent again unchanged, it stops at the same place. If it is not wanted any more: `amux requests close MSG-<id> \"<why>\"`.",
        u.blocker, list.join("\n")
    )
}

/// Is this worker due to be told about this tip?
pub(crate) fn due(u: &Unreleased, now: i64, settled: i64) -> bool {
    let newest = u.commits.first().map_or(i64::MAX, |c| c.at);
    !u.landing && now - newest >= settled && u.told < TELL_MAX && (u.told == 0 || now - u.told_at >= AGAIN_S)
}

/// Requests closed by hand. None when the ledger is there and cannot be read.
fn closed(home: &Path) -> HashSet<String> {
    let v: serde_json::Value = std::fs::read(home.join("requests-closed.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    v.as_object().map(|m| m.keys().map(|k| if k.starts_with("MSG-") { k.clone() } else { format!("MSG-{k}") }).collect()).unwrap_or_default()
}

/// Every repository a worker of this server works in, once each.
async fn repos(home: &Path) -> Vec<PathBuf> {
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for e in std::fs::read_dir(home.join("sessions")).into_iter().flatten().flatten() {
        let file = e.file_name().to_string_lossy().into_owned();
        if let Some(name) = file.strip_suffix(".env") {
            dirs.extend(sv::parse_env(name).get("CC_DIR").filter(|d| !d.is_empty()).map(PathBuf::from));
        }
    }
    // A scratch terminal keeps its checkouts inside its own folder.
    for e in std::fs::read_dir(home.join("work")).into_iter().flatten().flatten() {
        dirs.extend(std::fs::read_dir(e.path()).into_iter().flatten().flatten().map(|c| c.path()).filter(|c| c.join(".git").exists()));
    }
    let mut out: BTreeSet<PathBuf> = BTreeSet::new();
    for d in dirs {
        // A linked worktree's `.git` is a file naming the repository; no process is needed.
        let Some(top) = d.ancestors().find(|a| a.join(".git").exists()) else { continue };
        let dot = top.join(".git");
        if dot.is_dir() {
            out.insert(top.to_path_buf());
        } else if let Some(at) = std::fs::read_to_string(&dot).ok().and_then(|t| t.strip_prefix("gitdir:").map(|p| p.trim().to_string())) {
            out.extend(at.split_once("/.git/worktrees/").map(|(r, _)| PathBuf::from(r)));
        }
    }
    out.into_iter().filter(|r| r.is_dir()).collect()
}

/// Everything in one repository that a worker committed and main does not have.
async fn survey(home: &Path, repo: &Path) -> Option<Vec<Unreleased>> {
    let trees = heads(&git(repo, &["worktree", "list", "--porcelain"]).await?);
    let main = git(repo, &["log", "origin/main", "--since=30.days", "--format=%s"]).await?;
    let on_main: HashSet<&str> = main.lines().collect();
    let since = format!("--since={SINCE_DAYS}.days");
    let tips: BTreeSet<&str> = trees.iter().map(|t| t.1.as_str()).filter(|h| !h.bytes().all(|b| b == b'0')).collect();
    let mut args = vec!["log", since.as_str(), "--no-merges", FORMAT];
    args.extend(tips);
    args.extend(["--not", "origin/main"]);
    let log = git(repo, &args).await?;
    let mut out = Vec::new();
    for (worker, commits) in by_worker(&log, &on_main) {
        let checkout = commits.iter().find_map(|c| trees.iter().find(|t| t.1 == c.sha)).map(|t| t.0.clone());
        let uncommitted = match &checkout {
            Some(c) => git(c, &["status", "--porcelain", "--untracked-files=no"]).await.map(|s| s.lines().count()),
            None => None,
        };
        let landing = landing(home, &worker);
        let land = last_land(&home.join("logs").join("land"), &worker);
        let (blocker, next) = blocker(commits[0].at, land.as_ref(), landing);
        out.push(Unreleased { worker, repo: repo.to_string_lossy().into_owned(), checkout: checkout.map(|c| c.to_string_lossy().into_owned()),
            commits, uncommitted, landing, blocker, next, told: 0, told_at: 0 });
    }
    Some(out)
}

/// At rest: its CLI is up at a prompt with nothing behind it, or not up at all.
async fn at_rest(state: &AppState, name: &str, now: f64) -> bool {
    let lane = name.to_string();
    let last = state.store.read_async(move |c| Ok(crate::api::request_keeper::last_report(c, &lane))).await.ok().flatten();
    if last.is_some_and(|(active, at)| active || now - at < settled_s() as f64 / 2.0) {
        return false;
    }
    match sv::running_measured(name).await {
        None => false,
        Some(false) => true,
        Some(true) => sv::boundary_signals(state, Some(name)).await.is_some_and(|s| {
            let (status, why) = s.derive_status_explain(name, true);
            status == "idle" && !super::board_drive::explain_has_background_work(&why)
        }),
    }
}

/// One pass. Returns the workers it told.
pub(crate) async fn pass(state: &AppState, home: &Path) -> Vec<String> {
    let started = std::time::Instant::now();
    let repos = repos(home).await;
    let (mut found, mut read_ok) = (Vec::new(), 0);
    for r in &repos {
        match survey(home, r).await {
            Some(v) => { read_ok += 1; found.extend(v); }
            // No origin/main is a repository nothing is released from.
            None => tracing::debug!(repo = %r.display(), measured = false, n_considered = 0, verdict = "unreleased_repo_unread", "this repository could not be read, or has no origin/main"),
        }
    }
    if !repos.is_empty() && read_ok == 0 {
        tracing::warn!(repos = repos.len(), measured = false, n_considered = 0, verdict = "unreleased_unmeasured", "no repository could be read, so nothing is known about unreleased work");
        return Vec::new();
    }
    let (before, closed) = (read(home), closed(home));
    let told: HashMap<(String, String), (u32, i64)> = before.workers.iter().map(|u| ((u.worker.clone(), u.tip().to_string()), (u.told, u.told_at))).collect();
    // Cancelled by hand: every request the work names is closed.
    found.retain(|u| { let r = u.requests(); r.is_empty() || !r.iter().all(|m| closed.contains(*m)) });
    let now = crate::config::now_f64();
    let mut said = Vec::new();
    for u in &mut found {
        (u.told, u.told_at) = told.get(&(u.worker.clone(), u.tip().to_string())).copied().unwrap_or_default();
        if u.told >= TELL_MAX && !u.landing {
            u.next = format!("told {} times and it did not go on: open {} and decide", u.told, u.worker);
        }
        if said.len() >= PER_PASS || !due(u, now as i64, settled_s()) || !sv::has_config(&u.worker) || !sv::auto_resume_enabled(&u.worker) || !at_rest(state, &u.worker, now).await {
            continue;
        }
        let newest = u.commits[0].at as f64;
        if crate::api::request_keeper::go_on(state, &u.worker, &format!("land:{}:{}", &u.tip()[..u.tip().len().min(12)], u.told + 1), &words(u), newest).await {
            u.told += 1;
            u.told_at = now as i64;
            said.push(u.worker.clone());
        }
    }
    let landing = found.iter().filter(|u| u.landing).count();
    tracing::info!(workers = found.len(), landing, told = ?said, repos = repos.len(), unread = repos.len() - read_ok, took_ms = started.elapsed().as_millis() as u64,
        measured = true, n_considered = found.iter().map(|u| u.commits.len()).sum::<usize>(), verdict = "unreleased_pass", "looked for commits that are not on main and not being landed");
    write(home, &Record { measured_at: now as i64, measured: true, n_considered: found.len(), workers: found });
    said
}

pub fn spawn(app: AppState) -> PeriodicTask {
    let every = crate::config::env_i64("AMUX_RELEASE_KEEPER_EVERY_S", 600);
    spawn_periodic(JOB, every.max(5) as u64, move || {
        let app = app.clone();
        async move {
            // The first minutes after a start belong to workers coming back by themselves.
            if every > 0 && app.started.elapsed() >= Duration::from_secs(settled_s().clamp(0, 300) as u64) {
                pass(&app, &crate::config::amux_home()).await;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(at: i64) -> Unlanded {
        Unlanded { sha: "56152f90bdd5".into(), at, subject: "feat(tabs): one Host tab".into(), worker: "w".into(), requests: vec!["MSG-165329".into()] }
    }

    #[test]
    fn commits_are_told_apart_by_who_made_them_and_what_is_on_main() {
        let log = "aaa\x1f10\x1ffeat: a\x1fre-doing\x1fMSG-1, MSG-2\nbbb\x1f20\x1ffeat: b\x1fre-doing\x1f\nccc\x1f30\x1ffeat: landed\x1fre-doing\x1fMSG-3\nddd\x1f5\x1ffeat: hand\x1f\x1f\n";
        let got = by_worker(log, &HashSet::from(["feat: landed"]));
        assert_eq!(got.len(), 1, "a commit with no worker is nobody's");
        assert_eq!(got["re-doing"].iter().map(|c| c.sha.as_str()).collect::<Vec<_>>(), ["bbb", "aaa"], "newest first, without what landed under another sha");
        assert_eq!(got["re-doing"][1].requests, ["MSG-1", "MSG-2"]);
    }

    #[test]
    fn what_stopped_it_is_said_from_the_land_and_never_from_an_older_one() {
        let land = (100, "push failed: the e2e shard timed out".to_string());
        assert!(blocker(90, Some(&land), false).0.contains("timed out"));
        assert!(blocker(200, Some(&land), false).0.contains("never sent to land"), "the land was of something older");
        assert!(blocker(90, Some(&(100, String::new())), false).0.contains("without saying why"));
        assert!(blocker(90, Some(&land), true).0.contains("being landed"));
    }

    #[test]
    fn one_tip_is_told_twice_and_a_new_one_again() {
        let now = 1_000_000;
        let mut u = Unreleased { commits: vec![commit(now - SETTLED_S)], ..Default::default() };
        assert!(due(&u, now, SETTLED_S));
        assert!(!due(&Unreleased { landing: true, ..u.clone() }, now, SETTLED_S), "it is being landed");
        assert!(!due(&Unreleased { commits: vec![commit(now - 60)], ..u.clone() }, now, SETTLED_S), "it just committed");
        (u.told, u.told_at) = (1, now - 60);
        assert!(!due(&u, now, SETTLED_S), "told a minute ago");
        u.told_at = now - AGAIN_S;
        assert!(due(&u, now, SETTLED_S));
        u.told = TELL_MAX;
        assert!(!due(&u, now, SETTLED_S), "a third message would be a blind retry");
    }

    #[test]
    fn the_worker_reads_what_is_left_what_stopped_it_and_what_not_to_do() {
        let u = Unreleased { commits: vec![commit(1)], uncommitted: Some(3), checkout: Some("/w/wt".into()), blocker: "its last land stopped: x".into(), ..Default::default() };
        let w = words(&u);
        for part in ["MSG-165329", "56152f90b feat(tabs): one Host tab", "3 changed file(s)", "/w/wt", "stopped: x", "amux unreleased", "rather than starting it over"] {
            assert!(w.contains(part), "{part}: {w}");
        }
    }

    #[test]
    fn a_worktree_list_is_read() {
        let l = "worktree /r\nHEAD aaa\nbranch refs/heads/main\n\nworktree /r/.worktrees/x\nHEAD bbb\ndetached\n\n";
        assert_eq!(heads(l), [(PathBuf::from("/r"), "aaa".into()), (PathBuf::from("/r/.worktrees/x"), "bbb".to_string())]);
    }
}
