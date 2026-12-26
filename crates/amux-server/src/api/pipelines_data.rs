//! What the Pipelines tab reads, one reader per record (api/pipelines.rs joins them).
//!
//! Nothing here writes to the land path: every reader opens a file the land gate, the land
//! queue, the builder or git already keeps. The only state of its own is a cache of GitHub's
//! answer (`~/.amux/pipelines/github.json`), refreshed at most once a minute and only while
//! someone is looking, so the number of viewers never changes the number of GitHub calls.
//!
//! Verdicts: `pipelines_history_read`, `pipelines_github_read`, `pipelines_github_unmeasured`.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::fanout_workspace::git;

const GITHUB_EVERY_S: f64 = 60.0;
const HISTORY_TIP_EVERY_S: f64 = 15.0;
const REPOS_EVERY_S: f64 = 1800.0;
/// Commits kept with their subject; older ones keep a time and a worker for the calendar.
const RECENT: usize = 400;
/// 53 week columns of 7 days, the calendar's width.
pub(crate) const CALENDAR_DAYS: i64 = 53 * 7;
/// What one commit prints: sha, commit time, author, worker trailer, request trailer, subject.
const LOG_FORMAT: &str = "--format=%H%x1f%ct%x1f%an%x1f%(trailers:key=Amux-Session,valueonly,separator=%x2C)%x1f%(trailers:key=Amux-Request,valueonly,separator=%x2C)%x1f%(trailers:key=Amux-Trace,valueonly,separator=%x2C)%x1f%(trailers:key=Amux-Conversation,valueonly,separator=%x2C)%x1f%s";

// ---------------------------------------------------------------------------
// Workers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub(crate) struct Worker {
    pub groups: Vec<String>,
    pub isolated: bool,
    pub dir: String,
}

/// Every worker's groups, isolation and folder, from its env file, plus the names renamed
/// workers used to have, so a commit made under an old name counts for the worker today.
#[derive(Clone, Debug, Default)]
pub(crate) struct Workers {
    pub by_name: HashMap<String, Worker>,
    pub renamed: BTreeMap<String, String>,
}

impl Workers {
    pub fn current<'a>(&'a self, name: &'a str) -> &'a str {
        if self.by_name.contains_key(name) {
            return name;
        }
        self.renamed.get(name).map(String::as_str).unwrap_or(name)
    }
    pub fn groups(&self, name: &str) -> Vec<String> {
        self.by_name.get(self.current(name)).map(|w| w.groups.clone()).unwrap_or_default()
    }
}

pub(crate) fn read_workers(home: &Path) -> Workers {
    let mut out = Workers::default();
    let Ok(rd) = std::fs::read_dir(home.join("sessions")) else { return out };
    for p in rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "env")) {
        let Some(name) = p.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        let env = crate::config::parse_env_file(&p);
        let groups = env.get("CC_TAGS").map(|v| {
            v.split(',').map(|t| t.trim().trim_matches('"').to_lowercase()).filter(|t| !t.is_empty()).collect()
        }).unwrap_or_default();
        let isolated = env.contains_key("CC_ISOLATED") && super::session_verbs::session_is_isolated(&name);
        out.by_name.insert(name, Worker { groups, isolated, dir: env.get("CC_DIR").cloned().unwrap_or_default() });
    }
    out.renamed = super::session_verbs::renamed_lanes();
    out
}

// ---------------------------------------------------------------------------
// Git history on origin/main
// ---------------------------------------------------------------------------

/// One commit as the list shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Commit {
    pub sha: String,
    pub ts: i64,
    pub author: String,
    pub worker: String,
    pub requests: Vec<String>,
    /// The turn it was made in, which the message that began the turn carries too.
    pub trace: String,
    pub conversation: String,
    pub subject: String,
}

/// The first 48 bits of a sha: enough to find a deploy's commit in a year of history.
pub(crate) fn sha_key(sha: &str) -> u64 {
    sha.get(..12).and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0)
}

/// The worker a commit names: its trailer, else an author stamped "<worker> (amux)".
fn worker_of(trailer: &str, author: &str) -> String {
    let t = trailer.split(',').next().unwrap_or("").trim();
    if t.starts_with('(') {
        return String::new();
    }
    if !t.is_empty() {
        return t.to_string();
    }
    author.strip_suffix(" (amux)").unwrap_or("").trim().to_string()
}

/// `MSG-<n>` ids named in a trailer, in order, each once.
pub(crate) fn request_ids(trailer: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in trailer.split([',', ' ', ';']) {
        let Some(n) = part.trim().strip_prefix("MSG-") else { continue };
        let digits: String = n.chars().take_while(char::is_ascii_digit).collect();
        let id = format!("MSG-{digits}");
        if !digits.is_empty() && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

pub(crate) fn parse_log(text: &str) -> Vec<Commit> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.splitn(8, '\u{1f}');
            let (sha, ts, author, worker, req, trace, conversation, subject) = (f.next()?, f.next()?, f.next()?, f.next()?, f.next()?, f.next()?, f.next()?, f.next()?);
            let first = |t: &str| t.split(',').next().unwrap_or("").trim().to_string();
            Some(Commit {
                sha: sha.trim().to_string(),
                ts: ts.parse().ok()?,
                worker: worker_of(worker, author),
                author: author.to_string(),
                requests: request_ids(req),
                trace: first(trace),
                conversation: first(conversation),
                subject: subject.to_string(),
            })
        })
        .collect()
}

/// A year of commits in the least that the calendar needs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Mark {
    pub ts: i64,
    pub key: u64,
    pub worker: u32,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Repo {
    /// Where git runs: the common git dir, so a removed worktree cannot take it away.
    pub git_dir: String,
    /// `owner/name` on GitHub, else the folder's name.
    pub name: String,
    pub slug: Option<String>,
    pub url: Option<String>,
    /// The land lock's name for this repository's main (`land-<key>`).
    pub key: String,
    pub has_gate: bool,
    pub has_reconcile: bool,
    pub tip: String,
    /// The oldest commit this clone holds: before it nothing was recorded.
    pub born: Option<i64>,
    /// The first commit that names its worker: before it a worker's days are unknown.
    pub first_named: Option<i64>,
    /// Oldest first.
    pub marks: Vec<Mark>,
    pub workers: Vec<String>,
    /// Newest first.
    pub recent: Vec<Commit>,
    pub error: Option<String>,
}

impl Repo {
    fn add(&mut self, newest_first: Vec<Commit>) {
        let mut index: HashMap<String, u32> = self.workers.iter().enumerate().map(|(i, w)| (w.clone(), i as u32)).collect();
        for c in newest_first.iter().rev() {
            let worker = *index.entry(c.worker.clone()).or_insert_with(|| {
                self.workers.push(c.worker.clone());
                (self.workers.len() - 1) as u32
            });
            if !c.worker.is_empty() {
                self.first_named = Some(self.first_named.map_or(c.ts, |t| t.min(c.ts)));
            }
            self.marks.push(Mark { ts: c.ts, key: sha_key(&c.sha), worker });
        }
        let mut recent = newest_first;
        recent.truncate(RECENT);
        recent.append(&mut self.recent);
        recent.truncate(RECENT);
        self.recent = recent;
    }
}

/// The repository a folder or a git directory belongs to, with no history read: enough to name it
/// and to look a commit up in it.
pub(crate) async fn repo_at(dir: &str) -> Option<Repo> {
    let url = git(dir, &["remote", "get-url", "origin"]).await.ok()?;
    let web = super::request_status::web_url(&url).filter(|w| w.starts_with("https://github.com/"));
    let slug = web.as_deref().and_then(|w| w.strip_prefix("https://github.com/")).map(str::to_string);
    let folder = Path::new(dir.trim_end_matches("/.git")).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| dir.to_string());
    Some(Repo { git_dir: dir.to_string(), name: slug.clone().unwrap_or(folder), slug, url: web, key: land_key(&url), ..Default::default() })
}

/// The common git dir of the checkout holding `dir`, read from the filesystem.
fn common_dir(dir: &Path) -> Option<PathBuf> {
    let mut d = Some(dir.to_path_buf());
    while let Some(at) = d {
        let g = at.join(".git");
        if g.is_dir() {
            return Some(g);
        }
        if g.is_file() {
            let text = std::fs::read_to_string(&g).ok()?;
            let p = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
            // <common>/worktrees/<name>
            return p.parent().filter(|w| w.file_name().is_some_and(|n| n == "worktrees")).and_then(Path::parent).map(Path::to_path_buf);
        }
        d = at.parent().map(Path::to_path_buf);
    }
    None
}

pub(crate) fn land_key(url: &str) -> String {
    super::land_queue::lock_path(url, "main").file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("land-")).unwrap_or("").to_string()
}

/// The clones merge tickets have named. A ticket is gone in minutes and its repository is not,
/// so one is remembered once seen.
static TICKET_CLONES: LazyLock<Mutex<std::collections::BTreeSet<String>>> = LazyLock::new(Default::default);

/// The repositories lands go to: this server's own, every one a worker's folder is in that the
/// land log names, and every one a merge ticket names.
async fn find_repos(workers: &Workers, landed_keys: &HashSet<String>) -> Vec<Repo> {
    let own = super::self_update::repo_dir().and_then(|d| common_dir(&d));
    let mut dirs: Vec<PathBuf> = own.iter().cloned().collect();
    let folders: HashSet<&str> = workers.by_name.values().map(|w| w.dir.as_str()).filter(|d| d.starts_with('/')).collect();
    for f in folders {
        if let Some(c) = common_dir(Path::new(f)) {
            let c = std::fs::canonicalize(&c).unwrap_or(c);
            if !dirs.contains(&c) {
                dirs.push(c);
            }
        }
    }
    let ticketed: Vec<PathBuf> = TICKET_CLONES.lock().map(|t| t.iter().map(PathBuf::from).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    for d in &ticketed {
        if !dirs.contains(d) {
            dirs.push(d.clone());
        }
    }
    let mut out: Vec<Repo> = Vec::new();
    for d in dirs {
        let dir = d.display().to_string();
        let Ok(url) = git(&dir, &["remote", "get-url", "origin"]).await else { continue };
        let key = land_key(&url);
        if (own.as_ref() != Some(&d) && !landed_keys.contains(&key) && !ticketed.contains(&d)) || out.iter().any(|r| r.key == key) {
            continue;
        }
        let web = super::request_status::web_url(&url).filter(|w| w.starts_with("https://github.com/"));
        let slug = web.as_deref().and_then(|w| w.strip_prefix("https://github.com/")).map(str::to_string);
        let folder = d.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| dir.clone());
        out.push(Repo { git_dir: dir, name: slug.clone().unwrap_or(folder), slug, url: web, key, ..Default::default() });
    }
    out
}

/// Bring one repository's history up to origin/main: the new commits only, when main moved
/// forward, and the whole year when it did not or was never read.
async fn refresh_repo(mut r: Repo) -> Repo {
    let tip = match git(&r.git_dir, &["rev-parse", "--verify", "-q", "origin/main^{commit}"]).await {
        Ok(t) => t,
        Err(e) => {
            r.error = Some(format!("origin/main could not be read: {e}"));
            return r;
        }
    };
    if tip == r.tip {
        return r;
    }
    let forward = !r.tip.is_empty() && git(&r.git_dir, &["merge-base", "--is-ancestor", &r.tip, &tip]).await.is_ok();
    let since = format!("--since={} days ago", CALENDAR_DAYS + 7);
    let range = if forward { format!("{}..{tip}", r.tip) } else { tip.clone() };
    let log = match git(&r.git_dir, &["log", &range, &since, LOG_FORMAT]).await {
        Ok(t) => t,
        Err(e) => {
            r.error = Some(format!("git log failed: {e}"));
            return r;
        }
    };
    if !forward {
        r.marks.clear();
        r.workers.clear();
        r.recent.clear();
        r.first_named = None;
        // A shallow clone's oldest commits have no parents, so this is also where its record starts.
        r.born = git(&r.git_dir, &["log", &tip, "--max-parents=0", "--format=%ct"]).await.ok()
            .and_then(|t| t.lines().filter_map(|l| l.trim().parse::<i64>().ok()).min());
    }
    r.add(parse_log(&log));
    let has = |path: &'static str| {
        let (dir, spec) = (r.git_dir.clone(), format!("{tip}:{path}"));
        async move { git(&dir, &["cat-file", "-e", &spec]).await.is_ok() }
    };
    let gate = has("scripts/land_gate.py").await;
    let reconcile = has(".github/workflows/substrate-reconcile.yml").await;
    r.has_gate = gate;
    r.has_reconcile = reconcile;
    r.tip = tip;
    r.error = None;
    r
}

#[derive(Clone, Debug, Default)]
pub(crate) struct History {
    home: PathBuf,
    pub at: f64,
    found_at: f64,
    /// The folders and land log keys the repositories were found from.
    found_from: u64,
    pub repos: Vec<Arc<Repo>>,
}

static HISTORY: LazyLock<Mutex<Option<History>>> = LazyLock::new(Default::default);
static HISTORY_TURN: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

fn history_now(home: &Path) -> Option<History> {
    HISTORY.lock().ok().and_then(|h| h.clone()).filter(|h| h.home == home)
}

/// A new worker folder or a first land in a repository changes this, so it is looked for at once.
fn found_from(workers: &Workers, landed_keys: &HashSet<String>) -> u64 {
    use std::hash::{Hash, Hasher};
    let clones = TICKET_CLONES.lock().map(|t| t.clone()).unwrap_or_default();
    let mut all: Vec<&str> = workers.by_name.values().map(|w| w.dir.as_str()).chain(landed_keys.iter().map(String::as_str)).chain(clones.iter().map(String::as_str)).collect();
    all.sort_unstable();
    all.dedup();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    all.hash(&mut h);
    h.finish()
}

async fn refresh_history(home: PathBuf, workers: Workers, landed_keys: HashSet<String>) {
    let _turn = HISTORY_TURN.lock().await;
    let now = crate::config::now_f64();
    let old = history_now(&home);
    let from = found_from(&workers, &landed_keys);
    if old.as_ref().is_some_and(|h| h.found_from == from && now - h.at < HISTORY_TIP_EVERY_S) {
        return;
    }
    let (repos, found_at) = match old {
        Some(h) if h.found_from == from && now - h.found_at < REPOS_EVERY_S && !h.repos.is_empty() => (h.repos.iter().map(|r| (**r).clone()).collect(), h.found_at),
        old => {
            let mut found = find_repos(&workers, &landed_keys).await;
            for r in &mut found {
                if let Some(o) = old.as_ref().and_then(|h| h.repos.iter().find(|o| o.key == r.key)) {
                    *r = (**o).clone();
                }
            }
            (found, now)
        }
    };
    let read = futures::future::join_all(repos.into_iter().map(refresh_repo)).await;
    let n: usize = read.iter().map(|r| r.marks.len()).sum();
    tracing::debug!(repos = read.len(), measured = true, n_considered = n, secs = crate::config::now_f64() - now,
        verdict = "pipelines_history_read", "commits on origin/main read for the Pipelines tab");
    let repos: Vec<Arc<Repo>> = read.into_iter().map(Arc::new).collect();
    tokio::spawn(learn_patches(home.clone(), repos.clone()));
    if let Ok(mut slot) = HISTORY.lock() {
        *slot = Some(History { home, at: crate::config::now_f64(), found_at, found_from: from, repos });
    }
}

/// The history as it stands. A stale one is served while the next is read behind it; only the
/// first reader waits, and not for long.
pub(crate) async fn history(home: &Path, workers: &Workers, landed_keys: HashSet<String>) -> Option<History> {
    let have = history_now(home);
    let same = have.as_ref().is_some_and(|h| h.found_from == found_from(workers, &landed_keys));
    if same && have.as_ref().is_some_and(|h| crate::config::now_f64() - h.at < HISTORY_TIP_EVERY_S) {
        return have;
    }
    let task = tokio::spawn(refresh_history(home.to_path_buf(), workers.clone(), landed_keys));
    // A tip check is a few git calls; a first read is the whole year.
    let wait = if same { Duration::from_millis(1500) } else { Duration::from_secs(12) };
    if tokio::time::timeout(wait, task).await.is_err() {
        tracing::debug!(first = have.is_none(), measured = false, n_considered = 0, verdict = "pipelines_history_still_reading",
            "the reader was answered with what was known; the read goes on behind it");
    }
    history_now(home).or(have)
}

/// sha -> patch-id for the commits the page lists, kept across restarts: a sha never changes.
static PATCHES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

pub(crate) fn patch_of(sha: &str) -> Option<String> {
    PATCHES.lock().ok()?.get(sha).filter(|p| !p.is_empty()).cloned()
}

/// `(commit, git patch-id --stable)` for commits of one repository, the id the land gate's receipts
/// use. A commit that changes nothing has none and is left out. Err is what git said.
pub(crate) fn patch_ids(dir: &str, shas: &[String]) -> Result<Vec<(String, String)>, String> {
    use std::process::{Command, Stdio};
    let said = |what: &str, o: &std::process::Output| {
        let why = String::from_utf8_lossy(&o.stderr).lines().next().unwrap_or("").chars().take(200).collect::<String>();
        format!("{what} ended with {}: {why}", o.status)
    };
    let mut log = Command::new("git").args(["-C", dir, "log", "--no-walk=unsorted", "-p", "--format=commit %H"]).args(shas).arg("--")
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("git log did not start: {e}"))?;
    let from = log.stdout.take().ok_or("git log gave nothing to read")?;
    let ids = Command::new("git").args(["-C", dir, "patch-id", "--stable"]).stdin(from).output().map_err(|e| format!("git patch-id did not start: {e}"))?;
    let log = log.wait_with_output().map_err(|e| format!("git log was not waited for: {e}"))?;
    for (what, o) in [("git log", &log), ("git patch-id", &ids)] {
        if !o.status.success() {
            return Err(said(what, o));
        }
    }
    Ok(String::from_utf8_lossy(&ids.stdout).lines().filter_map(|l| l.split_once(' ').map(|(p, s)| (s.trim().to_string(), p.to_string()))).collect())
}

/// Learn one commit's patch-id from the folder it is in. A commit that cannot be read is asked
/// for again next time.
pub(crate) fn learn_patch(dir: &str, sha: &str) {
    if let (Ok(got), Ok(mut m)) = (patch_ids(dir, &[sha.to_string()]), PATCHES.lock()) {
        m.insert(sha.to_string(), got.into_iter().next().map(|(_, p)| p).unwrap_or_default());
    }
}

/// Whether to say something again about `key`: once in `every_s` seconds. A fault met on every
/// pass is one line an hour, not one a pass. Holds 500 keys and then starts over.
pub(crate) fn say_again(key: &str, every_s: i64) -> bool {
    static SAID: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Default::default);
    let now = crate::config::now_f64() as i64;
    let Ok(mut m) = SAID.lock() else { return true };
    if m.get(key).is_some_and(|at| now - at < every_s) {
        return false;
    }
    if m.len() >= 500 {
        m.clear();
    }
    m.insert(key.to_string(), now);
    true
}

/// Learn the patch-ids of a gated repository's recent commits, 40 at a time, behind the answers.
/// A receipt names every commit it judged by patch, and its title only for one of them: of 150
/// commits on 2026-12-25, titles matched 33 to their checks and patches 144.
async fn learn_patches(home: PathBuf, repos: Vec<Arc<Repo>>) {
    static TURN: LazyLock<tokio::sync::Mutex<bool>> = LazyLock::new(Default::default);
    let Ok(mut loaded) = TURN.try_lock() else { return };
    let file = home.join("pipelines/patch-ids.json");
    if !*loaded {
        let f = file.clone();
        let old = tokio::task::spawn_blocking(move || std::fs::read_to_string(f).ok().and_then(|t| serde_json::from_str::<HashMap<String, String>>(&t).ok())).await.ok().flatten();
        if let (Some(old), Ok(mut m)) = (old, PATCHES.lock()) {
            m.extend(old);
        }
        *loaded = true;
    }
    let mut wanted = HashSet::new();
    let mut learned = 0;
    for r in repos.iter().filter(|r| r.has_gate) {
        wanted.extend(r.recent.iter().map(|c| c.sha.clone()));
        let known: HashSet<String> = PATCHES.lock().map(|m| r.recent.iter().filter(|c| m.contains_key(&c.sha)).map(|c| c.sha.clone()).collect()).unwrap_or_default();
        let ask: Vec<String> = r.recent.iter().map(|c| c.sha.clone()).filter(|s| !known.contains(s)).collect();
        for some in ask.chunks(40) {
            let (dir, some) = (r.git_dir.clone(), some.to_vec());
            let asked = some.clone();
            let got = tokio::task::spawn_blocking(move || patch_ids(&dir, &some)).await.unwrap_or_else(|e| Err(format!("the read ended early: {e}")));
            let got = match got {
                Ok(g) => g,
                Err(e) => {
                    // Without them its commits are matched to their checks by title, which finds few.
                    if say_again(&format!("patches {}", r.git_dir), 3600) {
                        tracing::warn!(repo = %r.name, asked = asked.len(), error = %e, measured = false, n_considered = asked.len(), verdict = "pipelines_patches_failed",
                            "commits could not be matched to their checks by patch; said once an hour for a repository");
                    }
                    break;
                }
            };
            learned += asked.len();
            if let Ok(mut m) = PATCHES.lock() {
                // One with no patch (a merge) is remembered as that, so it is not asked for again.
                m.extend(asked.into_iter().map(|s| (s, String::new())));
                m.extend(got);
            }
        }
    }
    if learned == 0 {
        return;
    }
    let keep = PATCHES.lock().map(|mut m| { if m.len() > 20_000 { m.retain(|s, _| wanted.contains(s)); } json!(*m).to_string() }).unwrap_or_default();
    let wrote = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(home.join("pipelines"))?;
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, keep)?;
        std::fs::rename(&tmp, &file)
    }).await;
    tracing::info!(learned, kept = wrote.is_ok_and(|w| w.is_ok()), measured = true, n_considered = wanted.len(), verdict = "pipelines_patches_learned", "commits were matched to their checks by patch");
}

/// The commits that landed between two times, for a calendar day older than the list.
pub(crate) async fn commits_between(repo: &Repo, from: i64, to: i64) -> Result<Vec<Commit>, String> {
    let (a, b) = (format!("--since=@{from}"), format!("--until=@{}", to - 1));
    git(&repo.git_dir, &["log", &repo.tip, &a, &b, LOG_FORMAT]).await.map(|t| parse_log(&t))
}

/// Commits by sha that are on no branch yet (a composed land, a worktree's tip). Remembered:
/// a sha never changes what it names.
pub(crate) async fn commits_by_sha(repo: &Repo, shas: &[String]) -> HashMap<String, Commit> {
    static SEEN: LazyLock<Mutex<HashMap<String, Commit>>> = LazyLock::new(Default::default);
    let mut out: HashMap<String, Commit> = HashMap::new();
    let mut ask: Vec<&str> = Vec::new();
    {
        let seen = SEEN.lock().ok();
        for s in shas.iter().filter(|s| s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
            if let Some(c) = seen.as_ref().and_then(|m| m.get(s)) {
                out.insert(s.clone(), c.clone());
            } else {
                ask.push(s);
            }
        }
    }
    if ask.is_empty() {
        return out;
    }
    let mut args = vec!["log", "--no-walk=unsorted", "--ignore-missing", LOG_FORMAT];
    args.extend(ask.iter().copied());
    if let Ok(text) = git(&repo.git_dir, &args).await {
        let found = parse_log(&text);
        let mut seen = SEEN.lock().ok();
        for s in ask {
            if let Some(c) = found.iter().find(|c| c.sha.starts_with(s)) {
                out.insert(s.to_string(), c.clone());
                if let Some(m) = seen.as_mut() {
                    if m.len() > 4000 {
                        m.clear();
                    }
                    m.insert(s.to_string(), c.clone());
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// The builder: which commit went live, and when
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Deploy {
    pub sha: String,
    pub at: i64,
    pub from_push_s: Option<i64>,
    pub kind: String,
}

/// `deploy-latency.jsonl`, oldest first. None: the builder has recorded nothing here.
pub(crate) fn read_deploys(home: &Path) -> Option<Vec<Deploy>> {
    let path = std::env::var("AMUX_DEPLOY_LATENCY_LOG").map(PathBuf::from).unwrap_or_else(|_| home.join("deploy-latency.jsonl"));
    std::fs::read_to_string(path).ok().map(|t| parse_deploys(&t))
}

pub(crate) fn parse_deploys(text: &str) -> Vec<Deploy> {
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| {
            Some(Deploy {
                sha: v["sha"].as_str()?.to_string(),
                at: v["at"].as_f64()? as i64,
                from_push_s: v["from_push_s"].as_i64(),
                kind: v["kind"].as_str().unwrap_or("").to_string(),
            })
        })
        .collect()
}

/// What a deploy that compiles usually takes, push to live, over the last 7 days, and the range
/// of the last four. The audit's median mixes in restamps, which compile nothing: 69 s against
/// 490 s on 2026-12-26, so a build 20 minutes in was measured against 4. None under 5 of them.
pub(crate) fn compiled_usual(deploys: &[Deploy], now: i64) -> Option<Value> {
    let took: Vec<i64> = deploys.iter().filter(|d| d.kind == "compiled" && now - d.at < 7 * 86400).filter_map(|d| d.from_push_s).collect();
    if took.len() < 5 {
        return None;
    }
    let last = &took[took.len() - 4..];
    let mut all = took.clone();
    all.sort_unstable();
    Some(serde_json::json!({"p50": all[all.len() / 2], "n": all.len(), "what": "a deploy that compiles", "recent": [last.iter().min(), last.iter().max()]}))
}

/// When each commit went live, beside `marks`. A deploy carries every commit up to its own.
/// Commits at or before the first recorded deploy were live already, at a time nobody wrote
/// down: `Live::Before`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Live {
    Before,
    At(i64),
    NotYet,
}

pub(crate) fn live_times(marks: &[Mark], deploys: &[Deploy]) -> Option<Vec<Live>> {
    let wanted: HashSet<u64> = deploys.iter().map(|d| sha_key(&d.sha)).collect();
    let at: HashMap<u64, usize> = marks.iter().enumerate().filter(|(_, m)| wanted.contains(&m.key)).map(|(i, m)| (m.key, i)).collect();
    let mut out = vec![Live::NotYet; marks.len()];
    let mut next: Option<usize> = None;
    for d in deploys {
        let Some(&p) = at.get(&sha_key(&d.sha)) else { continue };
        let from = next.unwrap_or_else(|| {
            out[..p].fill(Live::Before);
            p
        });
        if p >= from {
            out[from..=p].fill(Live::At(d.at));
            next = Some(p + 1);
        }
    }
    next.map(|_| out)
}

// ---------------------------------------------------------------------------
// The land logs and receipts
// ---------------------------------------------------------------------------

/// One finished step out of land-gate.log or land.log.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LogRow {
    pub ts: i64,
    pub worker: String,
    /// gate_pass, gate_fail, pool, slot_wait, landed, batched, failed.
    pub what: String,
    /// The land lock key (land.log only).
    pub key: String,
    pub kv: HashMap<String, String>,
}

fn kvs(line: &str) -> HashMap<String, String> {
    line.split_whitespace().filter_map(|w| w.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// land-gate.log writes local time with no zone.
fn local_ts(s: &str) -> Option<i64> {
    use chrono::TimeZone;
    let t = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").ok()?;
    chrono::Local.from_local_datetime(&t).earliest().map(|d| d.timestamp())
}

pub(crate) fn parse_gate_log(text: &str) -> Vec<LogRow> {
    text.lines()
        .filter_map(|l| {
            let what = if l.contains("verdict=land_gate_pass ") {
                "gate_pass"
            } else if l.contains("verdict=land_gate_fail ") {
                "gate_fail"
            } else if l.contains("verdict=land_pool_check ") {
                "pool"
            } else if l.contains("verdict=land_gate_slot_waited ") {
                "slot_wait"
            } else {
                return None;
            };
            let kv = kvs(l);
            Some(LogRow { ts: local_ts(l.split_whitespace().next()?)?, worker: kv.get("lane").cloned().unwrap_or_default(), what: what.into(), key: String::new(), kv })
        })
        .collect()
}

pub(crate) fn parse_land_log(text: &str) -> Vec<LogRow> {
    text.lines()
        .filter(|l| l.contains("verdict=land_timeline "))
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let ts = chrono::DateTime::parse_from_rfc3339(w.next()?).ok()?.timestamp();
            let worker = w.next()?.to_string();
            let kv = kvs(l);
            let key = l.trim_end().rsplit_once('[').map(|(_, k)| k.trim_end_matches(']').to_string()).unwrap_or_default();
            Some(LogRow { ts, worker, what: kv.get("outcome")?.clone(), key, kv })
        })
        .collect()
}

type Parsed = (u64, std::time::SystemTime, Arc<Vec<LogRow>>);

/// A log's rows, re-read only when the file changed. None: it could not be read.
fn log_rows(path: &Path, parse: fn(&str) -> Vec<LogRow>) -> Option<Arc<Vec<LogRow>>> {
    static SEEN: LazyLock<Mutex<HashMap<PathBuf, Parsed>>> = LazyLock::new(Default::default);
    let meta = std::fs::metadata(path).ok()?;
    let (len, mtime) = (meta.len(), meta.modified().ok()?);
    if let Some((l, m, rows)) = SEEN.lock().ok().and_then(|s| s.get(path).cloned()) {
        if (l, m) == (len, mtime) {
            return Some(rows);
        }
    }
    let rows = Arc::new(parse(&String::from_utf8_lossy(&std::fs::read(path).ok()?)));
    if let Ok(mut s) = SEEN.lock() {
        s.insert(path.to_path_buf(), (len, mtime, rows.clone()));
    }
    Some(rows)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Logs {
    /// None: that log could not be read.
    pub gate: Option<Arc<Vec<LogRow>>>,
    pub land: Option<Vec<LogRow>>,
}

impl Logs {
    pub fn keys(&self) -> HashSet<String> {
        self.land.iter().flatten().map(|r| r.key.clone()).filter(|k| !k.is_empty()).collect()
    }
}

pub(crate) fn read_logs(home: &Path) -> Logs {
    let logs = home.join("logs");
    let older = log_rows(&logs.join("land.log.1"), parse_land_log);
    let newer = log_rows(&logs.join("land.log"), parse_land_log);
    let land = (older.is_some() || newer.is_some()).then(|| older.iter().chain(newer.iter()).flat_map(|r| r.iter().cloned()).collect());
    Logs { gate: log_rows(&logs.join("land-gate.log"), parse_gate_log), land }
}

/// A land gate receipt, in the parts the list shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Receipt {
    pub id: String,
    pub head: String,
    pub worker: String,
    pub subject: String,
    pub at: i64,
    pub secs: i64,
    pub pass: bool,
    pub blocked_by: Vec<String>,
    pub pool_secs: Option<i64>,
    /// The check alone, without the wait for a runner.
    pub pool_run_secs: Option<i64>,
    /// The longest of the pool's own legs: the rest of `pool_secs` was spent waiting.
    pub pool_work_secs: Option<i64>,
    pub review_secs: Option<i64>,
    pub review_usd: Option<f64>,
    /// The automatic review's word on this version, and how many findings block it.
    pub review: Option<bool>,
    pub review_findings: usize,
    /// The Rust or browser tests of this gate ran on GitHub's runners.
    pub tests_on_ci: bool,
    pub run_url: Option<String>,
    /// The tests and checks that stopped it, as the pool named them.
    pub failing: Vec<String>,
    /// What a refusal said, in its own words.
    pub why: Vec<String>,
    /// The patch-id of every commit it judged. A rebase keeps them.
    pub patches: Vec<String>,
    /// What each sampled leg used (api/pipelines_usage.rs).
    pub usage: Vec<(String, Value)>,
}

pub(crate) fn parse_receipt(v: &Value) -> Option<Receipt> {
    let legs = &v["legs"];
    let key = legs["review"]["key"].as_str().unwrap_or("");
    Some(Receipt {
        id: v["patch_id"].as_str()?.to_string(),
        head: v["head"].as_str().unwrap_or("").to_string(),
        worker: v["lane"].as_str().unwrap_or("").to_string(),
        subject: key.split_once("subject:").map(|(_, s)| s.to_string()).unwrap_or_default(),
        at: v["at"].as_f64()? as i64,
        secs: v["secs"].as_f64().unwrap_or(0.0) as i64,
        pass: v["pass"].as_bool().unwrap_or(false),
        blocked_by: v["blocked_by"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default(),
        // `secs` starts once a runner is free; `queue_s` is the wait before that.
        pool_secs: legs["pool"]["secs"].as_f64().map(|s| (s + legs["pool"]["queue_s"].as_f64().unwrap_or(0.0)) as i64),
        pool_run_secs: legs["pool"]["secs"].as_f64().map(|s| s as i64),
        pool_work_secs: legs["pool"]["legs"].as_object().and_then(|l| l.values().filter_map(|v| v["secs"].as_f64()).map(|s| s as i64).max()),
        review_secs: legs["review"]["secs"].as_f64().map(|s| s as i64),
        review_usd: legs["review"]["cost_usd"].as_f64(),
        review: match legs["review"]["verdict"].as_str() {
            Some("review_pass") => Some(true),
            Some("review_blocking") => Some(false),
            _ => None,
        },
        review_findings: legs["review"]["blocking"].as_array().map_or(0, Vec::len),
        tests_on_ci: ["rust", "e2e"].iter().any(|l| legs[*l]["via"].as_str() == Some("ci")),
        patches: v["commit_patch_ids"].as_array().into_iter().flatten().chain([&v["patch_id"]]).filter_map(|p| p.as_str().map(str::to_string)).collect(),
        why: legs["review"]["blocking"].as_array().into_iter().flatten().filter_map(|f| f["title"].as_str())
            .chain(legs.as_object().into_iter().flatten().filter(|(_, l)| l["verdict"].as_str().is_some_and(|v| v.contains("fail") || v.contains("missing"))).filter_map(|(_, l)| l["detail"].as_str().or(l["why"].as_str())))
            .map(|s| s.chars().take(300).collect()).take(20).collect(),
        usage: super::pipelines_usage::of_receipt(legs),
        failing: ["pool", "rust", "e2e", "checks"].iter().filter_map(|l| legs[*l]["failing"].as_array()).flatten()
            .filter_map(|x| x.as_str().map(|s| s.chars().take(300).collect())).take(50).collect(),
        run_url: ["pool", "rust", "e2e"].iter().find_map(|l| legs[*l]["run_url"].as_str()).filter(|u| u.starts_with("https://")).map(str::to_string),
    })
}

/// The receipts of the last `days`, newest first. None: no receipts folder.
pub(crate) fn read_receipts(home: &Path, days: i64) -> Option<Vec<Receipt>> {
    type Kept = HashMap<PathBuf, (std::time::SystemTime, Option<Receipt>)>;
    static SEEN: LazyLock<Mutex<Kept>> = LazyLock::new(Default::default);
    let rd = std::fs::read_dir(home.join("land-gate/receipts")).ok()?;
    let oldest = std::time::SystemTime::now().checked_sub(Duration::from_secs(days as u64 * 86400))?;
    let mut seen = SEEN.lock().ok()?;
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let Some(m) = e.metadata().ok().and_then(|m| m.modified().ok()) else { continue };
        if m < oldest || p.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let hit = seen.get(&p).filter(|(at, _)| *at == m).map(|(_, r)| r.clone());
        let r = hit.unwrap_or_else(|| {
            let r = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| parse_receipt(&v));
            seen.insert(p.clone(), (m, r.clone()));
            r
        });
        out.extend(r);
    }
    if seen.len() > 5000 {
        seen.clear();
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.at));
    Some(out)
}

// ---------------------------------------------------------------------------
// Lands in flight
// ---------------------------------------------------------------------------

/// One land that is waiting or running now.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Active {
    pub id: String,
    pub worker: String,
    /// queued, gate, pool, review, push.
    pub stage: String,
    pub since: i64,
    /// When this land's first step on this machine began.
    pub started: i64,
    pub sha: String,
    /// The land lock key, when the record names its repository.
    pub key: String,
    /// The folder the land runs from: named by its record, else its process's own.
    pub dir: String,
    /// The git directory a merge ticket names. A second clone of a repository has commits the
    /// first one does not.
    pub clone: String,
    pub pid: i32,
    pub wait: Wait,
    pub run_url: Option<String>,
    /// The runner its check is on, once GitHub has given it one.
    pub runner: Option<String>,
}

/// Where a runner is, from its name: GitHub's own, the GKE runner sets (`<set>-<id>-runner-<id>`),
/// or the Hetzner box that served the pool until 2026-12-25 15:00Z (`amux-land-<n>-<n>`).
pub(crate) fn place_of(runner: &str) -> &'static str {
    let numbered = |r: &str| r.split('-').count() == 2 && r.split('-').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if runner.starts_with("GitHub Actions") {
        "github"
    } else if runner.starts_with("amux-land") && runner.contains("-runner-") {
        "gke"
    } else if runner.strip_prefix("amux-land-").is_some_and(numbered) {
        "hetzner"
    } else {
        "unknown"
    }
}

/// The numeric id in a run's address.
pub(crate) fn run_id(url: &str) -> Option<&str> {
    url.split_once("/actions/runs/").map(|(_, r)| r.split('/').next().unwrap_or(r)).filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
}

/// What a land waits for. Worker names stay apart from the words, so a viewer who may not
/// see that worker reads "another worker".
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Wait {
    #[default]
    Unknown,
    Line { place: usize, of: usize, line: &'static str },
    MergeQueue { place: usize, of: usize, behind: String },
    Pool { leader: String, probes: usize, ours: bool, run: Option<String> },
    /// A land with a check of its own (`pool/one`), before it has a runner and after.
    Runner { place: usize, of: usize },
    OwnCheck { run: Option<String> },
    LocalChecks { line: &'static str },
    Review,
    BeforeQueue,
    Pushing,
}

impl Wait {
    /// Whether nothing runs for this land yet, so its time in the stage is all waiting.
    pub fn idle(&self) -> bool {
        match self {
            Wait::Pool { run, .. } | Wait::OwnCheck { run } => run.as_deref() != Some("in_progress"),
            Wait::Line { .. } | Wait::MergeQueue { .. } | Wait::Runner { .. } => true,
            _ => false,
        }
    }
    pub fn say(&self, who: &dyn Fn(&str) -> String) -> String {
        let n = |n: usize, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
        match self {
            Wait::Unknown => "something its record does not name".into(),
            Wait::Line { place, of, line } => format!("a slot in the {line}, place {place} of {of}"),
            Wait::MergeQueue { place, of, behind } if behind.is_empty() => format!("its turn in the merge queue, place {place} of {of}"),
            Wait::MergeQueue { place, of, behind } => format!("its turn in the merge queue, place {place} of {of}, behind {}", who(behind)),
            Wait::Pool { leader, probes, .. } if leader.is_empty() && *probes == 0 => "a runner".into(),
            Wait::Pool { ours: false, leader, probes, .. } => format!("the check {} started for several lands, {}", who(leader), n(*probes, "run", "runs")),
            Wait::Pool { run, .. } | Wait::OwnCheck { run } => match run.as_deref() {
                Some("in_progress") => "its check, running on a land runner".into(),
                Some(r) => format!("a runner; GitHub has its check {}", r.replace('_', " ")),
                None => "its check on a land runner".into(),
            },
            Wait::Runner { place, of } => format!("a runner, place {place} of {of}"),
            Wait::LocalChecks { line } => format!("its checks on this machine, in the {line}"),
            Wait::Review => "the review, which runs on this machine after the pool answers".into(),
            Wait::BeforeQueue => "its checks before it joins the merge queue".into(),
            Wait::Pushing => "composing onto main and pushing; it holds the land lock".into(),
        }
    }
}

const LINES: [(&str, &str); 3] = [("land-gate-ci", "CI line"), ("land-gate", "build line"), ("land-gate-light", "light line")];

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LineUse {
    pub name: &'static str,
    pub busy: usize,
    pub waiting: usize,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct InFlight {
    pub measured: bool,
    pub lands: Vec<Active>,
    pub lines: Vec<LineUse>,
    /// Checks that hold a runner. A claim holds one before GitHub shows its run in progress.
    pub claims: usize,
    /// Records whose process is gone: `(file, worker, when)`. Left out of every count.
    pub leftovers: Vec<(String, String, i64)>,
}

/// The gate that leads a pool round: how many checks it has running, and what GitHub says of
/// the first one it knows.
struct Leader {
    worker: String,
    probes: usize,
    status: Option<String>,
    url: Option<String>,
    runner: Option<String>,
}

fn mtime(p: &Path) -> i64 {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    v.sort();
    v
}

/// `<ts>-<pid>`: the time a ticket was taken and the process that holds it. A ticket moved to
/// the head carries no time, so its file's own is used.
fn ticket(name: &str, path: &Path) -> Option<(i64, i32)> {
    let (ts, pid) = name.rsplit_once('-')?;
    let ts: i64 = ts.parse().ok()?;
    // A priority moves the name away from the arrival, and never past the time the file was written.
    let wrote = mtime(path);
    Some((if ts > 1_000_000_000 && (wrote == 0 || ts <= wrote + 1) { ts } else { wrote }, pid.parse().ok()?))
}

/// Read every land in flight. `alive(pid, at)` says whether that process is the one that wrote a
/// record at `at`: a pid is reused, and a record from October whose number belongs to something
/// else today is a leftover, not a land. It is injected so a test needs no processes.
pub(crate) fn read_in_flight(home: &Path, gate_log: &[LogRow], alive: &dyn Fn(i32, i64) -> bool) -> InFlight {
    let locks = home.join("locks");
    let mut out = InFlight { measured: locks.is_dir(), ..Default::default() };
    if !out.measured {
        return out;
    }
    let line = |p: &Path, n: usize| std::fs::read_to_string(p).ok().and_then(|t| t.lines().nth(n).map(|l| l.trim().to_string())).unwrap_or_default();
    let mut pool: Vec<Active> = Vec::new();
    // Lands with a check each: who has a runner, and who waits for one, oldest first.
    let one = home.join("land-ci/pool/one");
    let (mut claimed, mut unclaimed): (HashMap<String, i64>, Vec<(i64, String)>) = (HashMap::new(), Vec::new());
    let set = super::pipelines_priority::read(home);
    let now = crate::config::now_f64() as i64;
    for n in names(&one).into_iter().filter(|n| !n.starts_with('.')) {
        let Some(r) = std::fs::read_to_string(one.join(&n)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
        if !r["pid"].as_i64().is_some_and(|p| alive(p as i32, r["at"].as_f64().unwrap_or(0.0) as i64)) {
            continue;
        }
        if let Some(t) = r["claimed"].as_f64() {
            claimed.insert(n, t as i64);
        } else {
            let keys: Vec<String> = ["requests", "patches"].iter().flat_map(|k| r[*k].as_array().into_iter().flatten()).filter_map(|k| k.as_str().map(str::to_string)).collect();
            let start = super::pipelines_priority::start_of(home, &set, &keys, r["lane"].as_str().unwrap_or(""), now);
            unclaimed.push((r["at"].as_f64().unwrap_or(0.0) as i64 - start, n));
        }
    }
    // The order land_gate.py's pool_order gives runners out in.
    unclaimed.sort();
    out.claims = claimed.len();
    // Who leads a round, and how many checks it has running.
    let mut leaders: Vec<Leader> = Vec::new();
    for (dir, label) in LINES {
        let d = locks.join(dir);
        let mut usage = LineUse { name: label, ..Default::default() };
        let mut waiting: Vec<(String, i64, String, i32)> = Vec::new();
        for name in names(&d) {
            let p = d.join(&name);
            if let Some(t) = name.strip_prefix("wait-") {
                let Some((since, pid)) = ticket(t, &p) else { continue };
                if !alive(pid, since) {
                    out.leftovers.push((format!("{dir}/{name}"), line(&p, 2), since));
                    continue;
                }
                waiting.push((name, since, line(&p, 2), pid));
                continue;
            }
            if !name.starts_with("slot-") {
                continue;
            }
            let owner = line(&p.join("owner"), 0);
            let f: Vec<&str> = owner.split_whitespace().collect();
            let [pid, worker, ts] = f.as_slice() else { continue };
            let (since, pid): (i64, i32) = (ts.parse().unwrap_or(0), pid.parse().unwrap_or(0));
            if !alive(pid, since) {
                out.leftovers.push((format!("{dir}/{name}"), worker.to_string(), since));
                continue;
            }
            usage.busy += 1;
            let mut a = Active {
                id: format!("{dir}/{name}"), worker: worker.to_string(), pid, stage: "gate".into(), since, started: since,
                wait: Wait::LocalChecks { line: label }, ..Default::default()
            };
            let marks: Vec<String> = names(&p).into_iter().filter_map(|m| m.strip_prefix("ci-wait-").map(str::to_string)).collect();
            let probes: Vec<&String> = marks.iter().filter(|m| m.starts_with("land-ci_")).collect();
            if !probes.is_empty() {
                let state = probes.iter().find_map(|m| {
                    let t = std::fs::read_to_string(home.join("land-ci/state").join(format!("{m}.json"))).ok()?;
                    let v = serde_json::from_str::<Value>(&t).ok()?;
                    v["run"].is_object().then_some(v)
                });
                let of = |k: &str| state.as_ref().and_then(|v| v["run"][k].as_str()).map(str::to_string);
                let jobs = state.as_ref().and_then(|v| v["jobs"].as_array().or_else(|| v["jobs"]["jobs"].as_array()));
                leaders.push(Leader {
                    worker: worker.to_string(), probes: probes.len(), status: of("status"), url: of("html_url"),
                    runner: jobs.and_then(|j| j.iter().find_map(|x| x["runner_name"].as_str())).filter(|r| !r.is_empty()).map(str::to_string),
                });
            }
            let req = marks.iter().find_map(|m| m.strip_prefix("pool-"));
            if let Some(req) = req {
                let own = one.join(req).is_file();
                let rec = std::fs::read_to_string(if own { one.join(req) } else { home.join("land-ci/pool/req").join(req) }).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
                a.stage = "pool".into();
                a.sha = rec.as_ref().and_then(|r| r["head"].as_str()).unwrap_or(req.rsplit('-').next().unwrap_or("")).to_string();
                a.since = rec.as_ref().and_then(|r| r["at"].as_f64()).map(|t| t as i64).unwrap_or_else(|| mtime(&p));
                if own {
                    a.wait = match (claimed.get(req), unclaimed.iter().position(|(_, n)| n == req)) {
                        (None, Some(i)) => Wait::Runner { place: i + 1, of: unclaimed.len() },
                        (at, _) => {
                            a.since = at.copied().unwrap_or(a.since);
                            Wait::OwnCheck { run: None }
                        }
                    };
                }
                pool.push(a);
            } else {
                // The pool answered since this gate took its slot: what is left is the review.
                if let Some(done) = gate_log.iter().rev().take_while(|r| r.ts >= since).find(|r| r.what == "pool" && r.worker == *worker) {
                    a.stage = "review".into();
                    a.since = done.ts;
                    a.wait = Wait::Review;
                }
                out.lands.push(a);
            }
        }
        usage.waiting = waiting.len();
        let of = waiting.len();
        for (i, (name, since, worker, pid)) in waiting.into_iter().enumerate() {
            out.lands.push(Active {
                id: format!("{dir}/{name}"), worker, pid, stage: "queued".into(), since, started: since,
                wait: Wait::Line { place: i + 1, of, line: label }, ..Default::default()
            });
        }
        if d.is_dir() {
            out.lines.push(usage);
        }
    }
    for mut a in pool {
        let own = leaders.iter().find(|l| l.worker == a.worker);
        if matches!(a.wait, Wait::Runner { .. } | Wait::OwnCheck { .. }) {
            if let (Wait::OwnCheck { run }, Some(l)) = (&mut a.wait, own) {
                *run = l.status.clone();
                a.run_url = l.url.clone();
                a.runner = l.runner.clone();
            }
            out.lands.push(a);
            continue;
        }
        let l = own.or_else(|| leaders.first());
        a.wait = Wait::Pool {
            leader: l.map(|l| l.worker.clone()).unwrap_or_default(), probes: l.map(|l| l.probes).unwrap_or(0),
            ours: own.is_some(), run: l.and_then(|l| l.status.clone()),
        };
        a.run_url = l.and_then(|l| l.url.clone());
        a.runner = l.and_then(|l| l.runner.clone());
        out.lands.push(a);
    }
    // The third line of a ticket is the clone it lands from.
    let clone_of = |p: &Path| {
        let c = line(p, 2);
        if c.starts_with('/') {
            if let Ok(mut t) = TICKET_CLONES.lock() {
                t.insert(c);
            }
        }
    };
    // The merge queue of each repository: the lock's holder, then its tickets in order.
    for name in names(&locks) {
        let Some(key) = name.strip_prefix("land-").filter(|k| k.len() == 16 && k.bytes().all(|b| b.is_ascii_hexdigit())) else { continue };
        let (lock, q) = (locks.join(&name), locks.join(format!("{name}.q")));
        let mut behind = String::new();
        let holder: Option<i32> = line(&lock.join("pid"), 0).parse().ok();
        let since = line(&lock.join("since"), 0).parse().unwrap_or_else(|_| mtime(&lock));
        if let Some(pid) = holder.filter(|p| !alive(*p, since)) {
            out.leftovers.push((name.clone(), line(&lock.join("who"), 0), since));
            tracing::trace!(pid, lock = %name, "a land lock whose holder is gone");
        } else if holder.is_some() {
            behind = line(&lock.join("who"), 0);
            clone_of(&lock.join("ticket"));
            out.lands.push(Active {
                id: name.clone(), worker: behind.clone(), stage: "push".into(), since, started: since, sha: line(&lock.join("ticket"), 1),
                key: key.into(), clone: line(&lock.join("ticket"), 2), wait: Wait::Pushing, ..Default::default()
            });
        }
        for t in names(&q).iter().filter(|t| !t.starts_with('.')) {
            clone_of(&q.join(t));
        }
        push_tickets(&mut out, &q, key, behind, holder, alive, &line);
    }
    // A queue whose lock is free still has its folder.
    for name in names(&locks) {
        let Some(key) = name.strip_prefix("land-").and_then(|n| n.strip_suffix(".q")).filter(|k| k.len() == 16) else { continue };
        if !locks.join(format!("land-{key}")).is_dir() {
            push_tickets(&mut out, &locks.join(&name), key, String::new(), None, alive, &line);
        }
    }
    // A detached land that holds none of the above is still at its own checks.
    let mut placed: HashSet<String> = out.lands.iter().map(|a| a.worker.clone()).collect();
    for name in names(&locks.join("detached")) {
        let p = locks.join("detached").join(&name);
        let Ok(pid) = name.parse::<i32>() else { continue };
        let (worker, dir) = (line(&p, 0), line(&p, 2));
        // The land writes its own name first and exits: an empty or finished one is no land.
        if worker.is_empty() || name.contains('.') {
            continue;
        }
        if !alive(pid, mtime(&p)) {
            out.leftovers.push((format!("detached/{name}"), worker, mtime(&p)));
            continue;
        }
        if let Some(a) = out.lands.iter_mut().find(|a| a.worker == worker && a.dir.is_empty()) {
            a.dir = dir;
            a.started = a.started.min(mtime(&p));
        } else if placed.insert(worker.clone()) {
            let since = mtime(&p);
            out.lands.push(Active { id: format!("detached/{name}"), worker, stage: "gate".into(), since, started: since, dir, wait: Wait::BeforeQueue, ..Default::default() });
        }
    }
    out
}

fn push_tickets(out: &mut InFlight, q: &Path, key: &str, behind: String, holder: Option<i32>, alive: &dyn Fn(i32, i64) -> bool, line: &dyn Fn(&Path, usize) -> String) {
    let mut rows: Vec<(String, i64)> = Vec::new();
    for t in names(q).into_iter().filter(|t| !t.starts_with('.')) {
        let Some((since, pid)) = ticket(&t, &q.join(&t)) else { continue };
        if Some(pid) == holder {
            continue;
        }
        if alive(pid, since) {
            rows.push((t, since));
        } else {
            out.leftovers.push((format!("land-{key}.q/{t}"), line(&q.join(&t), 0), since));
        }
    }
    let of = rows.len();
    let mut ahead = behind;
    for (i, (t, since)) in rows.into_iter().enumerate() {
        let p = q.join(&t);
        let worker = line(&p, 0);
        out.lands.push(Active {
            id: format!("land-{key}/{t}"), worker: worker.clone(), stage: "push".into(), since, started: since, sha: line(&p, 1), key: key.into(), clone: line(&p, 2),
            wait: Wait::MergeQueue { place: i + 1, of, behind: std::mem::replace(&mut ahead, worker) }, ..Default::default()
        });
    }
}

// ---------------------------------------------------------------------------
// GitHub, once a minute, through the App
// ---------------------------------------------------------------------------

static GITHUB_TURN: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

fn github_path(home: &Path) -> PathBuf {
    home.join("pipelines/github.json")
}

pub(crate) fn github_now(home: &Path) -> Value {
    std::fs::read_to_string(github_path(home)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

/// The App's token. Never the `gh` login: that budget is shared by every worker
/// (docs/ops/reading-ci.md), and falling back to it would go unseen.
async fn app_token(home: &Path) -> Result<String, String> {
    let script = home.join("github-app/get-token.sh");
    if !script.is_file() {
        return Err("no GitHub App is set up on this server".into());
    }
    let mut cmd = tokio::process::Command::new(script);
    cmd.args(["--raw", "--min-remaining", "300"]).env_remove("GH_TOKEN").kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(20), crate::spawn_guard::output(&mut cmd)).await {
        Ok(Ok(o)) if o.status.success() && !o.stdout.is_empty() => Ok(String::from_utf8_lossy(&o.stdout).trim().to_string()),
        Ok(Ok(o)) => Err(format!("the GitHub App gave no token (exit {})", o.status.code().unwrap_or(-1))),
        Ok(Err(e)) => Err(format!("the GitHub App token script did not start: {e}")),
        Err(_) => Err("the GitHub App token script timed out".into()),
    }
}

async fn gh_get(token: &str, path: &str) -> Result<Value, String> {
    let mut cmd = tokio::process::Command::new("gh");
    cmd.args(["api", path]).env("GH_TOKEN", token).kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(20), crate::spawn_guard::output(&mut cmd)).await {
        Ok(Ok(o)) if o.status.success() => serde_json::from_slice(&o.stdout).map_err(|e| format!("GitHub's answer did not parse: {e}")),
        Ok(Ok(o)) => Err(String::from_utf8_lossy(&o.stderr).trim().chars().take(200).collect()),
        Ok(Err(e)) => Err(format!("gh did not start: {e}")),
        Err(_) => Err("GitHub did not answer in 20 s".into()),
    }
}

fn time_of(v: &Value) -> Option<i64> {
    v.as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|d| d.timestamp())
}

/// The parts of a workflow run the tab shows. `workflow` is the file, because `land.yml`
/// names each run after the land it checks.
pub(crate) fn slim_runs(v: &Value) -> Vec<Value> {
    v["workflow_runs"].as_array().map(|a| {
        a.iter().map(|r| {
            let file = r["path"].as_str().unwrap_or("").rsplit('/').next().unwrap_or("").split('@').next().unwrap_or("").to_string();
            let done = r["status"].as_str() == Some("completed");
            json!({
                "id": r["id"], "workflow": file.trim_end_matches(".yml").trim_end_matches(".yaml"), "title": r["display_title"],
                "status": r["status"], "conclusion": r["conclusion"], "event": r["event"], "branch": r["head_branch"],
                "sha": r["head_sha"], "url": r["html_url"], "by": r["actor"]["login"],
                "created": time_of(&r["created_at"]), "started": time_of(&r["run_started_at"]),
                "ended": if done { json!(time_of(&r["updated_at"])) } else { Value::Null },
            })
        }).collect()
    }).unwrap_or_default()
}

/// Run ids asked for their runner's name per refresh. The answer never changes once a run has
/// ended, so each is asked once and the backlog drains a few at a time.
const JOBS_PER_READ: usize = 6;

async fn refresh_github(home: PathBuf, repos: Vec<(String, bool)>, checks: Vec<(String, String)>) {
    let _turn = GITHUB_TURN.lock().await;
    let mut have = github_now(&home);
    let now = crate::config::now_f64();
    if have["tried"].as_f64().is_some_and(|t| now - t < GITHUB_EVERY_S) {
        return;
    }
    if !have.is_object() {
        have = json!({"runs": {}, "reconcile": {}, "runners": {}});
    }
    have["tried"] = json!(now);
    match app_token(&home).await {
        Err(why) => {
            tracing::debug!(why = %why, measured = false, n_considered = 0, verdict = "pipelines_github_unmeasured", "GitHub was not read for the Pipelines tab");
            have["why"] = json!(why);
        }
        Ok(token) => {
            have["why"] = Value::Null;
            let mut calls = 0;
            for (slug, reconcile) in &repos {
                let mut asks = vec![("runs", format!("repos/{slug}/actions/runs?per_page=100"))];
                if *reconcile {
                    asks.push(("reconcile", format!("repos/{slug}/actions/workflows/substrate-reconcile.yml/runs?per_page=20")));
                }
                for (kind, path) in asks {
                    calls += 1;
                    match gh_get(&token, &path).await {
                        Ok(v) => have[kind][slug.as_str()] = json!({"at": now, "private": v["workflow_runs"][0]["repository"]["private"], "rows": slim_runs(&v)}),
                        Err(why) => have[kind][slug.as_str()]["why"] = json!(why),
                    }
                }
                // Runner state needs a permission the App may not have; ask again every ten minutes.
                if have["runners"][slug.as_str()]["tried"].as_f64().is_none_or(|t| now - t > 600.0) || have["runners"][slug.as_str()]["rows"].is_array() {
                    calls += 1;
                    have["runners"][slug.as_str()] = match gh_get(&token, &format!("repos/{slug}/actions/runners?per_page=100")).await {
                        Ok(v) => json!({"tried": now, "at": now, "rows": v["runners"].as_array().map(|a| a.iter()
                            .map(|r| json!({"name": r["name"], "online": r["status"] == json!("online"), "busy": r["busy"]})).collect::<Vec<_>>()).unwrap_or_default()}),
                        Err(why) => json!({"tried": now, "why": why}),
                    };
                }
            }
            // Which runner each land check was on: this list's own runs, then the receipts'.
            let mut ask: Vec<(String, String)> = Vec::new();
            for (slug, _) in &repos {
                for r in have["runs"][slug.as_str()]["rows"].as_array().into_iter().flatten() {
                    if r["workflow"] == json!("land") && r["status"] != json!("queued") {
                        ask.push((slug.clone(), r["id"].to_string()));
                    }
                }
            }
            ask.extend(checks);
            ask.retain(|(_, id)| have["runner_of"][id.as_str()].is_null());
            ask.dedup();
            for (slug, id) in ask.into_iter().take(JOBS_PER_READ) {
                calls += 1;
                match gh_get(&token, &format!("repos/{slug}/actions/runs/{id}/jobs?per_page=20")).await {
                    Ok(v) => {
                        let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
                        let name = jobs.iter().find_map(|j| j["runner_name"].as_str()).filter(|n| !n.is_empty());
                        // A run still waiting for a runner is asked again; one that ended without one is not.
                        if name.is_some() || jobs.iter().all(|j| j["status"] == json!("completed")) {
                            have["runner_of"][id.as_str()] = json!(name.unwrap_or(""));
                        }
                    }
                    Err(why) => tracing::debug!(run = %id, why = %why, measured = false, n_considered = 0, verdict = "pipelines_runner_unread", "a run's runner was not read; asked again next time"),
                }
            }
            tracing::debug!(calls, measured = true, n_considered = repos.len(), verdict = "pipelines_github_read", "GitHub read for the Pipelines tab");
        }
    }
    let path = github_path(&home);
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let wrote = std::fs::create_dir_all(home.join("pipelines")).and_then(|_| std::fs::write(&tmp, have.to_string())).and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(e) = wrote {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_github_unmeasured", "GitHub's answer could not be kept, so the next viewer asks again");
    }
}

/// GitHub's last answer, refreshed behind the reader when it is a minute old. Only a server
/// that has never asked makes its first viewer wait.
pub(crate) async fn github(home: &Path, repos: Vec<(String, bool)>, checks: Vec<(String, String)>) -> Value {
    let have = github_now(home);
    let tried = have["tried"].as_f64();
    if repos.is_empty() || tried.is_some_and(|t| crate::config::now_f64() - t < GITHUB_EVERY_S) {
        return have;
    }
    let task = tokio::spawn(refresh_github(home.to_path_buf(), repos, checks));
    if tried.is_none() {
        if tokio::time::timeout(Duration::from_secs(10), task).await.is_err() {
            tracing::debug!(measured = false, n_considered = 0, verdict = "pipelines_github_still_reading", "GitHub is still being read behind the first viewer");
        }
        return github_now(home);
    }
    have
}

/// The CI/CD audit's last report (`scripts/cicd-audit.py`): its figures and which of them got
/// worse. The tab shows these rather than a second computation of them (A10).
pub(crate) fn audit(home: &Path) -> Value {
    let Some(v) = std::fs::read_to_string(home.join("cicd-audit/latest.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else {
        return json!({"measured": false, "n_considered": 0, "why_unmeasured": "the CI/CD audit has not run on this server"});
    };
    let n = v["metrics"].as_object().map_or(0, |m| m.len());
    json!({
        "measured": n > 0, "n_considered": n, "why_unmeasured": (n == 0).then_some("the CI/CD audit's last report has no metrics"),
        "at": v["at"], "window_h": v["window_h"], "metrics": v["metrics"], "regressions": v["regressions"],
    })
}

/// When each process now running began, so a reused pid is told from the one that wrote a
/// record. Empty when `ps` could not be read; the caller then only knows a pid exists.
pub(crate) fn process_starts(now: i64) -> HashMap<i32, i64> {
    let Ok(out) = std::process::Command::new("ps").args(["-axo", "pid=,etime="]).output() else { return HashMap::new() };
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| {
        let mut w = l.split_whitespace();
        Some((w.next()?.parse().ok()?, now - elapsed(w.next()?)?))
    }).collect()
}

/// `[[days-]hours:]minutes:seconds`, as `ps` prints it.
pub(crate) fn elapsed(s: &str) -> Option<i64> {
    let (days, rest) = s.split_once('-').map_or((0, s), |(d, r)| (d.parse().unwrap_or(0), r));
    let clock = rest.split(':').try_fold(0i64, |n, p| p.parse::<i64>().ok().map(|x| n * 60 + x))?;
    Some(days * 86400 + clock)
}

/// The folder each process works in: a waiting land records no commit, and its folder's HEAD is
/// the commit it lands.
pub(crate) fn folders(pids: &[i32]) -> HashMap<i32, String> {
    if pids.is_empty() {
        return HashMap::new();
    }
    if cfg!(target_os = "linux") {
        return pids.iter().filter_map(|p| Some((*p, std::fs::read_link(format!("/proc/{p}/cwd")).ok()?.to_string_lossy().into_owned()))).collect();
    }
    let list = pids.iter().map(i32::to_string).collect::<Vec<_>>().join(",");
    let Ok(out) = std::process::Command::new("lsof").args(["-a", "-d", "cwd", "-Fpn", "-p", &list]).output() else { return HashMap::new() };
    let (mut at, mut found) = (0, HashMap::new());
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(p) = l.strip_prefix('p') {
            at = p.parse().unwrap_or(0);
        } else if let Some(n) = l.strip_prefix('n') {
            found.insert(at, n.to_string());
        }
    }
    found
}
