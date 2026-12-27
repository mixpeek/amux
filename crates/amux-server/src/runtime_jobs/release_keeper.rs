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
//! THE UNIT IS THE CHECKOUT (2026-12-26). The first version kept one row a worker, and that day
//! one worker held 301 such commits in dozens of checkouts: one live land hid all of them, and
//! each new commit started the count again. Now each checkout has its own tip, land, blocker and
//! count. A worker at rest is told its newest few, and the next few once those are settled.
//! Work whose every request the same worker landed later under other names is shown as
//! probably landed and nobody is told. `amux unreleased drop <sha> "<why>"` settles work that
//! is not wanted, whether or not it names a request.
//!
//! Told twice for the same tip and still idle, it is left alone: then the blocker and the
//! next action stand in Pipelines (`run/unreleased.json`, read by `pipelines_trail`) until
//! the work is live or its requests are closed (`amux requests close`).
//!
//! SCRATCH TERMINALS END WHEN THEIR WORK IS PROVEN DONE (owner, 2026-12-26: "scratch workers
//! continue to completion/release and if theyre verified done they shiould complete"). Being
//! idle proves nothing, so an idle limit stays opt-in (owner, 2026-12-24). What proves it is
//! the request ledger: every request live, answered or closed, nothing unlanded, queued or
//! being landed, no question to the person and no step it said was next. Then it is shut
//! down as always (its conversation stays, a message wakes it), with the evidence kept in
//! its record. It stays up for an hour after its last turn ended, for a follow-up (owner,
//! 2026-12-26; `AMUX_WORK_DONE_MINUTES`). One at rest with a request still open is told which, twice at most.
//! `AMUX_WORK_COMPLETE=0` (worker, group or global) keeps finished ones open.
//!
//! `AMUX_RELEASE_KEEPER_EVERY_S=0` turns the pass off, `AMUX_AUTO_RESUME=0` (worker, group or
//! global) turns off only the message.

use super::registry::ids;
use super::{spawn_periodic, PeriodicTask};
use crate::api::session_verbs as sv;
use crate::api::sessions_legacy::WORK_REPO_KEY;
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
/// Off with 0: a scratch terminal whose work is proven done stays open.
pub(crate) const COMPLETE_KEY: &str = "AMUX_WORK_COMPLETE";
/// Minutes a finished one stays up after its last turn ended.
pub(crate) const DONE_MINUTES_KEY: &str = "AMUX_WORK_DONE_MINUTES";
const DONE_MINUTES: f64 = 60.0;
/// Checkouts named in one message.
const PER_MESSAGE: usize = 5;
/// Nobody waits for this pass. On 2026-12-26 a busy disk made `git worktree list` take 37 s.
const GIT_BUDGET: Duration = Duration::from_secs(240);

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
    /// The commit on main that probably carries this work under another name.
    #[serde(default)]
    pub landed_as: Option<String>,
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

impl Record {
    /// Requests whose work was left behind: what stopped it, and what comes next.
    pub(crate) fn held(&self, wants: impl Fn(&str) -> bool) -> HashMap<String, (String, String)> {
        let mut held = HashMap::new();
        for u in self.workers.iter().filter(|u| !u.landing && u.landed_as.is_none() && wants(&u.worker)) {
            for m in u.requests() {
                held.insert(m.to_string(), (format!("{} commit(s) by {} are not on main: {}", u.commits.len(), u.worker, u.blocker), u.next.clone()));
            }
        }
        held
    }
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

const FORMAT: &str = "--format=%H%x1f%P%x1f%ct%x1f%s%x1f%(trailers:key=Amux-Session,valueonly,separator=%x2c)%x1f%(trailers:key=Amux-Request,valueonly,separator=%x2c)";

/// One line of [`FORMAT`]: its parents and the commit.
fn commit_line(l: &str) -> Option<(Vec<&str>, Unlanded)> {
    let f: Vec<&str> = l.split('\x1f').collect();
    let [sha, parents, at, subject, worker, requests] = f[..] else { return None };
    let requests = requests.split([',', ' ']).map(str::trim).filter(|r| r.starts_with("MSG-")).map(String::from).collect();
    Some((parents.split_whitespace().collect(), Unlanded { sha: sha.into(), at: at.parse().unwrap_or(0), subject: subject.into(),
        worker: worker.split(',').next().unwrap_or("").trim().into(), requests }))
}

/// Unlanded commits by the checkout they stand in and who made them, newest first. A commit
/// under several tips counts once, for the newest of them.
pub(crate) fn by_checkout(log: &str, trees: &[(PathBuf, String)], on_main: &HashSet<&str>) -> Vec<(PathBuf, Vec<Unlanded>)> {
    let all: HashMap<String, (Vec<&str>, Unlanded)> = log.lines().filter_map(commit_line).map(|c| (c.1.sha.clone(), c)).collect();
    let mut heads: Vec<&(PathBuf, String)> = trees.iter().filter(|t| all.contains_key(&t.1)).collect();
    // The land gate checks a copy of a worker's commit in a checkout of its own.
    let copy = |p: &Path| p.components().any(|c| c.as_os_str() == "land-gate");
    heads.sort_by_key(|(path, head)| (copy(path), std::cmp::Reverse(all[head].1.at), path.clone()));
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for (path, head) in heads {
        let mut by: BTreeMap<&str, Vec<Unlanded>> = BTreeMap::new();
        let mut next = vec![head.as_str()];
        while let Some(sha) = next.pop() {
            let Some((parents, c)) = all.get(sha) else { continue };
            if !seen.insert(&c.sha) {
                continue;
            }
            next.extend(parents.iter().copied());
            if parents.len() < 2 && !c.worker.is_empty() && !on_main.contains(c.subject.as_str()) {
                by.entry(&c.worker).or_default().push(c.clone());
            }
        }
        for mut v in by.into_values() {
            v.sort_by_key(|c| std::cmp::Reverse(c.at));
            out.push((path.clone(), v));
        }
    }
    out
}

/// Did this worker land every request this work names, after making it? Then it probably went
/// out under other names (22 commits squashed into one, say). Returns the commit on main.
pub(crate) fn landed_as(work: &[Unlanded], main: &HashMap<(String, String), (i64, String)>) -> Option<String> {
    let newest = work.first()?;
    let requests: BTreeSet<&String> = work.iter().flat_map(|c| &c.requests).collect();
    let mut last = None;
    for r in requests {
        let (at, sha) = main.get(&(newest.worker.clone(), r.clone()))?;
        if *at < newest.at {
            return None;
        }
        last = Some(sha.clone());
    }
    last
}

/// The last thing a worker's land said, when it is about this work: (when, words).
/// With several checkouts under way, only a log that names a commit of this one is its own.
fn last_land(logs: &Path, worker: &str, of: Option<&[Unlanded]>) -> Option<(i64, String)> {
    // `<UTC time>-<worker>-detached.log`; the time has no dash, so the name is exact.
    let tail = format!("-{worker}-detached.log");
    let name = std::fs::read_dir(logs).ok()?.flatten().filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.strip_suffix(&tail).is_some_and(|t| !t.contains('-'))).max()?;
    let path = logs.join(name);
    let at = std::fs::metadata(&path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    let text = crate::api::pipelines_trail::tail(&path, 64 << 10).ok()?;
    if of.is_some_and(|cs| !cs.iter().any(|c| text.contains(&c.sha[..c.sha.len().min(9)]) || text.contains(&c.subject))) {
        return None;
    }
    let said = text.lines().rev().find_map(|l| l.strip_prefix("amux land:")).unwrap_or("").trim();
    Some((at, said.chars().take(300).collect()))
}

/// The checkouts this worker has a live land in. An empty path is one that does not say where:
/// `locks/detached` has the worker on line 1 and the checkout on line 3, `land-pending` the
/// checkout on line 1, its process at the end of the ticket on line 4 and the worker on line 8.
fn landing_in(home: &Path, worker: &str) -> HashSet<PathBuf> {
    let alive = |pid: Option<&str>| pid.and_then(|p| p.parse::<i32>().ok()).is_some_and(super::shell_detached::pid_alive);
    let files = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| {
        let text = std::fs::read_to_string(e.path()).unwrap_or_default();
        (e.file_name().to_string_lossy().into_owned(), text.lines().map(|l| l.trim().to_string()).collect::<Vec<_>>())
    });
    let detached = files(home.join("locks").join("detached")).filter(|(name, l)| l.first().is_some_and(|w| w == worker) && alive(Some(name.as_str())))
        .map(|(_, l)| l.get(2).cloned().unwrap_or_default());
    let queued = files(home.join("land-pending")).filter(|(_, l)| l.get(7).is_some_and(|w| w == worker) && alive(l[3].rsplit('-').next()))
        .map(|(_, l)| l[0].clone());
    detached.chain(queued).map(|d| real(Path::new(&d))).collect()
}

fn real(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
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

pub(crate) fn words(units: &[&Unreleased], more: usize) -> String {
    let asked: BTreeSet<&str> = units.iter().flat_map(|u| u.requests()).collect();
    let of = if asked.is_empty() { String::new() } else { format!(" for {}", asked.into_iter().collect::<Vec<_>>().join(", ")) };
    let one = |u: &&Unreleased| {
        let list: Vec<String> = u.commits.iter().take(12).map(|c| format!("- {} {}", &c.sha[..c.sha.len().min(9)], c.subject)).collect();
        let rest = u.commits.len().saturating_sub(12);
        let rest = if rest > 0 { format!("\n- and {rest} more") } else { String::new() };
        let place = u.checkout.as_deref().map(|c| format!("Checkout: {c}\n")).unwrap_or_default();
        let dirty = match u.uncommitted {
            Some(n) if n > 0 => format!("\nIt also has {n} changed file(s) that are not committed: they may be the rest of this work."),
            _ => String::new(),
        };
        format!("{place}What stopped it: {}.\n{}{rest}{dirty}", u.blocker, list.join("\n"))
    };
    let n: usize = units.iter().map(|u| u.commits.len()).sum();
    let places = if units.len() > 1 { format!(" in {} checkouts", units.len()) } else { String::new() };
    let more = if more > 0 { format!("\n\n{more} more checkout(s) of yours hold older work; `amux unreleased` lists them.") } else { String::new() };
    // Facts and a tool, not a procedure (owner, 2026-12-26: "give more tooling to the agents
    // rather than create rails"): how to go on is the worker's to decide.
    format!(
        "[amux] Your work{of} is not released: {n} commit(s){places} are not on main and nothing is landing them.\n\n{}{more}\n\n\
         Background jobs you were waiting for have ended. `amux unreleased` shows this again with what is current. Go on from this work rather than starting it over; \
         sent again unchanged, it stops at the same place. If it is on main under another name, or not wanted any more: `amux unreleased drop <sha> \"<why>\"`. \
         A whole request: `amux requests close MSG-<id> \"<why>\"`.",
        units.iter().map(one).collect::<Vec<_>>().join("\n\n")
    )
}

/// What to tell a worker now, newest first. Nothing while something it was told lately is
/// still there: it is given the next few when those are settled.
pub(crate) fn to_tell<'a>(units: &[&'a Unreleased], now: i64, settled: i64) -> Vec<&'a Unreleased> {
    if units.iter().any(|u| u.told > 0 && !u.landing && u.landed_as.is_none() && now - u.told_at < AGAIN_S) {
        return Vec::new();
    }
    let mut v: Vec<&Unreleased> = units.iter().copied().filter(|u| due(u, now, settled)).collect();
    v.sort_by_key(|u| std::cmp::Reverse(u.commits.first().map_or(0, |c| c.at)));
    v.truncate(PER_MESSAGE);
    v
}

/// Work settled by hand (`amux unreleased drop`), by the commit at its tip.
fn dropped(home: &Path) -> HashSet<String> {
    let v: serde_json::Value = std::fs::read(home.join("unreleased-dropped.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    v.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default()
}

/// Is this worker due to be told about this tip?
pub(crate) fn due(u: &Unreleased, now: i64, settled: i64) -> bool {
    let newest = u.commits.first().map_or(i64::MAX, |c| c.at);
    !u.landing && u.landed_as.is_none() && now - newest >= settled && u.told < TELL_MAX && (u.told == 0 || now - u.told_at >= AGAIN_S)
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
    let main = git(repo, &["log", "origin/main", "--since=30.days", FORMAT]).await?;
    let main: Vec<Unlanded> = main.lines().filter_map(commit_line).map(|c| c.1).collect();
    let on_main: HashSet<&str> = main.iter().map(|c| c.subject.as_str()).collect();
    // Newest first, so the first to name a request is the last that landed for it.
    let mut landed: HashMap<(String, String), (i64, String)> = HashMap::new();
    for c in &main {
        for r in &c.requests {
            landed.entry((c.worker.clone(), r.clone())).or_insert_with(|| (c.at, c.sha.clone()));
        }
    }
    let since = format!("--since={SINCE_DAYS}.days");
    let tips: BTreeSet<&str> = trees.iter().map(|t| t.1.as_str()).filter(|h| !h.bytes().all(|b| b == b'0')).collect();
    let mut args = vec!["log", since.as_str(), FORMAT];
    args.extend(tips);
    args.extend(["--not", "origin/main"]);
    let log = git(repo, &args).await?;
    let work = by_checkout(&log, &trees, &on_main);
    let mut places: HashMap<String, usize> = HashMap::new();
    for (_, c) in &work {
        *places.entry(c[0].worker.clone()).or_default() += 1;
    }
    let mut lands: HashMap<String, HashSet<PathBuf>> = HashMap::new();
    let mut out = Vec::new();
    for (checkout, commits) in work {
        let worker = commits[0].worker.clone();
        let landing = lands.entry(worker.clone()).or_insert_with(|| landing_in(home, &worker));
        let landing = landing.contains(Path::new("")) || landing.contains(&real(&checkout));
        let landed_as = landed_as(&commits, &landed);
        let only = places[&worker] == 1;
        let land = last_land(&home.join("logs").join("land"), &worker, (!only).then_some(&commits[..]));
        let (blocker, next) = match &landed_as {
            Some(sha) => (format!("nothing: its requests were landed later, as {}", &sha[..sha.len().min(9)]), "compare it with that commit; drop it if nothing is missing".into()),
            None => blocker(commits[0].at, land.as_ref(), landing),
        };
        out.push(Unreleased { worker, repo: repo.to_string_lossy().into_owned(), checkout: Some(checkout.to_string_lossy().into_owned()),
            commits, uncommitted: None, landing, landed_as, blocker, next, told: 0, told_at: 0 });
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
    let dropped = dropped(home);
    found.retain(|u| { let r = u.requests(); (r.is_empty() || !r.iter().all(|m| closed.contains(*m))) && !u.commits.iter().take(1).any(|c| dropped.contains(&c.sha)) });
    let now = crate::config::now_f64();
    for u in &mut found {
        (u.told, u.told_at) = told.get(&(u.worker.clone(), u.tip().to_string())).copied().unwrap_or_default();
        if u.told >= TELL_MAX && !u.landing {
            u.next = format!("told {} times and it did not go on: open {} and decide", u.told, u.worker);
        } else if !u.landing && u.landed_as.is_none() && !sv::has_config(&u.worker) {
            u.next = format!("{} is not a worker here any more: give this checkout to one, or drop it", u.worker);
        }
    }
    let mut said = Vec::new();
    let names: BTreeSet<String> = found.iter().map(|u| u.worker.clone()).collect();
    for name in names {
        let own: Vec<&Unreleased> = found.iter().filter(|u| u.worker == name).collect();
        let mut tell: Vec<Unreleased> = to_tell(&own, now as i64, settled_s()).into_iter().cloned().collect();
        let more = own.iter().filter(|u| !u.landing && u.landed_as.is_none()).count().saturating_sub(tell.len());
        if tell.is_empty() || said.len() >= PER_PASS || !sv::has_config(&name) || !sv::auto_resume_enabled(&name) || !at_rest(state, &name, now).await {
            continue;
        }
        for u in &mut tell {
            if let Some(c) = &u.checkout {
                u.uncommitted = git(Path::new(c), &["status", "--porcelain", "--untracked-files=no"]).await.map(|s| s.lines().count());
            }
        }
        let first = &tell[0];
        let key = format!("land:{}:{}", &first.tip()[..first.tip().len().min(12)], first.told + 1);
        let newest = first.commits[0].at as f64;
        if crate::api::request_keeper::go_on(state, &name, &key, &words(&tell.iter().collect::<Vec<_>>(), more), newest).await {
            for t in &tell {
                if let Some(u) = found.iter_mut().find(|u| u.worker == name && u.tip() == t.tip()) {
                    (u.told, u.told_at, u.uncommitted) = (t.told + 1, now as i64, t.uncommitted);
                }
            }
            said.push(name);
        }
    }
    for u in found.iter().filter(|u| crate::api::work::is_work(&u.worker)) {
        let known = sv::meta_str(&sv::load_meta(&u.worker), WORK_REPO_KEY);
        if known != u.repo {
            sv::update_meta(&u.worker, &[(WORK_REPO_KEY, serde_json::json!(u.repo))]);
        }
    }
    let unlanded: HashSet<String> = found.iter().filter(|u| u.landed_as.is_none()).map(|u| u.worker.clone()).collect();
    said.extend(finish_scratch(state, home, &unlanded, PER_PASS - said.len().min(PER_PASS), now).await);
    let landing = found.iter().filter(|u| u.landing).count();
    let renamed = found.iter().filter(|u| u.landed_as.is_some()).count();
    let nobody = found.iter().filter(|u| !u.landing && !sv::has_config(&u.worker)).count();
    let given_up = found.iter().filter(|u| u.told >= TELL_MAX && !u.landing && u.landed_as.is_none()).count();
    tracing::info!(checkouts = found.len(), landing, renamed, given_up, nobody, told = ?said, repos = repos.len(), unread = repos.len() - read_ok, took_ms = started.elapsed().as_millis() as u64,
        measured = true, n_considered = found.iter().map(|u| u.commits.len()).sum::<usize>(), verdict = "unreleased_pass", "looked for commits that are not on main and not being landed");
    write(home, &Record { measured_at: now as i64, measured: true, n_considered: found.len(), workers: found });
    said
}

/// Where a scratch terminal at rest stands, from its requests as the ledger has them.
#[derive(Debug, PartialEq)]
pub(crate) enum Standing {
    /// Every request is live, answered or closed: (request, how it ended).
    Done(Vec<(String, String)>),
    /// Requests nothing has settled: (request, its words).
    Open(Vec<(String, String)>),
    /// On main and on its way to live, or the ledger could not be read.
    Wait,
}

pub(crate) fn standing(ledger: &serde_json::Value) -> Standing {
    let s = |r: &serde_json::Value, k: &str| r[k].as_str().unwrap_or("").to_string();
    let rows: Vec<&serde_json::Value> = ledger["requests"].as_array().into_iter().flatten().collect();
    if ledger["measured"] != true || rows.is_empty() {
        return Standing::Wait;
    }
    let open: Vec<_> = rows.iter().filter(|r| r["status"] == "open").map(|r| (s(r, "id"), s(r, "text"))).collect();
    if !open.is_empty() {
        // Without git a landed request reads open too.
        return if ledger["git_measured"] == true { Standing::Open(open) } else { Standing::Wait };
    }
    // Another repository's deploys are not recorded here: main is as far as anyone can see.
    if ledger["deploys"] == true && rows.iter().any(|r| r["status"] == "on-main") {
        return Standing::Wait;
    }
    Standing::Done(rows.iter().map(|r| (s(r, "id"), format!("{} {}", s(r, "status"), s(r, "evidence")).trim().to_string())).collect())
}

pub(crate) fn open_words(open: &[(String, String)], next: Option<&str>) -> String {
    let list: Vec<String> = open.iter().take(10).map(|(id, text)| format!("- {id} \"{}\"", text.chars().take(120).collect::<String>())).collect();
    let list = if list.is_empty() { String::new() } else { format!("\n\nNo commit on main cites these and they are not closed:\n\n{}", list.join("\n")) };
    let next = next.map(|n| format!("\n\nYou said next: \"{n}\". Nothing of yours is running.")).unwrap_or_default();
    if open.is_empty() {
        return format!("[amux] Every request of yours is live, answered or closed, and your last turn ended on a step you had not taken.{next}\n\n\
            If that step is still wanted, take it. If it is not, say so and end: this terminal then shuts down by itself.");
    }
    format!("[amux] You are at rest and your work is not finished.{list}{next}\n\n\
        `amux requests --open` and `amux unreleased` show what is current. A request that needed no commit is closed with what happened: \
        `amux requests close MSG-<id> \"<result>\"`; one that landed without being cited: `amux requests close --sha <commit> MSG-<id> \"<result>\"`. \
        If you need the owner, end on the question.")
}

/// Was one of these requests closed by hand after the worker's last turn ended? Then what
/// that turn said it would do next was settled with it.
pub(crate) fn closed_since(closes: &serde_json::Value, how: &[(String, String)], ended: f64) -> bool {
    how.iter().any(|(id, _)| {
        let c = &closes[id.trim_start_matches("MSG-")];
        let c = if c.is_null() { &closes[id.as_str()] } else { c };
        c["at"].as_f64().is_some_and(|at| at > ended)
    })
}

/// Has a finished terminal been up long enough since its last turn ended? A value that is not
/// a number of minutes is the default, so a typo never closes one early.
pub(crate) fn stayed(set: Option<&str>, ended: f64, now: f64) -> bool {
    let minutes = set.and_then(|v| v.trim().parse::<f64>().ok()).filter(|m| m.is_finite() && *m >= 0.0).unwrap_or(DONE_MINUTES);
    now - ended >= minutes * 60.0
}

const TOLD_OPEN_KEY: &str = "told_open";

/// Shut down the scratch terminals that are proven done, and tell those that stopped short.
async fn finish_scratch(state: &AppState, home: &Path, unlanded: &HashSet<String>, mut may_tell: usize, now: f64) -> Vec<String> {
    let mut told = Vec::new();
    for name in sv::all_lane_names() {
        if !crate::api::work::is_work(&name) || unlanded.contains(&name) || !landing_in(home, &name).is_empty() || !at_rest(state, &name, now).await {
            continue;
        }
        let events = state.store.read().ok().map(|c| crate::api::native_status::history(&c, &name)).unwrap_or_default();
        let ended = crate::api::work::turn_ended_at(&events).unwrap_or(0.0);
        if !crate::api::work_turn::read_turn(&name, "", ended).await {
            continue;
        }
        let meta = sv::load_meta(&name);
        let left = crate::api::work_turn::open_item(&meta, &events, true, now);
        if left.as_ref().is_some_and(|l| l.source == "asked") {
            continue; // the person's turn, and Home says so
        }
        let lane = name.clone();
        let busy = state.store.read_async(move |c| {
            let (cards, schedules, _) = super::board_drive::intent_worker_load(c, &lane)?;
            let mail: i64 = c.query_row("SELECT COUNT(*) FROM steering_queue WHERE session=?1", [&lane], |r| r.get(0))?;
            Ok(cards + schedules + mail)
        }).await;
        if !matches!(busy, Ok(0)) {
            continue;
        }
        let Some(ledger) = crate::api::sessions_legacy::owner_requests_now(state.clone(), name.clone(), 7.0).await else { continue };
        let at = standing(&ledger);
        let mut next = left.map(|l| l.text);
        if let Standing::Done(how) = &at {
            let closes: serde_json::Value = std::fs::read(home.join("requests-closed.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            if closed_since(&closes, how, ended) {
                next = None;
            }
        }
        match (at, &next) {
            // On its way to live, or not read: neither says the work stopped.
            (Standing::Wait, _) => {}
            (Standing::Done(how), None) => {
                let on = crate::environment::resolve(crate::environment::Scope::Lane(&name), COMPLETE_KEY)
                    .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"));
                if !on || sv::env_flag_on(sv::parse_env(&name).get("CC_PINNED")) {
                    continue;
                }
                if !stayed(crate::environment::resolve(crate::environment::Scope::Lane(&name), DONE_MINUTES_KEY).as_deref(), ended, now) {
                    continue;
                }
                sv::update_meta(&name, &[("completed", serde_json::json!({"at": now as i64, "requests": how}))]);
                let (ok, detail) = sv::archive_session(state, &name).await;
                tracing::warn!(session = %name, ok, %detail, requests = ?how, measured = true, n_considered = how.len(), verdict = "scratch_worker_completed",
                    "every request of a scratch terminal is live, answered or closed and nothing of it is left; it was shut down and a message wakes it");
            }
            (at, _) => {
                let open = if let Standing::Open(open) = at { open } else { Vec::new() };
                // Told once for each state of things, twice at most.
                let what = format!("{:?}|{}", open.iter().map(|o| &o.0).collect::<Vec<_>>(), next.as_deref().unwrap_or(""));
                let before = &meta.get(TOLD_OPEN_KEY).cloned().unwrap_or_default();
                let n = if before["what"] == what.as_str() { before["n"].as_u64().unwrap_or(0) } else { 0 };
                let waited = now as i64 - before["at"].as_i64().unwrap_or(0) >= AGAIN_S;
                if may_tell == 0 || n >= u64::from(TELL_MAX) || (n > 0 && !waited) || !sv::auto_resume_enabled(&name) {
                    continue;
                }
                if crate::api::request_keeper::go_on(state, &name, &format!("open:{}:{}", ended as i64, n + 1), &open_words(&open, next.as_deref()), ended).await {
                    sv::update_meta(&name, &[(TOLD_OPEN_KEY, serde_json::json!({"what": what, "n": n + 1, "at": now as i64}))]);
                    may_tell -= 1;
                    told.push(name);
                }
            }
        }
    }
    told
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

    fn line(sha: &str, parents: &str, at: i64, subject: &str, worker: &str, requests: &str) -> String {
        [sha, parents, &at.to_string(), subject, worker, requests].join("\x1f")
    }

    #[test]
    fn work_is_kept_by_checkout_so_one_land_does_not_hide_the_rest() {
        let log = [line("c3", "c2", 30, "feat: tabs 2", "w", "MSG-1, MSG-2"), line("c2", "m0", 20, "feat: tabs 1", "w", ""), line("d1", "m0", 25, "fix: icons", "w", ""),
            line("e2", "c2", 28, "feat: by a peer", "peer", ""), line("f1", "m0", 40, "feat: landed", "w", "MSG-3"), line("g1", "m0", 50, "feat: hand", "", ""),
            line("h1", "c3 d1", 60, "Merge", "w", "")].join("\n");
        let tree = |p: &str, h: &str| (PathBuf::from(p), h.to_string());
        let trees = [tree("/old", "c2"), tree("/x/land-gate/w", "c3"), tree("/tabs", "c3"), tree("/icons", "d1"), tree("/peer", "e2"), tree("/landed", "f1"), tree("/hand", "g1")];
        let got = by_checkout(&log, &trees, &HashSet::from(["feat: landed"]));
        let read: Vec<(&str, &str, Vec<&str>)> = got.iter().map(|(p, c)| (p.to_str().unwrap(), c[0].worker.as_str(), c.iter().map(|c| c.sha.as_str()).collect())).collect();
        assert_eq!(read, [("/tabs", "w", vec!["c3", "c2"]), ("/peer", "peer", vec!["e2"]), ("/icons", "w", vec!["d1"])],
            "each commit once, under its newest tip; not the gate's copy, what landed, or what no worker made");
        assert_eq!(got[0].1[0].requests, ["MSG-1", "MSG-2"]);
        let merged = by_checkout(&log, &[tree("/m", "h1")], &HashSet::new());
        assert_eq!(merged[0].1.iter().map(|c| c.sha.as_str()).collect::<Vec<_>>(), ["c3", "d1", "c2"], "both sides of a merge, without the merge");
    }

    #[test]
    fn work_whose_every_request_landed_later_is_not_told_again() {
        let main = |r: &str, at: i64| ((String::from("w"), r.to_string()), (at, "abc".to_string()));
        let work = [Unlanded { requests: vec!["MSG-1".into()], ..commit(20) }, Unlanded { requests: vec!["MSG-2".into()], ..commit(10) }];
        assert_eq!(landed_as(&work, &HashMap::from([main("MSG-1", 30), main("MSG-2", 30)])).as_deref(), Some("abc"));
        assert_eq!(landed_as(&work, &HashMap::from([main("MSG-1", 30)])), None, "one request is still out");
        assert_eq!(landed_as(&work, &HashMap::from([main("MSG-1", 15), main("MSG-2", 30)])), None, "that landed before this was made");
        assert_eq!(landed_as(&[Unlanded { requests: vec![], ..commit(1) }], &HashMap::new()), None, "work that names no request proves nothing");
    }

    #[test]
    fn many_checkouts_are_told_a_few_at_a_time() {
        let now = 1_000_000;
        let mut all: Vec<Unreleased> = (0..8).map(|i| Unreleased { commits: vec![commit(now - SETTLED_S - i)], ..Default::default() }).collect();
        assert_eq!(to_tell(&all.iter().collect::<Vec<_>>(), now, SETTLED_S).len(), PER_MESSAGE);
        (all[0].told, all[0].told_at) = (1, now - 60);
        assert!(to_tell(&all.iter().collect::<Vec<_>>(), now, SETTLED_S).is_empty(), "it is still busy with what it was told");
        all[0].landing = true;
        assert_eq!(to_tell(&all.iter().collect::<Vec<_>>(), now, SETTLED_S).len(), PER_MESSAGE, "that one is on its way, so the next few");
        all[1].landed_as = Some("abc".into());
        (all[1].told, all[1].told_at) = (1, now - 60);
        assert_eq!(to_tell(&all.iter().collect::<Vec<_>>(), now, SETTLED_S).len(), PER_MESSAGE, "one that landed under another name is settled too");
        assert!(to_tell(&all.iter().collect::<Vec<_>>(), now, SETTLED_S).iter().all(|u| u.landed_as.is_none()));
    }

    #[test]
    fn a_land_is_known_by_its_checkout() {
        let home = tempfile::tempdir().unwrap();
        let (locks, tabs) = (home.path().join("locks/detached"), home.path().join("tabs"));
        for d in [&locks, &tabs] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(locks.join(std::process::id().to_string()), format!("w\n/log\n{}\n", tabs.display())).unwrap();
        std::fs::write(locks.join("1.requeue"), "w\n143\n").unwrap();
        assert_eq!(landing_in(home.path(), "w"), HashSet::from([real(&tabs)]));
        assert!(landing_in(home.path(), "other").is_empty());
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
        let w = words(&[&u], 2);
        for part in ["MSG-165329", "56152f90b feat(tabs): one Host tab", "3 changed file(s)", "/w/wt", "stopped: x", "amux unreleased", "rather than starting it over", "amux unreleased drop", "2 more checkout(s)"] {
            assert!(w.contains(part), "{part}: {w}");
        }
    }

    #[test]
    fn a_worktree_list_is_read() {
        let l = "worktree /r\nHEAD aaa\nbranch refs/heads/main\n\nworktree /r/.worktrees/x\nHEAD bbb\ndetached\n\n";
        assert_eq!(heads(l), [(PathBuf::from("/r"), "aaa".into()), (PathBuf::from("/r/.worktrees/x"), "bbb".to_string())]);
    }

    fn ledger(statuses: &[&str], deploys: bool, git: bool) -> serde_json::Value {
        let rows: Vec<_> = statuses.iter().enumerate().map(|(i, s)| serde_json::json!({"id": format!("MSG-{i}"), "status": s, "evidence": "e", "text": "do it"})).collect();
        serde_json::json!({"measured": true, "git_measured": git, "deploys": deploys, "requests": rows})
    }

    #[test]
    fn a_scratch_terminal_is_done_only_on_proof() {
        assert!(matches!(standing(&ledger(&["live", "answered", "closed"], true, true)), Standing::Done(h) if h.len() == 3));
        assert!(matches!(standing(&ledger(&["live", "open"], true, true)), Standing::Open(o) if o.len() == 1), "one left is not done");
        assert_eq!(standing(&ledger(&["on-main"], true, true)), Standing::Wait, "merged is not released");
        assert!(matches!(standing(&ledger(&["on-main"], false, true)), Standing::Done(_)), "main is as far as this server can see");
        assert_eq!(standing(&ledger(&["open"], true, false)), Standing::Wait, "git was not read, so open proves nothing");
        assert_eq!(standing(&ledger(&[], true, true)), Standing::Wait, "a terminal nobody asked anything");
        assert_eq!(standing(&serde_json::json!({"measured": false})), Standing::Wait);
    }

    #[test]
    fn a_terminal_that_stopped_short_reads_which_request_and_which_step() {
        let w = open_words(&[("MSG-7".into(), "fix the nav".into())], Some("Next I'll rerun the tests."));
        for part in ["MSG-7 \"fix the nav\"", "You said next: \"Next I'll rerun the tests.\"", "amux requests close", "end on the question"] {
            assert!(w.contains(part), "{part}: {w}");
        }
        let w = open_words(&[], Some("Next I'll rerun the tests."));
        assert!(w.contains("Every request of yours is live") && w.contains("rerun the tests") && !w.contains("not finished"), "{w}");
    }

    #[test]
    fn a_finished_terminal_stays_up_an_hour_after_its_last_turn() {
        assert!(!stayed(None, 1000.0, 1000.0 + 3599.0));
        assert!(stayed(None, 1000.0, 1000.0 + 3600.0));
        assert!(stayed(Some("0"), 1000.0, 1000.0), "0 ends it at once");
        assert!(!stayed(Some("90"), 1000.0, 1000.0 + 3600.0));
        for bad in ["", "soon", "-5", "NaN"] {
            assert!(!stayed(Some(bad), 1000.0, 1060.0), "{bad:?} is the default");
        }
    }

    #[test]
    fn a_step_named_before_the_request_was_closed_is_settled_with_it() {
        let how = [("MSG-7".to_string(), "closed not wanted".to_string()), ("MSG-8".to_string(), "live".to_string())];
        let closes = serde_json::json!({"7": {"reason": "not wanted", "at": 200}, "9": {"at": 900}});
        assert!(closed_since(&closes, &how, 100.0));
        assert!(!closed_since(&closes, &how, 300.0), "closed in the turn that then named another step");
        assert!(!closed_since(&serde_json::json!({}), &how, 0.0), "what went live says nothing about the next step");
    }
}
