//! "Where is X right now?" (owner, MSG-167484: "a rich search experience. So I can see where
//! everything sits easily").
//!
//! One index of every change on main for a year, every land in flight or stopped, every App release
//! and every message a person sent that produced nothing. It is held in memory, so a search is one
//! pass over plain text and touches no disk. It is rebuilt behind the answers, at most every
//! [`REFRESH_S`], and each answer says how old it is.
//!
//! **What a viewer finds** is what the rest of the page would show them: a change by its worker,
//! a message by the worker it was sent to. A change may cite a message sent to somebody else; its
//! words come last in the text, and only a reader of the whole workspace searches them.
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

use super::pipelines::{self as page, Viewer};
use super::pipelines_data::{self as data, Commit, Live, Receipt, Repo, Workers};
use super::pipelines_trail as trail;
use super::{pipelines_priority as priority, AppState};

const REFRESH_S: f64 = 10.0;
/// Rows a stage shows before it is opened, and after.
const PER_STAGE: usize = 6;
const PER_STAGE_OPEN: usize = 100;
/// A message this old with nothing recorded is said to have no record, never "not started".
const FRESH_ASK_S: i64 = trail::ASKED_DAYS * 86400;

/// Where a thing can sit, in the order it goes, with the word the page shows.
pub(crate) const STAGES: [(&str, &str); 12] = [
    ("asked", "Asked, not started"), ("working", "In progress, no commit yet"), ("queued", "Waiting in line"), ("checks", "Being checked"), ("review", "In review"),
    ("main", "Merging to main"), ("deploy", "On main, deploying"), ("live", "Live"), ("landed", "On main, deploy not recorded here"), ("stopped", "Stopped"),
    ("answered", "Answered or closed"), ("quiet", "Asked earlier, no change recorded"),
];
const ASKED: usize = 0;
const WORKING: usize = 1;
const DEPLOY: usize = 6;
const LIVE: usize = 7;
const LANDED: usize = 8;
const STOPPED: usize = 9;
const ANSWERED: usize = 10;
const QUIET: usize = 11;

/// What part of a thing matched, most telling first, with the word the page shows.
const PARTS: [(&str, &str); 14] = [
    ("subject", "title"), ("id", "id"), ("message", "your message"), ("task", "task"), ("worker", "worker"), ("group", "group"), ("repo", "repository"), ("app", "App"),
    ("ref", "PR or card"), ("check", "failing check"), ("error", "why it was refused"), ("run", "run or deploy"), ("reviewer", "reviewer"), ("file", "file"),
];
const FILE: usize = 13;
/// Matched in a message that was sent to another worker.
const ELSEWHERE: usize = 14;

/// How a thing matched, for `in:` and for the counts beside the results: what a person wrote or a
/// worker's name says more than a path every commit in a folder shares ("homepage", 2026-12-26).
const WAYS: [(&str, &str); 5] = [("title", "Title"), ("message", "Your message"), ("worker", "Worker"), ("file", "File path only"), ("other", "Id, check or other")];
fn way(part: usize) -> usize {
    match part { 0 => 0, 2 | 3 | ELSEWHERE => 1, 4 => 2, FILE => 3, _ => 4 }
}

/// One thing that can be found.
#[derive(Default)]
pub(crate) struct Doc {
    id: String,
    kind: &'static str,
    worker: String,
    repo: String,
    sha: String,
    subject: String,
    by: String,
    reviewer: String,
    place: &'static str,
    app: String,
    stage: usize,
    /// When it came to where it is.
    since: i64,
    /// Where it sits, in words; and whether the page adds "since <time>" or "<how long>".
    say: String,
    tense: &'static str,
    idle: bool,
    stuck: bool,
    on_you: bool,
    failed_at: Option<i64>,
    /// Request ids, then patch-ids: what a priority can be set on.
    keys: Vec<String>,
    checked: bool,
    reviewed: bool,
    committed: Option<i64>,
    /// The row of a land in flight, for its own trail.
    trail: Option<Value>,
    /// Everything searchable, lower case, the parts of [`PARTS`] in order with `starts[i]` where
    /// each begins, then messages sent to other workers from `starts[ELSEWHERE]`.
    text: String,
    starts: [u32; ELSEWHERE + 1],
}

impl Doc {
    fn fill(&mut self, parts: [String; ELSEWHERE + 1]) {
        let mut t = String::with_capacity(parts.iter().map(|p| p.len() + 1).sum());
        for (i, p) in parts.iter().enumerate() {
            self.starts[i] = t.len() as u32;
            t.push_str(p);
            t.push('\n');
        }
        // Same length in both cases, so an offset means the same thing.
        t.make_ascii_lowercase();
        self.text = t;
    }
    fn part_at(&self, at: usize) -> usize {
        self.starts.iter().rposition(|s| *s as usize <= at).unwrap_or(0)
    }
    fn part(&self, i: usize) -> &str {
        let end = self.starts.get(i + 1).map_or(self.text.len(), |e| *e as usize);
        self.text.get(self.starts[i] as usize..end).unwrap_or("").trim_end()
    }
}

/// A message a person sent, whole enough to search and to show.
#[derive(Clone, Default)]
struct Said {
    worker: String,
    text: String,
    at: i64,
    by: String,
    task: String,
}

#[derive(Default)]
pub(crate) struct Index {
    home: PathBuf,
    at: f64,
    docs: Vec<Doc>,
    said: HashMap<String, Said>,
    /// The oldest commit read, and whether file paths have been read yet.
    from: Option<i64>,
    files: bool,
    n: [usize; 3],
    why: Option<String>,
    secs: f64,
}

// ---------------------------------------------------------------------------
// Building it
// ---------------------------------------------------------------------------

/// A year of one main, whole. The first read takes subjects; the next adds the files.
#[derive(Clone, Default)]
struct Log {
    tip: String,
    files: bool,
    rows: Arc<Vec<Row>>,
}

#[derive(Clone, Default)]
pub(crate) struct Row {
    commit: Commit,
    /// Cards and pull requests its message names.
    refs: String,
    paths: String,
}

type Logs = HashMap<String, Log>;
static LOGS: LazyLock<tokio::sync::Mutex<Logs>> = LazyLock::new(Default::default);
static INDEX: LazyLock<Mutex<Option<Arc<Index>>>> = LazyLock::new(Default::default);
static BUILD: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

const FORMAT: &str = "--format=%x1e%H%x1f%ct%x1f%an%x1f%(trailers:key=Amux-Session,valueonly,separator=%x2C)%x1f%(trailers:key=Amux-Request,valueonly,separator=%x2C)%x1f%(trailers:key=Amux-Trace,valueonly,separator=%x2C)%x1f%(trailers:key=Amux-Conversation,valueonly,separator=%x2C)%x1f%s%x1f%b%x1f";

/// Records of [`FORMAT`], each with its files when `--name-only` was asked for.
fn parse(text: &str) -> Vec<Row> {
    static REFS: LazyLock<Option<regex::Regex>> = LazyLock::new(|| regex::Regex::new(r"#\d{1,6}\b|\b[A-Z][A-Z0-9]{1,9}-\d{1,6}\b").ok());
    text.split('\u{1e}').filter_map(|rec| {
        let mut f = rec.splitn(10, '\u{1f}');
        let head: Vec<&str> = f.by_ref().take(8).collect();
        if head.len() < 8 {
            return None;
        }
        let (body, paths) = (f.next().unwrap_or(""), f.next().unwrap_or(""));
        let commit = data::parse_log(&head.join("\u{1f}")).pop()?;
        let mut seen = BTreeSet::new();
        if let Some(re) = REFS.as_ref() {
            seen.extend(re.find_iter(head[7]).chain(re.find_iter(body)).map(|m| m.as_str()).filter(|m| !m.starts_with("MSG-")).take(20));
        }
        // "PR 132" is how people say "#132".
        let refs = seen.iter().map(|r| r.strip_prefix('#').map_or(r.to_string(), |n| format!("{r} pr {n} pr{n}"))).collect::<Vec<_>>().join(" ");
        let paths = paths.lines().map(str::trim).filter(|l| !l.is_empty()).take(60).collect::<Vec<_>>().join(" ");
        Some(Row { commit, refs, paths })
    }).collect()
}

/// This main's year, read once and then only what is new.
async fn log_of(repo: &Repo, files: bool) -> Result<Log, String> {
    use crate::fanout_workspace::git;
    let old = LOGS.lock().await.get(&repo.git_dir).cloned().unwrap_or_default();
    if old.tip == repo.tip && (old.files || !files) {
        return Ok(old);
    }
    let files = files || old.files;
    let since = format!("--since={} days ago", data::CALENDAR_DAYS + 7);
    let mut args = vec!["log", FORMAT, since.as_str()];
    if files {
        args.push("--name-only");
    }
    let onward = !old.tip.is_empty() && old.files == files && git(&repo.git_dir, &["merge-base", "--is-ancestor", &old.tip, &repo.tip]).await.is_ok();
    let range = if onward { format!("{}..{}", old.tip, repo.tip) } else { repo.tip.clone() };
    args.push(&range);
    let mut rows = parse(&git(&repo.git_dir, &args).await?);
    if onward {
        rows.extend(old.rows.iter().cloned());
    }
    let log = Log { tip: repo.tip.clone(), files, rows: Arc::new(rows) };
    LOGS.lock().await.insert(repo.git_dir.clone(), log.clone());
    Ok(log)
}

/// "place 3 of 7" as people say it.
fn ordinal(text: &str) -> String {
    static PLACE: LazyLock<Option<regex::Regex>> = LazyLock::new(|| regex::Regex::new(r"place (\d+) of (\d+)").ok());
    let Some(re) = PLACE.as_ref() else { return text.to_string() };
    re.replace(text, |c: &regex::Captures| {
        let n: usize = c[1].parse().unwrap_or(0);
        let end = match (n % 100, n % 10) { (11..=13, _) => "th", (_, 1) => "st", (_, 2) => "nd", (_, 3) => "rd", _ => "th" };
        format!("{n}{end} of {}", &c[2])
    }).into_owned()
}

/// Where a land in flight or stopped sits: `(stage, words)`.
fn sits(row: &Value, receipt: Option<&Receipt>) -> (usize, String) {
    let waits = ordinal(row["waiting_plain"].as_str().or(row["waiting_for"].as_str()).unwrap_or(""));
    if row["state"] == json!("failed") {
        let r = receipt.filter(|r| !r.pass);
        let many = |n: usize, one: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") };
        let mut why: Vec<String> = Vec::new();
        for b in r.map(|r| r.blocked_by.as_slice()).unwrap_or(&[]) {
            why.push(match (b.as_str(), r) {
                ("review", Some(r)) if r.review_findings > 0 => format!("review found {}", many(r.review_findings, "problem")),
                ("owner", _) => "it waits for your approval".into(),
                (_, Some(r)) if !r.failing.is_empty() && b != "review" => format!("{} failed, first {}", many(r.failing.len(), "test"), r.failing[0].chars().take(90).collect::<String>()),
                _ => format!("stopped by {b}"),
            });
        }
        why.dedup();
        return (STOPPED, if why.is_empty() { waits.strip_prefix("Stopped by ").map_or_else(|| format!("Stopped: {waits}"), |by| format!("Refused by {by}")) } else { format!("Refused: {}", why.join(", and ")) });
    }
    if row["idle"] == json!(true) && !waits.is_empty() && !waits.starts_with("its check") {
        let stage = if row["stage"] == json!("push") { 5 } else { 2 };
        return (stage, format!("Waiting for {waits}"));
    }
    match row["stage"].as_str().unwrap_or("") {
        "queued" => (2, "In line for the land gate".into()),
        "review" => (4, "Being reviewed".into()),
        "push" => (5, "Merging to main".into()),
        "build" => (DEPLOY, "On main, deploying".into()),
        "pool" => (3, "Being checked on a runner".into()),
        _ => (3, "In the land gate".into()),
    }
}

/// Everything a build reads, so the joining is one function a test can call.
#[derive(Default)]
pub(crate) struct Inputs {
    pub home: PathBuf,
    pub now: i64,
    pub workers: Workers,
    pub logs: Vec<(Arc<Repo>, Arc<Vec<Row>>, bool)>,
    pub deploys: Vec<data::Deploy>,
    pub receipts: Vec<Receipt>,
    pub runner_of: Value,
    pub open: Vec<Value>,
    pub asked: Vec<trail::Asked>,
    pub apps: Vec<Value>,
    /// sha -> patch-id, for the commits whose checks are matched by patch.
    pub patches: HashMap<String, String>,
    /// Workers and people who reviewed a change, by patch-id and by commit.
    pub reviewers: HashMap<String, BTreeSet<String>>,
}

pub(crate) fn build(i: Inputs) -> Index {
    let mut out = Index { home: i.home, at: i.now as f64, files: i.logs.iter().all(|l| l.2), ..Default::default() };
    let w = &i.workers;
    let mut by_trace: HashMap<&str, String> = HashMap::new();
    for a in &i.asked {
        let id = format!("MSG-{}", a.id);
        if !a.trace.is_empty() {
            by_trace.insert(a.trace.as_str(), id.clone());
        }
        let task = a.card.as_ref().map(|c| format!("{} {}", c["title"].as_str().unwrap_or(""), c["id"].as_str().unwrap_or(""))).unwrap_or_default();
        out.said.insert(id, Said { worker: w.current(&a.worker).to_string(), text: a.text.clone(), at: a.at, by: a.by.clone(), task });
    }
    // A change's checks, by who and what: the sha a rebase left behind is only written there.
    let mut checked: HashMap<(&str, &str), Vec<&Receipt>> = HashMap::new();
    for r in i.receipts.iter().filter(|r| !r.subject.is_empty()) {
        checked.entry((w.current(&r.worker), r.subject.as_str())).or_default().push(r);
    }
    let mut judged: HashMap<&str, Vec<&Receipt>> = HashMap::new();
    for r in &i.receipts {
        for p in &r.patches {
            judged.entry(p.as_str()).or_default().push(r);
        }
    }
    // A change's checks: every receipt that names its patch, or its title and worker. Newest first.
    let tries_of = |worker: &str, subject: &str, patch: Option<&String>| -> Vec<&Receipt> {
        let mut v: Vec<&Receipt> = patch.and_then(|p| judged.get(p.as_str())).into_iter().flatten().chain(checked.get(&(worker, subject)).into_iter().flatten()).copied().collect();
        v.sort_by_key(|r| (Reverse(r.at), r.id.as_str()));
        v.dedup_by_key(|r| r.id.as_str());
        v
    };
    let mut used: HashSet<String> = HashSet::new();
    let said = std::mem::take(&mut out.said);

    let words = |d: &mut Doc, sha: &str, requests: &[String], refs: &str, paths: &str, more_ids: &str, more_errors: &str, tries: &[&Receipt], deploy: &str| {
        let mut parts: [String; ELSEWHERE + 1] = Default::default();
        parts[0] = d.subject.clone();
        parts[1] = [d.id.as_str(), sha, more_ids].into_iter().map(str::to_string).chain(requests.iter().cloned()).chain(tries.iter().flat_map(|r| [r.head.clone(), r.id.clone()])).collect::<Vec<_>>().join(" ");
        for m in requests {
            let Some(s) = said.get(m) else { continue };
            let at = if s.worker == d.worker { 2 } else { ELSEWHERE };
            parts[at].push_str(&s.text);
            parts[at].push(' ');
            if at == 2 {
                parts[3].push_str(&s.task);
                parts[3].push(' ');
            }
            if d.by.is_empty() {
                d.by = s.by.clone();
            }
        }
        parts[4] = d.worker.clone();
        parts[5] = w.groups(&d.worker).join(" ");
        parts[6] = d.repo.clone();
        parts[7] = d.app.clone();
        parts[8] = refs.to_string();
        parts[9] = tries.iter().flat_map(|r| r.failing.iter().cloned()).collect::<BTreeSet<_>>().into_iter().take(60).collect::<Vec<_>>().join(" ");
        parts[10] = tries.iter().flat_map(|r| r.why.iter().cloned()).collect::<BTreeSet<_>>().into_iter().chain([more_errors.to_string()]).collect::<Vec<_>>().join(" ");
        parts[11] = tries.iter().filter_map(|r| r.run_url.clone()).chain([deploy.to_string()]).collect::<Vec<_>>().join(" ");
        parts[12] = d.reviewer.clone();
        parts[FILE] = paths.to_string();
        d.keys = requests.iter().cloned().chain(tries.iter().map(|r| r.id.clone())).collect();
        d.fill(parts);
    };
    let ran = |r: &Receipt| r.run_url.as_deref().and_then(data::run_id).and_then(|id| i.runner_of[id].as_str()).map(data::place_of).unwrap_or(if r.pool_run_secs.is_some() { "unknown" } else { "local" });

    // In flight and stopped: the page's own rows.
    let mut shas: HashSet<&str> = HashSet::new();
    for r in &i.open {
        let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
        let (worker, subject) = (s("worker"), s("subject"));
        let mut tries = tries_of(&worker, &subject, None);
        // The receipt this very refusal wrote leads, whatever its title says.
        if let Some(id) = r["receipt"]["id"].as_str() {
            tries.extend(i.receipts.iter().filter(|x| x.id == id && !tries.iter().any(|t| t.id == x.id)).collect::<Vec<_>>());
            tries.sort_by_key(|x| (x.id != id, Reverse(x.at)));
        }
        let (stage, say) = sits(r, tries.first().copied());
        let mut requests: Vec<String> = r["requests"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(str::to_string)).collect();
        if let Some(m) = r["trace"].as_str().filter(|_| requests.is_empty()).and_then(|t| by_trace.get(t)) {
            requests.push(m.clone());
        }
        used.extend(requests.iter().cloned());
        if let Some(sha) = r["sha"].as_str() {
            shas.insert(sha);
        }
        let since = r["since"].as_i64().unwrap_or(i.now);
        let mut d = Doc {
            id: s("id"), kind: "change", worker, repo: s("repo"), sha: s("sha"), subject, stage, say, since,
            tense: if stage == STOPPED { "at" } else { "for" }, idle: r["idle"] == json!(true) && stage != STOPPED, stuck: page::stuck(r),
            on_you: r["waiting_on"]["kind"] == json!("person"), failed_at: (stage == STOPPED).then_some(since),
            reviewer: r["reviews"].as_array().into_iter().flatten().filter_map(|v| v["reviewer"]["name"].as_str()).filter(|n| !w.by_name.get(*n).is_some_and(|x| x.isolated)).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(" "),
            place: r["stages"].as_array().into_iter().flatten().rev().find(|s| matches!(s["state"].as_str(), Some("active" | "failed"))).and_then(|s| s["where"].as_str()).map(|p| page::PLACES.iter().find(|x| **x == p).copied().unwrap_or("unknown")).unwrap_or(""),
            checked: tries.iter().any(|t| t.pass), reviewed: tries.iter().any(|t| t.review == Some(true)), committed: r["committed_at"].as_i64(),
            trail: Some(json!({"track": r["track"], "landed_at": r["landed_at"], "live_at": r["live_at"]})), ..Default::default()
        };
        let sha = d.sha.clone();
        words(&mut d, &sha, &requests, "", "", r["run_url"].as_str().unwrap_or(""), r["waiting_for"].as_str().filter(|_| stage == STOPPED).unwrap_or(""), &tries, "");
        out.docs.push(d);
    }

    // Everything on main.
    for (repo, rows, _) in &i.logs {
        let times = data::live_times(&repo.marks, &i.deploys);
        let at: HashMap<u64, Live> = times.map(|t| repo.marks.iter().map(|m| m.key).zip(t).collect()).unwrap_or_default();
        let ships = !at.is_empty();
        let by_time: HashMap<i64, &str> = i.deploys.iter().map(|d| (d.at, d.sha.as_str())).collect();
        for row in rows.iter().filter(|r| !shas.contains(r.commit.sha.as_str())) {
            let c = &row.commit;
            let worker = w.current(&c.worker).to_string();
            let tries = tries_of(&worker, &c.subject, i.patches.get(&c.sha));
            let live = at.get(&data::sha_key(&c.sha)).copied();
            let (stage, say, tense, since, deploy) = match live {
                Some(Live::At(t)) => (LIVE, "Live", "since", t, by_time.get(&t).copied().unwrap_or("")),
                Some(Live::Before) => (LIVE, "Live, before deploys were recorded. Landed", "at", c.ts, ""),
                Some(Live::NotYet) => (DEPLOY, "On main, deploying", "for", c.ts, ""),
                None if ships => (LANDED, "On main", "since", c.ts, ""),
                None => (LANDED, "On main, deploy not recorded here. Landed", "at", c.ts, ""),
            };
            let mut requests = c.requests.clone();
            if let Some(m) = by_trace.get(c.trace.as_str()).filter(|_| requests.is_empty() && !c.trace.is_empty()) {
                requests.push(m.clone());
            }
            used.extend(requests.iter().cloned());
            out.from = Some(out.from.map_or(c.ts, |f| f.min(c.ts)));
            let last = tries.first();
            let mut d = Doc {
                id: format!("commit/{}", c.sha), kind: "change", worker, repo: repo.name.clone(), sha: c.sha.clone(), subject: c.subject.clone(), stage, say: say.into(), tense, since,
                reviewer: tries.iter().any(|t| t.review.is_some()).then_some("land-review").into_iter()
                    .chain([i.patches.get(&c.sha), Some(&c.sha)].into_iter().flatten().filter_map(|k| i.reviewers.get(k)).flatten().map(|n| w.current(n))).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(" "), place: last.map_or("", |r| ran(r)),
                checked: tries.iter().any(|t| t.pass), reviewed: tries.iter().any(|t| t.review == Some(true)), committed: Some(c.ts), ..Default::default()
            };
            words(&mut d, &c.sha, &requests, &row.refs, &row.paths, "", "", &tries, deploy);
            out.docs.push(d);
        }
    }
    out.n[0] = out.docs.len();

    // App releases, which land on no main read here.
    for a in &i.apps {
        let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
        let (state, at) = (s("state"), a["finished_at"].as_i64().or(a["created_at"].as_i64()).unwrap_or(0));
        let (stage, say, tense) = match state.as_str() {
            "live" => (LIVE, "Live as an App".to_string(), "since"),
            "active" => (if s("stage") == "queued" { 2 } else { 3 }, format!("Releasing the App: {}", s("stage")), "for"),
            "failed" | "interrupted" | "rolled_back" => (STOPPED, format!("App release {}: {}", state.replace('_', " "), s("error").chars().take(120).collect::<String>()), "at"),
            _ => (LANDED, format!("App release {state}"), "at"),
        };
        let mut d = Doc {
            id: format!("app/{}", s("id")), kind: "app", worker: w.current(s("requested_by").trim_start_matches("worker:")).to_string(), repo: s("repo"), sha: s("sha"),
            subject: if s("subject").is_empty() { format!("Release of {}", s("app")) } else { s("subject") }, app: s("app"), stage, say, tense, since: at,
            failed_at: (stage == STOPPED).then_some(at), committed: None, ..Default::default()
        };
        let requests: Vec<String> = data::request_ids(&s("request"));
        let sha = d.sha.clone();
        words(&mut d, &sha, &requests, "", "", "", &s("error"), &[], "");
        used.extend(requests);
        out.docs.push(d);
    }
    out.n[2] = i.apps.len();

    // What was asked and has no change.
    for a in &i.asked {
        let id = format!("MSG-{}", a.id);
        out.n[1] += 1;
        if used.contains(&id) {
            continue;
        }
        let tasks = usize::from(a.card.is_some() || a.titled);
        let (state, why) = trail::standing(a, tasks, &[]);
        let old = i.now - a.at > FRESH_ASK_S;
        let (stage, say) = match state {
            "Waiting on you" => (WORKING, "Waiting on you: its card asks you something".to_string()),
            "Answered" => (ANSWERED, "Answered, no change needed".into()),
            "Closed" => (ANSWERED, format!("Closed: {}", why.chars().take(120).collect::<String>())),
            "Live" => (LIVE, "Live".into()),
            "On main" => (LANDED, "On main".into()),
            _ if old => (QUIET, "Asked, no change recorded".into()),
            "In progress" => (WORKING, "In progress: a task, no commit yet".into()),
            _ => (ASKED, if a.queued { "Asked, not started: in the worker's queue".into() } else { "Asked, not started".to_string() }),
        };
        let mut d = Doc {
            id: id.clone(), kind: "message", worker: w.current(&a.worker).to_string(), subject: a.text.clone(), by: a.by.clone(), stage, say, since: a.at,
            tense: if stage <= WORKING { "for" } else { "at" }, idle: stage == ASKED, on_you: state == "Waiting on you", ..Default::default()
        };
        words(&mut d, "", std::slice::from_ref(&id), "", "", "", "", &[], "");
        out.docs.push(d);
    }
    out.said = said;
    out
}

/// Read everything and publish a new index: subjects first, then the file paths when they are new.
async fn refresh(state: AppState, home: PathBuf) {
    let Ok(_one) = BUILD.try_lock() else { return };
    let began = Instant::now();
    let now = crate::config::now_f64() as i64;
    let h = home.clone();
    let Ok((workers, receipts, deploys, keys, gh)) = tokio::task::spawn_blocking(move || {
        (data::read_workers(&h), data::read_receipts(&h, page::RECEIPT_DAYS).unwrap_or_default(), data::read_deploys(&h).unwrap_or_default(), data::read_logs(&h).keys(), data::github_now(&h)["runner_of"].clone())
    }).await else {
        tracing::error!(measured = false, n_considered = 0, verdict = "pipelines_search_unbuilt", "the records behind the Pipelines search could not be read, so it keeps its last index");
        return;
    };
    let Some(history) = data::history(&home, &workers, keys).await else {
        tracing::debug!(measured = false, n_considered = 0, verdict = "pipelines_search_waits_for_history", "the search index waits for the first read of main");
        return;
    };
    let (open, asked, apps) = tokio::join!(page::open_rows(state.clone()), said(&state, now), apps(&state));
    let mut why = Vec::new();
    let open = open.unwrap_or_else(|| { why.push("lands in flight could not be read"); Vec::new() });
    let (asked, pending) = asked.unwrap_or_else(|e| { tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_search_messages_unread", "messages are missing from the Pipelines search"); why.push("messages could not be read"); (Vec::new(), 0) });
    let answered = (pending > 0).then(|| format!("whether a message was answered is still being worked out for {pending} worker(s), so some of \"not started\" may be answered"));
    let apps = apps.unwrap_or_else(|e| { tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_search_apps_unread", "App releases are missing from the Pipelines search"); why.push("App releases could not be read"); Vec::new() });
    let patches: HashMap<String, String> = history.repos.iter().flat_map(|r| &r.recent).filter_map(|c| Some((c.sha.clone(), data::patch_of(&c.sha)?))).collect();
    let reviewers = super::pipelines_reviews::names(&state).await.unwrap_or_else(|e| { tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_search_reviews_unread", "reviews are missing from the Pipelines search"); why.push("reviews could not be read"); HashMap::new() });
    let had_files = current(&home).is_some_and(|x| x.files);
    let passes: &[bool] = if had_files { &[true] } else { &[false, true] };
    for &files in passes {
        let mut logs = Vec::new();
        for r in &history.repos {
            match log_of(r, files).await {
                Ok(l) => logs.push((r.clone(), l.rows.clone(), l.files)),
                Err(e) => { tracing::warn!(repo = %r.name, error = %e, measured = false, n_considered = 0, verdict = "pipelines_search_log_unread", "one repository is missing from the Pipelines search"); why.push("a repository's history could not be read"); }
            }
        }
        let i = Inputs { home: home.clone(), now, workers: workers.clone(), logs, deploys: deploys.clone(), receipts: receipts.clone(), runner_of: gh.clone(), open: open.clone(), asked: asked.clone(), apps: apps.clone(), patches: patches.clone(), reviewers: reviewers.clone() };
        let mut x = match tokio::task::spawn_blocking(move || build(i)).await {
            Ok(x) => x,
            Err(e) => {
                tracing::error!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_search_unbuilt", "the Pipelines search index was not built, so it keeps its last one");
                return;
            }
        };
        x.why = Some(why.iter().map(|w| w.to_string()).chain(answered.clone()).collect::<Vec<_>>().join(", ")).filter(|w| !w.is_empty());
        x.secs = began.elapsed().as_secs_f64();
        tracing::info!(target: "amux::pipelines", docs = x.docs.len(), files, secs = x.secs, measured = x.why.is_none(), n_considered = x.docs.len(), verdict = "pipelines_search_indexed", "the Pipelines search index was built");
        if let Ok(mut slot) = INDEX.lock() {
            *slot = Some(Arc::new(x));
        }
    }
}

/// Every message a person sent, with its card, and what the request ledger says of the recent ones.
async fn said(state: &AppState, now: i64) -> anyhow::Result<(Vec<trail::Asked>, usize)> {
    let mut all = trail::asked(state, 0, 40_000, 1200, true).await?;
    let recent: HashSet<String> = all.iter().filter(|a| now - a.at <= FRESH_ASK_S).map(|a| a.worker.clone()).collect();
    let mut ledger: HashMap<String, (String, String)> = HashMap::new();
    let mut pending = 0;
    for w in &recent {
        let v = super::sessions_legacy::owner_requests_one(state, w.clone(), 7.0);
        pending += usize::from(v["computing"] == json!(true));
        ledger.extend(v["requests"].as_array().into_iter().flatten().filter_map(|r| {
            let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
            Some((r["id"].as_str()?.to_string(), (s("status"), s("evidence"))))
        }));
    }
    let titled: HashSet<String> = tokio::task::spawn_blocking(move || recent.into_iter().filter(|w| super::session_verbs::load_meta(w).contains_key("task_summary")).collect()).await.unwrap_or_default();
    for a in &mut all {
        a.ledger = ledger.remove(&format!("MSG-{}", a.id));
        a.titled = a.newest && titled.contains(&a.worker) && now - a.at <= FRESH_ASK_S
            && trail::title_task(&super::session_verbs::load_meta(&a.worker), a.at, true).is_some();
    }
    Ok((all, pending))
}

async fn apps(state: &AppState) -> anyhow::Result<Vec<Value>> {
    state.store.read_async(|c| {
        let mut st = c.prepare("SELECT id, app, repo, sha, subject, requested_by, request, state, stage, error, created_at, finished_at FROM app_releases ORDER BY created_at DESC LIMIT 5000")?;
        let v = st.query_map([], |r| {
            Ok(json!({"id": r.get::<_, String>(0)?, "app": r.get::<_, String>(1)?, "repo": r.get::<_, String>(2)?, "sha": r.get::<_, String>(3)?, "subject": r.get::<_, String>(4)?, "requested_by": r.get::<_, String>(5)?,
                "request": r.get::<_, String>(6)?, "state": r.get::<_, String>(7)?, "stage": r.get::<_, String>(8)?, "error": r.get::<_, String>(9)?, "created_at": r.get::<_, i64>(10)?, "finished_at": r.get::<_, Option<i64>>(11)?}))
        })?.collect::<Result<Vec<_>, _>>()?;
        Ok(v)
    }).await
}

fn current(home: &Path) -> Option<Arc<Index>> {
    INDEX.lock().ok().and_then(|x| x.clone()).filter(|x| x.home == home)
}

// ---------------------------------------------------------------------------
// Asking it
// ---------------------------------------------------------------------------

/// The forms a filter is typed in, with what each narrows.
const KEYS: [(&str, &str); 21] = [
    ("in", "what the words matched: title, message, worker, file or other"),
    ("landed", "on main since: today, 24h, 7d"),
    ("stage", "where it sits"), ("worker", "the worker"), ("group", "a group"), ("repo", "a repository"), ("by", "who asked"), ("reviewer", "who reviewed"), ("priority", "first, high, normal or low"),
    ("where", "where its checks ran"), ("since", "from a time: today, 24h, 7d or 2026-12-01"), ("before", "up to a time"), ("older", "in one place longer than: 30m, 6h, 2d"), ("is", "stuck, failed or waiting-on-me"),
    ("app", "an App"), ("pr", "a pull request"), ("file", "a file path"), ("check", "a failing test"), ("error", "why it was refused"), ("msg", "a message id"), ("sha", "a commit"),
];

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Ask {
    /// Free words and "quoted phrases", lower case.
    pub words: Vec<String>,
    /// `(key, value)`, lower case.
    pub filters: Vec<(String, String)>,
    /// Typed like a filter, and not one.
    pub unknown: Vec<String>,
}

/// `worker:amux-cloud stage:waiting older:30m "a phrase" words`. A colon in anything that is not a
/// known key (a file and line, `fix:`) is part of the word.
pub(crate) fn parse_ask(q: &str) -> Ask {
    let mut out = Ask::default();
    let mut toks: Vec<String> = vec![String::new()];
    let mut quoted = false;
    for ch in q.chars().take(400) {
        match ch {
            '"' | '\u{201c}' | '\u{201d}' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => toks.push(String::new()),
            c => { if let Some(t) = toks.last_mut() { t.extend(c.to_lowercase()); } }
        }
    }
    for t in toks.into_iter().filter(|t| !t.trim().is_empty()).take(16) {
        match t.split_once(':') {
            Some((k, v)) if KEYS.iter().any(|(x, _)| *x == k) => {
                if !v.is_empty() {
                    out.filters.push((k.to_string(), v.trim().to_string()));
                }
            }
            Some((k, v)) if !v.is_empty() && !v.starts_with('/') && k.len() > 2 && k.bytes().all(|b| b.is_ascii_alphabetic()) && ["from", "after", "status", "state", "author", "branch", "test"].contains(&k) => out.unknown.push(t.clone()),
            _ => out.words.push(t),
        }
    }
    out
}

/// "30m", "6h", "2d" in seconds.
fn span(v: &str) -> Option<i64> {
    let n: i64 = v.trim_end_matches(|c: char| c.is_ascii_alphabetic()).parse().ok()?;
    Some(n * match v.chars().last()? { 'm' => 60, 'h' => 3600, 'd' => 86400, 'w' => 7 * 86400, _ => return None })
}

/// Times are worked out once for a search, not once for each thing: `@` and the second.
fn settle(f: Vec<(String, String)>, now: i64) -> Vec<(String, String)> {
    f.into_iter().map(|(k, v)| {
        let at = if matches!(k.as_str(), "since" | "before" | "landed") { moment(&v, now) } else { None };
        (k, at.map_or(v, |t| format!("@{t}")))
    }).collect()
}

/// A time: a span back from now, today, or a date here.
fn moment(v: &str, now: i64) -> Option<i64> {
    if let Some(t) = v.strip_prefix('@') {
        return t.parse().ok();
    }
    if v == "today" {
        return Some(page::midnight(chrono::Local::now().date_naive()));
    }
    span(v).map(|s| now - s).or_else(|| chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d").ok().map(page::midnight))
}

/// Whether a thing passes one filter. Err names a value that is none.
fn passes(d: &Doc, k: &str, v: &str, x: &Look) -> Result<bool, String> {
    let bad = |why: &str| Err(format!("{k}:{v} is not understood: {why}"));
    Ok(match k {
        "stage" => match v {
            "waiting" => d.idle,
            "checking" => matches!(d.stage, 2 | 3),
            "merging" => d.stage == 5,
            "deploying" => d.stage == DEPLOY,
            "failed" => d.stage == STOPPED,
            _ => match STAGES.iter().position(|(s, _)| *s == v) { Some(i) => d.stage == i, None => return bad("the stages are waiting, asked, working, queued, checks, review, main, deploy, live, landed, stopped, answered") },
        },
        "worker" => if x.exact { d.worker.eq_ignore_ascii_case(v) } else { d.worker.to_ascii_lowercase().contains(v) },
        "group" => d.part(5).split(' ').any(|g| g == v),
        "repo" => d.part(6).contains(v),
        "by" => { let by = d.by.to_ascii_lowercase(); if v == "me" || v == "you" { by == "owner" } else { by.contains(v) } }
        "reviewer" => d.part(12).contains(v),
        "priority" => priority::of(x.priority, d.keys.iter().map(String::as_str)).and_then(|(_, p)| p["state"].as_str()).unwrap_or("none") == v,
        "where" => match v { "gcp" => d.place == "gke", "here" | "mac" => d.place == "local", _ => d.place == v },
        "since" => match moment(v, x.now) { Some(t) => d.since >= t, None => return bad("use today, 24h, 7d or 2026-12-01") },
        "before" => match moment(v, x.now) { Some(t) => d.since < t, None => return bad("use 24h, 7d or 2026-12-01") },
        // Only what is still somewhere can be there too long.
        "older" => match span(v) { Some(s) => d.tense == "for" && x.now - d.since >= s, None => return bad("use 30m, 6h or 2d") },
        "landed" => match moment(v, x.now) { Some(t) => (DEPLOY..=LANDED).contains(&d.stage) && d.committed.is_some_and(|c| c >= t), None => return bad("use today, 24h or 7d") },
        "is" => match v {
            // What the Upcoming and Released lists hold, by the same rule (pipelines.rs `wants_state`).
            "upcoming" => d.kind == "change" && ((2..=DEPLOY).contains(&d.stage) || d.failed_at.is_some_and(|t| x.now - t < page::STOPPED_STAYS_S)),
            "released" => d.kind == "change" && matches!(d.stage, LIVE | LANDED),
            "change" => d.kind == "change",
            "stuck" => d.stuck, "failed" | "stopped" => d.failed_at.is_some(), "waiting-on-me" | "on-me" => d.on_you, "live" => d.stage == LIVE, _ => return bad("it is stuck, failed or waiting-on-me") },
        "app" => d.part(7).contains(v) || d.part(FILE).contains(&format!("apps/{v}")),
        "pr" => d.part(8).split(' ').any(|r| r.strip_prefix('#') == Some(v.trim_start_matches('#'))),
        "file" => d.part(FILE).contains(v),
        "check" => d.part(9).contains(v),
        "error" => d.part(10).contains(v),
        "msg" => d.part(1).split(' ').any(|m| m.strip_prefix("msg-") == Some(v.trim_start_matches("msg-"))),
        // Which part the words matched is known where they are looked for (`search`).
        "in" => if WAYS.iter().any(|(w, _)| *w == v) { true } else { return bad("the parts are title, message, worker, file and other") },
        "sha" => d.part(1).split(' ').any(|s| s.trim_start_matches("commit/").starts_with(v)),
        _ => true,
    })
}

/// What one change has one of, or is asked for by one of. Two of these typed mean either, since
/// both would never match: `worker:a worker:b`, `in:title in:message`. Two files, failing checks or
/// reasons mean both, and so do two times and two `is:`.
const EITHER: [&str; 13] = ["in", "stage", "worker", "group", "repo", "by", "reviewer", "priority", "where", "app", "pr", "msg", "sha"];

/// Whether a thing passes what was typed, and all that the page it is on holds the search to:
/// typing another worker on a worker's page widens nothing.
fn fits(d: &Doc, (typed, held): (&[Pair], &[Pair]), x: &Look, say: &mut dyn FnMut(String)) -> bool {
    let mut ok = |k: &str, v: &str| passes(d, k, v, x).unwrap_or_else(|e| { say(e); false });
    typed.iter().enumerate().all(|(i, (k, v))| {
        if !EITHER.contains(&k.as_str()) {
            return ok(k, v);
        }
        // Judged once, at the first of them.
        typed[..i].iter().any(|(p, _)| p == k) || typed[i..].iter().filter(|(p, _)| p == k).fold(false, |had, (k, v)| ok(k, v) || had)
    }) && held.iter().all(|(k, v)| ok(k, v))
}

struct Look<'a> {
    now: i64,
    exact: bool,
    priority: &'a Map<String, Value>,
}

/// One word, ready to be looked for in many texts.
struct Word {
    text: String,
    find: regex::Regex,
}

/// How well a thing matches one word: the part it is in, and whether it starts a word there.
fn hit(d: &Doc, w: &Word, end: usize) -> Option<(i32, usize)> {
    let m = w.find.find(d.text.get(..end)?)?;
    let part = d.part_at(m.start());
    let b = d.text.as_bytes();
    let (starts, ends) = (m.start() == 0 || !b[m.start() - 1].is_ascii_alphanumeric(), m.end() >= b.len() || !b[m.end()].is_ascii_alphanumeric());
    let weight = [60, 90, 55, 50, 52, 30, 30, 50, 60, 35, 35, 50, 25, 15, 12][part.min(ELSEWHERE)];
    Some((weight + i32::from(starts) * 15 + i32::from(starts && ends) * 25, part))
}

/// The words around a match, from the words as they were written where they are kept. `whole` as in
/// `shown`: without it, only what was said to the change's own worker may be quoted.
fn snippet(d: &Doc, x: &Index, w: &Word, part: usize, whole: bool) -> Option<Value> {
    let kept: String;
    let mut msg = Value::Null;
    let whole: &str = match part {
        // On the row already, so its name is enough.
        0 | 4 | 5 | 6 => return Some(json!({"in": PARTS[part].1, "text": ""})),
        2 | ELSEWHERE => {
            let (k, s) = d.keys.iter().filter_map(|k| Some((k, x.said.get(k)?))).filter(|(_, s)| whole || s.worker == d.worker).find(|(_, s)| s.text.to_ascii_lowercase().contains(&w.text))?;
            msg = json!(k);
            kept = s.text.clone();
            &kept
        }
        _ => d.part(part),
    };
    let low = whole.to_ascii_lowercase();
    let at = low.find(&w.text)?;
    let from = whole[..at].char_indices().rev().nth(50).map_or(0, |(i, _)| i);
    let to = whole[at..].char_indices().nth(w.text.chars().count() + 90).map_or(whole.len(), |(i, _)| at + i);
    let cut = |i: usize| (0..=i).rev().find(|j| whole.is_char_boundary(*j)).unwrap_or(0);
    let text = whole[cut(from)..cut(to)].split_whitespace().collect::<Vec<_>>().join(" ");
    Some(json!({"msg": msg, "in": PARTS.get(part).map_or("your message", |p| p.1), "text": format!("{}{text}{}", if from > 0 { "\u{2026}" } else { "" }, if to < whole.len() { "\u{2026}" } else { "" })}))
}

fn shown(d: &Doc, x: &Index, words: &[Word], end: usize, set: &Map<String, Value>, whole: bool, now: i64) -> Value {
    let mut why = Vec::new();
    for w in words {
        if let Some((_, part)) = hit(d, w, end) {
            if let Some(s) = snippet(d, x, w, part, whole).filter(|s| !why.contains(s)) {
                why.push(s);
            }
        }
    }
    let messages: Vec<Value> = d.keys.iter().filter_map(|k| Some((k, x.said.get(k)?))).filter(|(_, s)| whole || s.worker == d.worker)
        .map(|(k, s)| json!({"id": k, "text": s.text.chars().take(160).collect::<String>(), "at": s.at, "from": s.by, "to": s.worker})).take(4).collect();
    let tasks = usize::from(d.keys.iter().filter_map(|k| x.said.get(k)).any(|s| !s.task.trim().is_empty()));
    let sha = if d.sha.is_empty() { Value::Null } else { json!(d.sha) };
    let steps = if d.kind == "message" {
        let s = |n: &str, st: &str| json!({"name": n, "state": st, "at": Value::Null});
        let task = if tasks > 0 || d.stage == WORKING { "active" } else if d.stage == ASKED { "todo" } else { "gap" };
        let rest = if d.stage >= ANSWERED { "skipped" } else { "todo" };
        let mut v = vec![json!({"name": "message", "state": "done", "n": 1, "at": d.since}), json!({"name": "task", "state": task, "n": tasks})];
        v.extend(["commit", "checks", "review", "main", "deploy", "live"].map(|n| s(n, rest)));
        v
    } else {
        // Only what a record says: a commit with no receipt has gaps where its checks would be.
        let t = |n: &str, st: &str| json!({"name": n, "state": st, "secs": Value::Null});
        let (deploy, live) = match d.stage { LIVE => ("done", "done"), DEPLOY => ("active", "todo"), _ => ("unmeasured", "unmeasured") };
        let track = d.trail.as_ref().map(|t| t["track"].clone()).unwrap_or_else(|| json!([t("checked", if d.checked { "done" } else { "unmeasured" }), t("reviewed", if d.reviewed { "done" } else { "unmeasured" }), t("merging", "done"), t("deploying", deploy), t("live", live)]));
        trail::of_release(&json!({"messages": messages, "tasks": vec![json!({}); tasks], "sha": sha, "committed_at": d.committed, "track": track,
            "landed_at": if d.stage >= DEPLOY && d.stage <= LANDED { json!(d.committed) } else { Value::Null }, "live_at": if d.stage == LIVE && d.tense == "since" { json!(d.since) } else { Value::Null }}))
    };
    json!({
        "id": d.id, "kind": d.kind, "subject": d.subject.chars().take(240).collect::<String>(), "worker": d.worker, "repo": d.repo, "sha": sha, "app": d.app,
        "stage": STAGES[d.stage].0, "say": d.say, "tense": d.tense, "since": d.since, "elapsed_s": (now - d.since).max(0), "stuck": d.stuck,
        "state": match d.stage { LIVE => "live", LANDED => "landed", STOPPED => "failed", _ => "active" },
        "trail": steps, "messages": messages, "requests": d.keys.iter().filter(|k| k.starts_with("MSG-")).collect::<Vec<_>>(), "matched": why, "priority": priority::shown(set, d.keys.iter().map(String::as_str)),
    })
}

/// Every place a thing can sit, for a picker, and `waiting`, which is any of them with nothing
/// running. With `n`, how many are in each; waiting is counted in the others, so it has none.
fn stages(n: Option<&dyn Fn(usize) -> usize>) -> Value {
    let all = STAGES.iter().enumerate().map(|(i, (s, l))| json!({"stage": s, "label": l, "n": n.map(|n| n(i))}));
    std::iter::once(json!({"stage": "waiting", "label": "Waiting for its turn", "n": Value::Null})).chain(all).collect()
}

/// The strip along the top: where things are now, each with the search that lists exactly them.
const STRIP: [(&str, &str); 7] = [("Asked", "stage:asked"), ("In progress", "stage:working"), ("Checks", "stage:checking"), ("Review", "stage:review"), ("Waiting to push", "stage:main"), ("Deploying", "stage:deploy"), ("Live today", "stage:live since:today")];
pub(crate) const GROUPS: [&str; 5] = ["stage", "worker", "group", "repo", "message"];

/// A filter's key and value.
type Pair = (String, String);
/// A group's place and name, and what is in it with how well each matched.
type Key = (usize, String);
type Hits<'a> = Vec<(i32, &'a Doc)>;

/// How the answer is laid out.
#[derive(Default)]
pub(crate) struct How {
    /// A group to show whole.
    pub open: String,
    /// A plain list of the best few, for Cmd-K.
    pub flat: Option<usize>,
    /// One of [`GROUPS`]; empty is by stage.
    pub by: String,
    /// best, nearest, waiting, newest or priority.
    pub sort: String,
    /// upcoming, released or change: the list this is another view of.
    pub base: String,
}

/// The searches that are always there, with what each types.
const SAVED: [(&str, &str); 3] = [("Stuck", "is:stuck"), ("Failed today", "is:failed since:today"), ("Waiting on me", "is:waiting-on-me")];

pub(crate) struct Who<'a> {
    pub viewer: &'a Viewer,
    pub workers: &'a Workers,
    pub priority: &'a Map<String, Value>,
}

/// Answer `q`, held to `fixed`, laid out as `how` says.
pub(crate) fn search(x: &Index, who: &Who, q: &str, fixed: &[(String, String)], how: &How, now: i64) -> Value {
    let ask = parse_ask(q);
    let whole = who.viewer.is_owner();
    let sees: HashMap<&str, bool> = x.docs.iter().map(|d| d.worker.as_str()).collect::<HashSet<_>>().into_iter().map(|w| (w, who.viewer.sees(who.workers, w))).collect();
    let mine: Vec<&Doc> = x.docs.iter().filter(|d| sees.get(d.worker.as_str()).copied().unwrap_or(false)).collect();
    let mut on_page = fixed.to_vec();
    if !how.base.is_empty() {
        on_page.push(("is".into(), how.base.clone()));
    }
    let (typed, on_page) = (settle(ask.filters.clone(), now), settle(on_page, now));
    let exact = typed.iter().chain(&on_page).filter(|(k, _)| k == "worker").all(|(_, v)| sees.iter().any(|(w, s)| *s && w.eq_ignore_ascii_case(v)));
    let look = Look { now, exact, priority: who.priority };
    let words: Vec<Word> = ask.words.iter().filter_map(|t| Some(Word { text: t.clone(), find: regex::Regex::new(&regex::escape(t)).ok()? })).collect();
    let end = |d: &Doc| if whole { d.text.len() } else { d.starts[ELSEWHERE] as usize };
    let mut errors: Vec<String> = Vec::new();
    let mut keep = |d: &Doc| fits(d, (&typed, &on_page), &look, &mut |e| if !errors.contains(&e) { errors.push(e) });
    // Words first when there are any: they cut the most.
    let mut found: Vec<(i32, &Doc)> = Vec::new();
    // Counted before `in:` narrows, so each count is what choosing it would list.
    let mut ways = [0usize; WAYS.len()];
    let only: Vec<&str> = ask.filters.iter().filter(|(k, _)| k == "in").map(|(_, v)| v.as_str()).collect();
    let empty = words.is_empty() && ask.filters.is_empty() && how.base.is_empty();
    if !empty {
        for d in &mine {
            // The least telling word decides how it matched: two words, one only in a path, is a path.
            let score = words.iter().try_fold((0, i32::MAX, 0), |(sum, low, part), w| hit(d, w, end(d)).map(|h| if h.0 < low { (sum + h.0, h.0, h.1) } else { (sum + h.0, low, part) }));
            let Some((score, _, part)) = score.filter(|_| keep(d)) else { continue };
            if !words.is_empty() {
                ways[way(part)] += 1;
                if !only.is_empty() && !only.contains(&WAYS[way(part)].0) {
                    continue;
                }
            }
            found.push((score, d));
        }
    }
    // Best match first; between equals, what waits longest, then the newest of what is done.
    let lead = |d: &Doc| priority::of(who.priority, d.keys.iter().map(String::as_str)).and_then(|(_, v)| priority::head_start(v["state"].as_str()?)).unwrap_or(0);
    let near = |d: &Doc| if d.stage <= DEPLOY { -(d.stage as i64) } else { 1 };
    let rank = |s: i32, d: &Doc| match how.sort.as_str() {
        "newest" => (0, -d.since, 0),
        "waiting" => (i64::from(d.tense != "for"), d.since, 0),
        "nearest" => (near(d), d.since, 0),
        "priority" => (-lead(d), near(d), d.since),
        _ => (-i64::from(s / 20), if d.tense == "for" { d.since } else { -d.since }, 0),
    };
    let row = |d: &Doc| shown(d, x, &words, end(d), who.priority, whole, now);
    let searched = json!({"changes": x.n[0], "messages": x.n[1], "app_releases": x.n[2], "from": x.from, "files": x.files, "checks_days": page::RECEIPT_DAYS, "age_s": (now - x.at as i64).max(0), "why_partial": x.why});
    let mut out = json!({
        "measured": true, "n_considered": mine.len(), "q": q, "total": found.len(), "searched": searched, "words": ask.words, "unknown": ask.unknown, "errors": errors,
        "suggest": suggest(q, &mine, who),
        // What the page offers to pick from, so it types none of these again.
        "keys": KEYS.map(|(k, _)| k), "parts": WAYS.map(|(k, name)| json!({"in": k, "name": name})), "stages": stages(None),
        "ways": WAYS.iter().zip(ways).filter(|(_, n)| *n > 0).map(|((k, name), n)| json!({"in": k, "name": name, "n": n})).collect::<Vec<_>>(),
    });
    // The strip counts the same things the search behind each count lists.
    let held = settle(fixed.to_vec(), now);
    let within: Vec<&&Doc> = mine.iter().filter(|d| fits(d, (&[], &held), &look, &mut |_| ())).collect();
    let count = |q: &str| { let f = settle(parse_ask(q).filters, now); within.iter().filter(|d| fits(d, (&f, &[]), &look, &mut |_| ())).count() };
    out["strip"] = json!(STRIP.map(|(name, q)| json!({"name": name, "q": q, "n": count(q)})));
    if let Some(n) = how.flat {
        found.sort_by_key(|(s, d)| rank(*s, d));
        out["rows"] = json!(found.iter().take(n).map(|(_, d)| row(d)).collect::<Vec<_>>());
        return out;
    }
    if empty {
        out["saved"] = json!(SAVED.map(|(name, q)| json!({"name": name, "q": q, "n": count(q)})));
        let set = |f: &dyn Fn(&Doc) -> Vec<String>| mine.iter().flat_map(|d| f(d)).filter(|v| !v.is_empty()).collect::<BTreeSet<String>>();
        out["facets"] = json!({"by": set(&|d| vec![d.by.clone()]), "reviewer": set(&|d| d.reviewer.split(' ').map(str::to_string).collect()), "app": set(&|d| vec![d.app.clone()])});
        out["stages"] = stages(Some(&|i| within.iter().filter(|d| d.stage == i).count()));
        return out;
    }
    // Every thing is in exactly one group, so the groups add up to the total.
    let mut by: HashMap<Key, Hits> = HashMap::new();
    for (s, d) in found {
        let or = |v: &str, none: &str| if v.is_empty() { (1, none.to_string()) } else { (0, v.to_string()) };
        let key = match how.by.as_str() {
            "worker" => or(&d.worker, "No worker named"),
            "group" => or(who.workers.groups(&d.worker).first().map_or("", String::as_str), "No group"),
            "repo" => or(&d.repo, "Repository not recorded"),
            "message" => or(d.keys.iter().find(|k| k.starts_with("MSG-")).map_or("", String::as_str), "No message recorded"),
            _ => (d.stage, STAGES[d.stage].0.to_string()),
        };
        by.entry(key).or_default().push((s, d));
    }
    let mut groups: Vec<(Key, Hits)> = by.into_iter().collect();
    for (_, v) in &mut groups {
        v.sort_by_key(|(s, d)| rank(*s, d));
    }
    if matches!(how.by.as_str(), "" | "stage") {
        groups.sort_by(|a, b| a.0.cmp(&b.0));
    } else {
        // The group whose first row comes first, and what has no group last.
        groups.sort_by_key(|(k, v)| (k.0, v.first().map(|(s, d)| rank(*s, d)), k.1.clone()));
    }
    out["n_groups"] = json!(groups.len());
    out["by"] = json!(if how.by.is_empty() { "stage" } else { how.by.as_str() });
    out["groups"] = json!(groups.into_iter().take(80).map(|((_, key), v)| {
        let most = if how.open == key { PER_STAGE_OPEN } else { PER_STAGE };
        let label = match how.by.as_str() {
            "" | "stage" => STAGES.iter().find(|(s, _)| *s == key).map_or(key.clone(), |(_, l)| l.to_string()),
            "message" => x.said.get(&key).filter(|m| whole || sees.get(m.worker.as_str()).copied().unwrap_or(false)).map_or(key.clone(), |m| format!("{key}: {}", m.text.chars().take(90).collect::<String>())),
            _ => key.clone(),
        };
        json!({"stage": key, "label": label, "n": v.len(), "rows": v.iter().take(most).map(|(_, d)| row(d)).collect::<Vec<_>>()})
    }).collect::<Vec<_>>());
    if out["total"] == json!(0) {
        out["closest"] = closest(&mine, &words, (&typed, &on_page), &look, &end, &row);
    }
    out
}

/// Nothing matched all of it: what matches the most of it, and what was left out to get there.
fn closest(mine: &[&Doc], words: &[Word], (typed, held): (&[Pair], &[Pair]), look: &Look, end: &dyn Fn(&Doc) -> usize, row: &dyn Fn(&Doc) -> Value) -> Value {
    let ok = |d: &Doc| fits(d, (typed, held), look, &mut |_| ());
    if !(typed.is_empty() && held.is_empty()) && !words.is_empty() {
        let n: Vec<&&Doc> = mine.iter().filter(|d| words.iter().all(|w| hit(d, w, end(d)).is_some())).collect();
        if !n.is_empty() {
            let mut best = n.clone();
            best.sort_by_key(|d| Reverse(d.since));
            return json!({"left_out": typed.iter().map(|(k, v)| format!("{k}:{v}")).collect::<Vec<_>>(), "n": n.len(), "rows": best.iter().take(3).map(|d| row(d)).collect::<Vec<_>>()});
        }
    }
    if words.len() < 2 {
        return Value::Null;
    }
    let mut best: Vec<(usize, i32, &Doc)> = mine.iter().filter(|d| ok(d)).filter_map(|d| {
        let hits: Vec<i32> = words.iter().filter_map(|w| hit(d, w, end(d)).map(|h| h.0)).collect();
        (hits.len() * 2 >= words.len()).then(|| (hits.len(), hits.iter().sum(), *d))
    }).collect();
    let Some(most) = best.iter().map(|b| b.0).max() else { return Value::Null };
    best.retain(|b| b.0 == most);
    // A message he sent is what he is most likely after when no change has it all.
    best.sort_by_key(|(_, s, d)| (d.kind != "message", Reverse(*s), Reverse(d.since)));
    let left: Vec<&str> = words.iter().filter(|w| hit(best[0].2, w, end(best[0].2)).is_none()).map(|w| w.text.as_str()).collect();
    json!({"left_out": left, "n": best.len(), "rows": best.iter().take(3).map(|(_, _, d)| row(d)).collect::<Vec<_>>()})
}

/// What the last thing typed could become: a filter's values, or a filter by the name of a worker,
/// group, repository or App that starts that way.
fn suggest(q: &str, mine: &[&Doc], who: &Who) -> Vec<Value> {
    if q.ends_with(char::is_whitespace) || q.trim().is_empty() {
        return Vec::new();
    }
    let last = q.split_whitespace().last().unwrap_or("").to_lowercase();
    let (key, part) = match last.split_once(':') { Some((k, v)) => (k.to_string(), v.to_string()), None => (String::new(), last.clone()) };
    let names = |k: &str| -> BTreeSet<String> {
        match k {
            "worker" => mine.iter().map(|d| d.worker.clone()).filter(|w| !w.is_empty()).collect(),
            "group" => mine.iter().map(|d| d.worker.as_str()).collect::<HashSet<_>>().into_iter().flat_map(|w| who.workers.groups(w)).collect(),
            "repo" => mine.iter().map(|d| d.repo.clone()).filter(|r| !r.is_empty()).collect(),
            "app" => mine.iter().map(|d| d.app.clone()).filter(|a| !a.is_empty()).collect(),
            "by" => mine.iter().map(|d| d.by.clone()).filter(|a| !a.is_empty()).collect(),
            "reviewer" => mine.iter().flat_map(|d| d.reviewer.split(' ')).filter(|r| !r.is_empty()).map(str::to_string).collect(),
            "stage" => std::iter::once("waiting").chain(STAGES.iter().map(|(s, _)| *s)).map(str::to_string).collect(),
            "priority" => ["first", "high", "normal", "low"].map(str::to_string).into(),
            "where" => page::PLACES.map(str::to_string).into(),
            "since" => ["today", "24h", "7d", "30d"].map(str::to_string).into(),
            "older" => ["30m", "2h", "1d"].map(str::to_string).into(),
            "is" => ["stuck", "failed", "waiting-on-me"].map(str::to_string).into(),
            _ => BTreeSet::new(),
        }
    };
    let what = |k: &str| KEYS.iter().find(|(x, _)| *x == k).map_or("", |(_, w)| *w);
    let quote = |v: &str| if v.contains(' ') { format!("\"{v}\"") } else { v.to_string() };
    let list = |k: &str, most: usize| -> Vec<Value> {
        let mut v: Vec<String> = names(k).into_iter().filter(|n| n.to_lowercase().contains(&part)).collect();
        v.sort_by_key(|n| (!n.to_lowercase().starts_with(&part), n.len()));
        v.into_iter().take(most).map(|n| json!({"put": format!("{k}:{}", quote(&n)), "text": n, "kind": what(k)})).collect()
    };
    if !key.is_empty() {
        return list(&key, 8);
    }
    if part.len() < 2 {
        return Vec::new();
    }
    let mut out: Vec<Value> = KEYS.iter().filter(|(k, _)| k.starts_with(&part)).map(|(k, w)| json!({"put": format!("{k}:"), "text": format!("{k}:"), "kind": w})).collect();
    for k in ["worker", "group", "repo", "app"] {
        out.extend(list(k, 3));
    }
    out.truncate(8);
    out
}

/// `GET /api/pipelines/search?q=`. `worker`, `group` and `repo` hold it to the page's own filters,
/// `by`, `sort` and `base` lay it out ([`How`]), `open` shows one group whole, and `flat=N` answers
/// with the best N in one list.
/// The last look at an answer before it leaves: nothing said to a worker this caller may not read
/// is in it. The search leaves those out itself, by the same rule ([`Viewer::sees`]); this is for
/// the day it does not. Returns `(the change, the message)` of each thing taken out.
fn stop_leaks(v: &mut Value, x: &Index, who: &Who) -> Vec<(String, String)> {
    let may = |k: &str| x.said.get(k).is_some_and(|s| who.viewer.sees(who.workers, &s.worker));
    let mut out = Vec::new();
    match v {
        Value::Array(rows) => {
            rows.retain(|r| {
                let id = r["id"].as_str().unwrap_or("");
                let ok = r["kind"] != json!("message") || may(id);
                if !ok {
                    out.push((id.to_string(), id.to_string()));
                }
                ok
            });
            for r in rows {
                out.extend(stop_leaks(r, x, who));
            }
        }
        Value::Object(o) => {
            let change = o.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            for (list, key) in [("messages", "id"), ("matched", "msg")] {
                let Some(a) = o.get_mut(list).and_then(Value::as_array_mut) else { continue };
                a.retain(|m| {
                    // A quote with no message named is of something else, unless it says it is one.
                    let (k, says) = (m[key].as_str(), list == "messages" || m["in"] == json!("your message"));
                    let ok = k.map_or(!says, may);
                    if !ok {
                        out.push((change.clone(), k.unwrap_or("not named").to_string()));
                    }
                    ok
                });
            }
            // A group by message is headed by its first words.
            if let Some(k) = o.get("stage").and_then(Value::as_str).filter(|k| k.starts_with("MSG-") && !may(k)).map(str::to_string) {
                if o.get("label").is_some_and(|l| *l != json!(k)) {
                    out.push((String::new(), k.clone()));
                    o.insert("label".into(), json!(k));
                }
            }
            for (_, r) in o.iter_mut() {
                out.extend(stop_leaks(r, x, who));
            }
        }
        _ => {}
    }
    out
}

pub(crate) async fn get(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let home = crate::config::amux_home();
    let had = current(&home);
    if had.as_ref().is_none_or(|x| crate::config::now_f64() - x.at >= REFRESH_S) {
        let task = tokio::spawn(refresh(state.clone(), home.clone()));
        if had.is_none() {
            // The first question after a start waits for the first index, and no longer than this.
            let waited = Instant::now();
            while current(&home).is_none() && !task.is_finished() && waited.elapsed() < Duration::from_secs(8) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    let Some(x) = current(&home) else {
        return Json(json!({"measured": false, "n_considered": 0, "total": 0, "groups": [], "rows": [], "indexing": true, "why_unmeasured": "the history is being read for the first time since the server started; ask again in a few seconds"})).into_response();
    };
    let viewer = Viewer::of(&headers);
    let began = Instant::now();
    let answer = tokio::task::spawn_blocking(move || {
        let workers = data::read_workers(&home);
        let set = priority::read(&home);
        let get = |k: &str| q.get(k).map(|v| v.trim().to_lowercase()).filter(|v| !v.is_empty());
        let fixed: Vec<(String, String)> = ["worker", "group", "repo", "where"].iter().filter_map(|k| Some((k.to_string(), get(k)?))).collect();
        let one = |k: &str, of: &[&str]| get(k).filter(|v| of.contains(&v.as_str())).unwrap_or_default();
        let flat = q.get("flat").and_then(|n| n.parse::<usize>().ok()).map(|n| n.clamp(1, 50));
        let who = Who { viewer: &viewer, workers: &workers, priority: &set };
        let mut v = search(&x, &who, q.get("q").map(String::as_str).unwrap_or(""), &fixed, &How { open: q.get("open").cloned().unwrap_or_default(), flat, by: one("by", &GROUPS), sort: one("sort", &["best", "nearest", "waiting", "newest", "priority"]), base: one("base", &["upcoming", "released", "change"]) }, crate::config::now_f64() as i64);
        let leaks = stop_leaks(&mut v, &x, &who);
        if let Some((change, message)) = leaks.first() {
            tracing::warn!(target: "amux::pipelines", viewer = viewer.name(), %change, %message, measured = true, n_considered = leaks.len(), verdict = "pipelines_search_leak_stopped",
                "a Pipelines search was about to show words its viewer may not read; they were taken out");
        }
        v
    }).await;
    match answer {
        Ok(mut v) => {
            let ms = began.elapsed().as_secs_f64() * 1000.0;
            v["took_ms"] = json!((ms * 10.0).round() / 10.0);
            if ms > 150.0 {
                tracing::warn!(target: "amux::pipelines", ms, measured = true, n_considered = %v["n_considered"], verdict = "pipelines_search_slow", "a Pipelines search took longer than its 150 ms");
            }
            Json(v).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_search_failed", "a Pipelines search did not finish");
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "measured": false, "n_considered": 0, "error": "the search did not finish"}))).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_250_000;

    fn commit(n: u64, at: i64, worker: &str, subject: &str, requests: &[&str], trace: &str) -> Commit {
        Commit { sha: format!("{n:012x}{}", "0".repeat(28)), ts: at, author: "Ethan".into(), worker: worker.into(), requests: requests.iter().map(|r| r.to_string()).collect(), trace: trace.into(), conversation: String::new(), subject: subject.into() }
    }
    fn row(c: Commit, refs: &str, paths: &str) -> Row {
        Row { commit: c, refs: refs.into(), paths: paths.into() }
    }
    fn asked(id: i64, at: i64, worker: &str, text: &str, trace: &str) -> trail::Asked {
        trail::Asked { id, at, worker: worker.into(), text: text.into(), trace: trace.into(), by: "owner".into(), newest: true, ..Default::default() }
    }
    fn workers() -> Workers {
        let w = |g: &str, isolated: bool| data::Worker { groups: vec![g.to_string()], isolated, ..Default::default() };
        Workers { by_name: [("cloud".to_string(), w("infra", false)), ("mobile-app".to_string(), w("apps", false)), ("secret".to_string(), w("infra", true))].into(), ..Default::default() }
    }

    fn sample() -> Index {
        let rows = vec![
            row(commit(0xabc1, NOW - 7200, "cloud", "fix(board): a card opens on one screen", &["MSG-7"], ""), "#132 pr 132 pr132 AMUX-55", "crates/amux-server/src/api/board.rs docs/board.md"),
            row(commit(0xabc2, NOW - 300, "mobile-app", "feat: the phone sheet closes on Back", &[], "t-8"), "", "apps/notes/index.html"),
            row(commit(0xabc3, NOW - 90 * 86400, "secret", "chore: hidden work", &["MSG-9"], ""), "", ""),
        ];
        let repo = Repo { name: "acme/widgets".into(), marks: vec![
            data::Mark { ts: NOW - 90 * 86400, key: data::sha_key(&rows[2].commit.sha), worker: 0 },
            data::Mark { ts: NOW - 7200, key: data::sha_key(&rows[0].commit.sha), worker: 0 }, data::Mark { ts: NOW - 300, key: data::sha_key(&rows[1].commit.sha), worker: 0 }], ..Default::default() };
        let tried = Receipt { id: "p".repeat(40), head: format!("feed{}", "1".repeat(36)), worker: "cloud".into(), subject: rows[0].commit.subject.clone(), at: NOW - 9000, pass: true, review: Some(true),
            failing: vec!["rust: amux-server board::tests::a_card_folds".into()], why: vec!["Store capacity check undercounts".into()], run_url: Some("https://github.com/acme/widgets/actions/runs/51875333627".into()), ..Default::default() };
        let refused = Receipt { id: "q".repeat(40), worker: "cloud".into(), subject: "feat: refused one".into(), at: NOW - 4000, blocked_by: vec!["review".into()], review: Some(false), review_findings: 1, why: vec!["Unbounded growth past the cap".into()], ..Default::default() };
        let open = vec![
            json!({"id": "land-gate-ci/slot-1", "state": "active", "stage": "pool", "idle": true, "worker": "cloud", "repo": "acme/widgets", "sha": "d".repeat(40), "subject": "feat: waits its turn", "waiting_plain": "a runner, place 3 of 7", "waiting_for": "a runner, place 3 of 7",
                "since": NOW - 720, "elapsed_s": 720, "requests": [], "track": [{"name": "queued", "state": "done", "secs": 5}, {"name": "checked", "state": "active", "secs": 720}]}),
            json!({"id": "failed/1/x", "state": "failed", "stage": "review", "worker": "cloud", "repo": "acme/widgets", "sha": "e".repeat(40), "subject": "feat: refused one", "waiting_for": "Stopped by review", "since": NOW - 4000, "elapsed_s": 4000, "requests": [], "track": []}),
        ];
        let mut card = asked(7, NOW - 8000, "cloud", "Please make the kanban card fit one page", "");
        card.card = Some(json!({"id": "AMUX-900", "title": "Fit the board card", "status": "done"}));
        build(Inputs {
            home: PathBuf::from("/h"), now: NOW, workers: workers(), logs: vec![(Arc::new(repo), Arc::new(rows), true)],
            deploys: vec![data::Deploy { sha: format!("{:012x}{}", 0xabc3u64, "0".repeat(28)), at: NOW - 89 * 86400, from_push_s: None, kind: "compiled".into() }, data::Deploy { sha: format!("{:012x}{}", 0xabc1u64, "0".repeat(28)), at: NOW - 6900, from_push_s: Some(300), kind: "compiled".into() }],
            receipts: vec![tried, refused], runner_of: json!({"51875333627": "amux-land-2-x-runner-y"}), open,
            asked: vec![card, asked(8, NOW - 900, "mobile-app", "the back swipe should close it", "t-8"), asked(9, NOW - 91 * 86400, "secret", "hidden words", ""), asked(10, NOW - 60, "cloud", "add mobile push notifications", ""), asked(11, NOW - 200 * 86400, "cloud", "an ancient mobile idea", "")],
            apps: vec![json!({"id": "r1", "app": "invoice-maker", "repo": "/r", "sha": "f".repeat(40), "subject": "Bigger totals", "requested_by": "worker:cloud", "request": "", "state": "live", "stage": "health", "error": "", "created_at": NOW - 500, "finished_at": NOW - 400})],
            patches: HashMap::new(),
        })
    }
    fn ask_as(x: &Index, viewer: &Viewer, q: &str) -> Value {
        let (w, set) = (workers(), Map::new());
        search(x, &Who { viewer, workers: &w, priority: &set }, q, &[], &How::default(), NOW)
    }
    fn ids(v: &Value) -> Vec<String> {
        v["groups"].as_array().into_iter().flatten().flat_map(|g| g["rows"].as_array().cloned().unwrap_or_default()).map(|r| r["id"].as_str().unwrap_or("").chars().take(19).collect()).collect()
    }

    #[test]
    fn every_kind_of_key_finds_the_change() {
        let (x, me) = (sample(), Viewer::everyone());
        let board = "commit/00000000abc1".to_string();
        for q in ["kanban", "MSG-7", "msg:7", "fit the board", "\"card opens on\"", "abc1", "sha:00000000abc1", "feed1111", "board.rs", "file:docs/board.md", "a_card_folds", "check:card_folds", "undercounts", "51875333627", "#132", "pr:132", "pr 132 card", "AMUX-55", "is:live kanban", "worker:cloud kanban", "group:infra kanban", "repo:widgets kanban", "by:me kanban", "reviewer:land-review", "where:gke kanban"] {
            assert_eq!(ids(&ask_as(&x, &me, q)).join(" "), board, "{q}");
        }
        assert_eq!(ids(&ask_as(&x, &me, "back swipe")), ["commit/00000000abc2"], "it cites nothing, and its turn began with that message");
        assert_eq!(ids(&ask_as(&x, &me, "invoice")), ["app/r1"]);
        assert_eq!(ids(&ask_as(&x, &me, "app:notes")), ["commit/00000000abc2"], "an App by the folder it lives in");
        assert!(ids(&ask_as(&x, &me, "swipe before:80d")).is_empty());
    }

    #[test]
    fn every_result_says_where_it_sits() {
        let (x, me) = (sample(), Viewer::everyone());
        let first = |q: &str| { let v = ask_as(&x, &me, q); let r = v["groups"][0]["rows"][0].clone(); (r["say"].as_str().unwrap_or("").to_string(), r["tense"].as_str().unwrap_or("").to_string(), r["elapsed_s"].as_i64().unwrap_or(-1)) };
        assert_eq!(first("waits its turn"), ("Waiting for a runner, 3rd of 7".into(), "for".into(), 720));
        assert_eq!(first("kanban"), ("Live".into(), "since".into(), 6900));
        assert_eq!(first("refused one"), ("Refused: review found 1 problem".into(), "at".into(), 4000));
        assert_eq!(first("phone sheet"), ("On main, deploying".into(), "for".into(), 300));
        assert_eq!(first("push notifications"), ("Asked, not started".into(), "for".into(), 60));
        assert_eq!(first("ancient"), ("Asked, no change recorded".into(), "at".into(), 200 * 86400), "nobody knows it was never started");
        assert_eq!(ordinal("place 11 of 12, then place 2"), "11th of 12, then place 2");
    }

    #[test]
    fn a_broad_search_is_the_whole_picture_in_order_and_adds_up() {
        let (x, me) = (sample(), Viewer::everyone());
        let v = ask_as(&x, &me, "mobile");
        let got: Vec<(&str, u64)> = v["groups"].as_array().into_iter().flatten().map(|g| (g["stage"].as_str().unwrap_or(""), g["n"].as_u64().unwrap_or(0))).collect();
        assert_eq!(got, [("asked", 1), ("deploy", 1), ("quiet", 1)]);
        assert_eq!(v["total"].as_u64(), Some(got.iter().map(|g| g.1).sum()));
        let all = ask_as(&x, &me, "");
        assert_eq!(all["stages"].as_array().into_iter().flatten().filter_map(|s| s["n"].as_u64()).sum::<u64>(), all["n_considered"].as_u64().unwrap_or(0), "every thing is in exactly one stage");
        assert_eq!(all["saved"][0]["name"], json!("Stuck"));
    }

    #[test]
    fn every_grouping_adds_up_and_the_strip_lists_what_it_counts() {
        let (x, me, w, set) = (sample(), Viewer::everyone(), workers(), Map::new());
        let who = Who { viewer: &me, workers: &w, priority: &set };
        let go = |q: &str, how: How| search(&x, &who, q, &[], &how, NOW);
        for by in GROUPS {
            for sort in ["best", "nearest", "waiting", "newest", "priority"] {
                let v = go("", How { by: by.into(), sort: sort.into(), base: "change".into(), ..Default::default() });
                let n: u64 = v["groups"].as_array().into_iter().flatten().filter_map(|g| g["n"].as_u64()).sum();
                assert_eq!((v["total"].as_u64(), n), (Some(5), 5), "{by} by {sort}: {v}");
            }
        }
        let v = go("", How::default());
        for s in v["strip"].as_array().into_iter().flatten() {
            assert_eq!(go(s["q"].as_str().unwrap_or(""), How::default())["total"], s["n"], "{s}");
        }
        let up = go("", How { by: "stage".into(), base: "upcoming".into(), ..Default::default() });
        assert_eq!(up["total"], json!(3), "one waits, one deploys, one was refused today");
        assert_eq!(go("", How { by: "message".into(), base: "released".into(), ..Default::default() })["groups"][0]["label"], json!("MSG-7: Please make the kanban card fit one page"));
        let held = search(&x, &who, "", &[("worker".into(), "mobile-app".into())], &How::default(), NOW);
        assert_eq!(held["strip"][5]["n"], json!(1));
    }

    #[test]
    fn a_change_finds_its_checks_by_patch_when_the_title_changed() {
        let c = commit(5, NOW - 100, "cloud", "fix: the new title", &[], "");
        let sha = c.sha.clone();
        let r = Receipt { id: "r".repeat(40), worker: "somebody-else".into(), subject: "fix: the old title".into(), at: NOW - 200, pass: true, review: Some(true), patches: vec!["pp".into()], ..Default::default() };
        let x = build(Inputs { home: "/h".into(), now: NOW, workers: workers(), logs: vec![(Arc::new(Repo { name: "r".into(), ..Default::default() }), Arc::new(vec![row(c, "", "")]), true)], receipts: vec![r], patches: [(sha, "pp".to_string())].into(), ..Default::default() });
        let v = ask_as(&x, &Viewer::everyone(), "new title");
        let step = |n: &str| v["groups"][0]["rows"][0]["trail"].as_array().into_iter().flatten().find(|s| s["name"] == json!(n)).map(|s| s["state"].clone());
        assert_eq!((step("checks"), step("review")), (Some(json!("done")), Some(json!("done"))));
    }

    #[test]
    fn nobody_finds_what_the_page_would_not_show_them() {
        let x = sample();
        assert_eq!(ids(&ask_as(&x, &Viewer::everyone(), "hidden")).len(), 1);
        let peer = Viewer::worker("cloud", false);
        for q in ["hidden", "secret", "worker:secret", "MSG-9"] {
            let v = ask_as(&x, &peer, q);
            assert!(v["total"] == json!(0) && !v["suggest"].to_string().contains("secret") && !v["closest"].to_string().contains("hidden"), "{q}: {v}");
        }
        let alone = Viewer::worker("secret", true);
        assert_eq!(ids(&ask_as(&x, &alone, "hidden")).len(), 1, "its own");
        assert_eq!(ask_as(&x, &alone, "kanban")["total"], json!(0));
    }

    #[test]
    fn a_message_to_another_worker_is_found_by_the_owner_alone() {
        let rows = vec![row(commit(1, NOW - 50, "cloud", "fix: it", &["MSG-9"], ""), "", "")];
        let x = build(Inputs { home: "/h".into(), now: NOW, workers: workers(), logs: vec![(Arc::new(Repo { name: "r".into(), ..Default::default() }), Arc::new(rows), true)], asked: vec![asked(9, NOW - 100, "secret", "hidden words", "")], ..Default::default() });
        assert_eq!(ask_as(&x, &Viewer::everyone(), "hidden words")["total"], json!(1));
        let v = ask_as(&x, &Viewer::worker("cloud", false), "hidden words");
        assert_eq!(v["total"], json!(0));
        assert!(!ask_as(&x, &Viewer::worker("cloud", false), "fix").to_string().contains("hidden words"));
    }

    #[test]
    fn words_the_viewer_may_not_read_are_taken_out_of_a_finished_answer() {
        let (x, w, set) = (sample(), workers(), Map::new());
        // MSG-7 went to cloud, which anybody here may read; MSG-9 to an isolated worker.
        let planted = || json!({"total": 2, "groups": [{"stage": "MSG-9", "label": "MSG-9: hidden words", "rows": [
            {"id": "commit/1", "kind": "change", "subject": "fix: it", "messages": [{"id": "MSG-9", "text": "hidden words"}, {"id": "MSG-7", "text": "kanban"}],
             "matched": [{"in": "your message", "msg": "MSG-9", "text": "hidden words"}, {"in": "your message", "text": "hidden words, unnamed"}, {"in": "file", "msg": null, "text": "a/b.rs"}]},
            {"id": "MSG-9", "kind": "message", "subject": "hidden words", "messages": [], "matched": []}]}], "closest": {"rows": [{"id": "MSG-9", "kind": "message", "subject": "hidden words"}]}});
        let peer = Viewer::worker("cloud", false);
        let mut v = planted();
        let out = stop_leaks(&mut v, &x, &Who { viewer: &peer, workers: &w, priority: &set });
        assert!(!v.to_string().contains("hidden"), "{v}");
        assert!(v.to_string().contains("kanban") && v.to_string().contains("a/b.rs"), "what it may read stays: {v}");
        assert_eq!(out.len(), 6, "{out:?}");
        assert!(out.iter().any(|(c, m)| c == "commit/1" && m == "MSG-9") && !format!("{out:?}").contains("hidden"), "the change and the key, never the words: {out:?}");
        let me = Viewer::everyone();
        let mut all = planted();
        assert_eq!(stop_leaks(&mut all, &x, &Who { viewer: &me, workers: &w, priority: &set }).len(), 1, "the owner reads both; a quote that names nothing goes");
        // And a real answer passes untouched, for the owner and for a worker.
        for viewer in [&me, &peer] {
            for q in ["kanban", "board", "fix", "hidden words", ""] {
                let mut v = ask_as(&x, viewer, q);
                let was = v.clone();
                assert!(stop_leaks(&mut v, &x, &Who { viewer, workers: &w, priority: &set }).is_empty() && v == was, "{q}");
            }
        }
    }

    #[test]
    fn a_match_is_quoted_from_a_message_the_viewer_may_read() {
        // Both messages hold the word, and the one to another worker is cited first (land review F2, 12-26).
        let rows = vec![row(commit(1, NOW - 50, "cloud", "fix: it", &["MSG-9", "MSG-7"], ""), "", "")];
        let said = vec![asked(9, NOW - 100, "secret", "deploy the hidden words", ""), asked(7, NOW - 90, "cloud", "deploy it today", "")];
        let x = build(Inputs { home: "/h".into(), now: NOW, workers: workers(), logs: vec![(Arc::new(Repo { name: "r".into(), ..Default::default() }), Arc::new(rows), true)], asked: said, ..Default::default() });
        for viewer in [Viewer::worker("cloud", false), Viewer::worker("mobile-app", false)] {
            let v = ask_as(&x, &viewer, "deploy").to_string();
            assert!(v.contains("deploy it today") && !v.contains("hidden words"), "{v}");
        }
        assert!(ask_as(&x, &Viewer::everyone(), "deploy").to_string().contains("hidden words"), "the owner reads both");
    }

    #[test]
    fn nothing_found_says_what_was_searched_and_offers_the_closest() {
        let (x, me) = (sample(), Viewer::everyone());
        let v = ask_as(&x, &me, "push notifications zebra");
        assert_eq!((v["total"].clone(), v["measured"].clone(), v["searched"]["changes"].clone()), (json!(0), json!(true), json!(5)));
        assert_eq!((v["closest"]["rows"][0]["id"].clone(), v["closest"]["left_out"].clone()), (json!("MSG-10"), json!(["zebra"])), "{v}");
        assert_eq!(ask_as(&x, &me, "kanban worker:mobile-app")["closest"]["left_out"], json!(["worker:mobile-app"]));
        assert_eq!(ask_as(&x, &me, "zebra")["closest"], Value::Null);
        assert!(ask_as(&x, &me, "older:soon")["errors"][0].as_str().is_some_and(|e| e.contains("30m")));
    }

    #[test]
    fn every_choice_the_page_offers_is_one_the_search_takes() {
        let (x, me) = (sample(), Viewer::everyone());
        for q in ["", "kanban"] {
            let v = ask_as(&x, &me, q);
            assert_eq!(v["stages"][0]["stage"], json!("waiting"));
            assert_eq!(v["stages"].as_array().map(Vec::len), Some(STAGES.len() + 1));
            for (list, key) in [("stages", "stage"), ("parts", "in")] {
                for c in v[list].as_array().into_iter().flatten() {
                    let got = ask_as(&x, &me, &format!("a {}:{}", key, c[key].as_str().unwrap_or("")));
                    assert_eq!(got["errors"], json!([]), "{c}");
                }
            }
            for k in v["keys"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                assert_eq!(parse_ask(&format!("{k}:x")).filters.len(), 1, "{k}");
            }
        }
    }

    #[test]
    fn a_result_says_what_it_matched_and_can_be_narrowed_to_it() {
        let (x, me) = (sample(), Viewer::everyone());
        let ways = |v: &Value| v["ways"].as_array().into_iter().flatten().map(|w| (w["in"].as_str().unwrap_or("").to_string(), w["n"].as_u64().unwrap_or(0))).collect::<Vec<_>>();
        // "board" is in one title and its message's card; "notes" only in a path; "cloud" is a worker.
        let v = ask_as(&x, &me, "board");
        assert_eq!(v["groups"][0]["rows"][0]["matched"][0], json!({"in": "title", "text": ""}));
        assert_eq!(ways(&ask_as(&x, &me, "index.html")), [("file".to_string(), 1)]);
        let all = ask_as(&x, &me, "cloud");
        assert!(ways(&all).iter().any(|w| w.0 == "worker"), "{:?}", ways(&all));
        for (k, n) in ways(&all) {
            let one = ask_as(&x, &me, &format!("cloud in:{k}"));
            assert_eq!(one["total"], json!(n), "in:{k} lists what its count says");
            assert_eq!(ways(&one), ways(&all), "and the other counts stay");
        }
        assert_eq!(ways(&all).iter().map(|w| w.1).sum::<u64>(), all["total"].as_u64().unwrap_or(0), "the counts add up");
        // Two words, one of them only in a path: found by a path.
        assert_eq!(ways(&ask_as(&x, &me, "sheet index.html")), [("file".to_string(), 1)]);
        assert!(ask_as(&x, &me, "cloud in:nowhere")["errors"][0].as_str().unwrap_or("").contains("the parts are title"));
        // A title, a message and a worker lead a path, whatever is newer.
        let score = |q: &str, id: &str| { let w = Word { text: q.into(), find: regex::Regex::new(q).unwrap() }; x.docs.iter().find(|d| d.id.contains(id)).and_then(|d| hit(d, &w, d.text.len())).map_or(0, |h| h.0 / 20) };
        assert!(score("sheet", "abc2").min(score("kanban", "abc1")).min(score("cloud", "abc1")) > score("index", "abc2"));
    }

    #[test]
    fn two_of_what_a_change_has_one_of_mean_either() {
        let (x, me) = (sample(), Viewer::everyone());
        let n = |q: &str| ask_as(&x, &me, q)["total"].as_u64().unwrap_or(0);
        // Each key with two values this sample has: together they find what either finds.
        for (a, b) in [("worker:cloud", "worker:mobile-app"), ("stage:live", "stage:stopped"), ("group:infra", "group:apps"), ("sha:00000000abc1", "sha:00000000abc2"), ("msg:7", "msg:10"), ("repo:widgets", "repo:nowhere")] {
            let (one, two, both) = (n(a), n(b), n(&format!("{a} {b}")));
            assert!(one > 0 && both == one + two, "{a} {b}: {one} + {two}, got {both}");
        }
        let parts: u64 = ["title", "worker"].iter().map(|p| n(&format!("cloud in:{p}"))).sum();
        assert_eq!((n("cloud in:title in:worker"), parts > 0), (parts, true));
        // Both, where a change can have several, and across keys.
        assert_eq!((n("file:board.rs file:board.md"), n("file:board.rs file:nowhere")), (1, 0));
        assert_eq!(n("worker:cloud worker:mobile-app stage:nowhere"), 0);
        assert!(n("worker:cloud worker:mobile-app stage:live") < n("worker:cloud worker:mobile-app"));
        // A page's own filter is not widened by what is typed in its box.
        let (w, set) = (workers(), Map::new());
        let on = |q: &str| search(&x, &Who { viewer: &me, workers: &w, priority: &set }, q, &[("worker".to_string(), "cloud".to_string())], &How::default(), NOW)["total"].as_u64().unwrap_or(0);
        assert_eq!(on("worker:mobile-app"), 0);
        assert_eq!(on("worker:cloud worker:mobile-app"), n("worker:cloud"));
        // A bad value is still named beside a good one.
        assert!(ask_as(&x, &me, "stage:live stage:nowhere")["errors"][0].as_str().is_some_and(|e| e.contains("stage:nowhere")));
    }

    #[test]
    fn typed_filters_are_read_and_words_with_colons_are_not_filters() {
        let a = parse_ask("worker:amux-cloud stage:waiting older:30m \"two words\" fix(ui): app.js:120 since: branch:main");
        assert_eq!(a.filters, [("worker".to_string(), "amux-cloud".to_string()), ("stage".into(), "waiting".into()), ("older".into(), "30m".into())]);
        assert_eq!((a.words, a.unknown), (vec!["two words".to_string(), "fix(ui):".into(), "app.js:120".into()], vec!["branch:main".to_string()]));
        let (x, me) = (sample(), Viewer::everyone());
        assert_eq!(ids(&ask_as(&x, &me, "stage:waiting older:10m worker:cloud")), ["land-gate-ci/slot-1"]);
        assert_eq!(ask_as(&x, &me, "older:30m stage:checks")["total"], json!(0));
        let puts = |q: &str| ask_as(&x, &me, q)["suggest"].as_array().into_iter().flatten().map(|s| s["put"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
        assert_eq!(puts("kanban worker:mo"), ["worker:mobile-app"]);
        assert!(puts("inf").contains(&"group:infra".to_string()) && puts("sta").contains(&"stage:".to_string()));
    }

    #[test]
    fn a_log_with_files_is_read_whole() {
        let sha = "a".repeat(40);
        let r = parse(&format!("\u{1e}{sha}\u{1f}100\u{1f}Ethan\u{1f}desktop\u{1f}MSG-7\u{1f}t1\u{1f}c1\u{1f}fix: a thing (#12)\u{1f}closes AMUX-9, MSG-7\n\u{1f}\n\nsrc/a.rs\ndocs/b.md\n\u{1e}{sha}\u{1f}90\u{1f}E\u{1f}w\u{1f}\u{1f}\u{1f}\u{1f}bare\u{1f}\u{1f}\n"));
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].refs.as_str(), r[0].paths.as_str(), r[0].commit.subject.as_str()), ("#12 pr 12 pr12 AMUX-9", "src/a.rs docs/b.md", "fix: a thing (#12)"));
    }

    /// 50,000 changes with files and messages. The time is printed; the bound is for an unoptimised
    /// build, so it only catches a search that stopped being one pass.
    #[test]
    fn a_search_of_50000_changes_is_one_pass() {
        let files = "crates/amux-server/src/api/pipelines.rs crates/amux-dashboard/static/app.js docs/design/pipelines.md e2e/pipelines-tab.spec.ts ".repeat(3);
        let rows: Vec<Row> = (0..50_000u64).map(|n| row(commit(n + 1, NOW - n as i64 * 600, ["cloud", "mobile-app"][n as usize % 2], &format!("feat(area{}): change number {n} does a thing to the page", n % 97), &[], ""), "AMUX-1", &files)).collect();
        let marks = rows.iter().rev().map(|r| data::Mark { ts: r.commit.ts, key: data::sha_key(&r.commit.sha), worker: 0 }).collect();
        let x = build(Inputs { home: "/h".into(), now: NOW, workers: workers(), logs: vec![(Arc::new(Repo { name: "acme/widgets".into(), marks, ..Default::default() }), Arc::new(rows), true)],
            asked: (0..5_000).map(|n| asked(n, NOW - n * 900, "cloud", "Please look at the thing I sent and make it good on a phone", "")).collect(), ..Default::default() });
        let me = Viewer::everyone();
        for q in ["change", "pipelines-tab.spec", "number 49999", "zebra crossing", "worker:cloud stage:landed area42", ""] {
            let t = Instant::now();
            let v = ask_as(&x, &me, q);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            println!("pipelines search over {} things: {q:?} found {} in {ms:.1} ms", x.docs.len(), v["total"]);
            assert!(ms < 6000.0, "{q:?} took {ms} ms");
        }
        assert_eq!(ask_as(&x, &me, "number 49999")["total"], json!(1));
    }
}
