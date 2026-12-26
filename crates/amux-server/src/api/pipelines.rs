//! Pipelines: every land in flight and finished, for the global tab and each worker's own.
//!
//! Owner, 2026-12-25 (MSG-166779): "a global tab in amux ui that showcases everything for
//! every worker with full attribution, state, etc. as well as a worker tab", with
//! "infrastructure reconciliation, automated workflows, release history and runner capacity".
//!
//! `GET /api/pipelines[?worker=][&group=][&repo=][&state=][&where=][&day=YYYY-MM-DD]`
//! joins what amux already records (api/pipelines_data.rs reads it) and keeps no record of its own:
//!
//! - `lands`: one row per land. In flight from the land gate's lines, the runner pool and the
//!   merge queues; finished from origin/main's commits (their `Amux-Session` and
//!   `Amux-Request` trailers), the land log's timings, the gate's verdicts and the builder's
//!   deploy record. A finished land on main is one commit.
//! - `calendar`: 53 weeks of lands per day under the same filters.
//! - `capacity`, `workflows`, `reconciliation`: GitHub, one cached read a minute for everyone.
//! - `releases`: the commits each deploy of this server carried.
//! - `spend`: what it cost and the owner's budgets (api/pipelines_spend.rs); `top.spend` is
//!   today's, for the first screen.
//! - `audit`: the CI/CD audit's figures, as `scripts/cicd-audit.py` last wrote them.
//! - `sources`: for each record, whether it was read, how much it held, and why not.
//!
//! `limit` and `offset` page the rows, `land=<id>` answers one row whole, `parts=a,b` answers only
//! those sections, and `compact=1` is the first screen: `top` and the rows with only the stages
//! that have a time. A phone reads that first and the rest when it is looked at.
//!
//! A row names its `source` and `kind`, so an app's release or a reconcile run can stand beside
//! a land: the fields are listed in docs/design/pipelines.md.
//!
//! WHO SEES WHAT follows the worker list (`/api/sessions`): a member with a worker or group
//! grant sees those workers' lands; a worker does not see isolated workers; an isolated
//! worker sees its own. Where a wait or a release names somebody the viewer may not see, it
//! says "another worker".
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::pipelines_data::{self as data, Active, Commit, Deploy, InFlight, Live, LogRow, Logs, Receipt, Repo, Workers};
use super::{pipelines_bottleneck as bottleneck, pipelines_changes as changes, pipelines_priority as priority, pipelines_releases as releases_view, pipelines_spend as spend, pipelines_trail as trail, pipelines_usage as usage, AppState};

const STAGES: [&str; 7] = ["queued", "gate", "pool", "review", "push", "build", "live"];
/// Where a stage can have run. `local` is the machine this server is on.
pub(crate) const PLACES: [&str; 5] = ["local", "gke", "github", "hetzner", "unknown"];
const PARTS: [&str; 12] = ["asked", "usage", "bottleneck", "overview", "lands", "calendar", "capacity", "workflows", "reconciliation", "releases", "audit", "spend"];
/// A land this long in one stage is called out as stuck.
const STUCK_S: i64 = 1800;
/// The owner's target for a land, from its start to live.
const TARGET_S: i64 = 120;
pub(crate) const RECEIPT_DAYS: i64 = 30;
const RELEASES: usize = 40;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/pipelines", axum::routing::get(list))
        .route("/api/pipelines/budgets", axum::routing::get(spend::list_budgets).put(spend::put_budget))
        .route("/api/pipelines/search", axum::routing::get(super::pipelines_search::get))
        .route("/api/pipelines/priority", axum::routing::get(priority::list).put(priority::put))
}

// ---------------------------------------------------------------------------
// Who is looking, and at what
// ---------------------------------------------------------------------------

/// Whose lands this caller may see.
pub(crate) struct Viewer {
    scope: Option<super::org::MemberScope>,
    /// A worker calling as itself.
    peer: Option<String>,
    isolated: bool,
}

impl Viewer {
    /// The owner, or the server reading for itself.
    pub(crate) fn everyone() -> Self {
        Self { scope: None, peer: None, isolated: false }
    }
    #[cfg(test)]
    pub(crate) fn worker(name: &str, isolated: bool) -> Self {
        Self { scope: None, peer: Some(name.to_string()), isolated }
    }
    pub(crate) fn is_owner(&self) -> bool {
        self.scope.is_none() && self.peer.is_none()
    }
    pub(crate) fn of(headers: &HeaderMap) -> Self {
        let peer = super::sessions_legacy::caller_is_peer(headers).then(|| super::session_verbs::hdr_worker(headers)).filter(|w| !w.is_empty());
        let isolated = peer.as_deref().is_some_and(super::session_verbs::session_is_isolated);
        Self { scope: super::org::local_member_scope(headers).filter(|s| !s.is_global()), peer, isolated }
    }
    /// For a log line.
    pub(crate) fn name(&self) -> &str {
        self.peer.as_deref().unwrap_or(if self.scope.is_some() { "a member" } else { "the owner" })
    }
    /// Whether this caller may read what was said to worker `name`, and its work.
    pub(crate) fn sees(&self, workers: &Workers, name: &str) -> bool {
        let now = workers.current(name);
        if let Some(s) = &self.scope {
            return !name.is_empty() && s.allows_worker(now);
        }
        match &self.peer {
            None => true,
            Some(me) if self.isolated => now == me,
            Some(me) => now == me || !workers.by_name.get(now).is_some_and(|w| w.isolated),
        }
    }
    /// Runner capacity and workflow runs belong to no worker, so they are for a viewer of the
    /// whole workspace.
    pub(crate) fn whole(&self) -> bool {
        self.scope.is_none() && !self.isolated
    }
}

/// A change that stopped stays among what is coming for a day, on the page and in its search.
pub(crate) const STOPPED_STAYS_S: i64 = 86400;

#[derive(Default)]
struct Filter {
    worker: Option<String>,
    group: Option<String>,
    repo: Option<String>,
    state: Option<String>,
    /// local, gke, github, hetzner or unknown: some stage of the land ran there.
    place: Option<String>,
    day: Option<chrono::NaiveDate>,
    limit: usize,
    offset: usize,
    /// One row, by its id.
    land: Option<String>,
    compact: bool,
    /// What the overview's table is grouped by.
    by: String,
    /// The reviewer, or whoever else a change waits on.
    waiting_on: Option<String>,
    phase: Option<String>,
    /// nearest (to live, the default for upcoming), waiting or worker.
    sort: Option<String>,
    parts: Option<Vec<String>>,
}

impl Filter {
    fn of(q: &HashMap<String, String>) -> Result<Self, String> {
        let get = |k: &str| q.get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let day = match get("day") {
            None => None,
            Some(d) => Some(chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").map_err(|_| format!("day is YYYY-MM-DD, got {d:?}"))?),
        };
        let state = get("state");
        if let Some(s) = state.as_deref() {
            if !STAGES.contains(&s) && !["upcoming", "released", "active", "open", "failed", "landed", "finished"].contains(&s) {
                return Err(format!("state is one of upcoming, released, active, finished, failed, landed, {}; got {s:?}", STAGES.join(", ")));
            }
        }
        let place = get("where");
        if place.as_deref().is_some_and(|p| !PLACES.contains(&p)) {
            return Err(format!("where is one of {}; got {:?}", PLACES.join(", "), place.unwrap_or_default()));
        }
        let compact = get("compact").is_some_and(|v| v != "0");
        let parts: Option<Vec<String>> = get("parts").map(|v| v.split(',').map(|p| p.trim().to_string()).collect());
        if let Some(bad) = parts.iter().flatten().find(|p| !PARTS.contains(&p.as_str())) {
            return Err(format!("parts are {}; got {bad:?}", PARTS.join(", ")));
        }
        let by = get("by").unwrap_or_else(|| "group".into());
        if !changes::GROUPINGS.contains(&by.as_str()) {
            return Err(format!("by is one of {}; got {by:?}", changes::GROUPINGS.join(", ")));
        }
        let phase = get("phase");
        if phase.as_deref().is_some_and(|p| !changes::PHASES.contains(&p)) {
            return Err(format!("phase is one of {}; got {:?}", changes::PHASES.join(", "), phase.unwrap_or_default()));
        }
        let sort = get("sort");
        if sort.as_deref().is_some_and(|s| !["nearest", "waiting", "worker", "newest", "priority"].contains(&s)) {
            return Err(format!("sort is nearest, waiting, newest, priority or worker; got {:?}", sort.unwrap_or_default()));
        }
        Ok(Self {
            place,
            worker: get("worker"), group: get("group").map(|g| g.to_lowercase()), repo: get("repo"), state, day,
            limit: get("limit").and_then(|n| n.parse().ok()).unwrap_or(if compact { 30 } else { 150 }).clamp(1, 500),
            offset: get("offset").and_then(|n| n.parse().ok()).unwrap_or(0),
            land: get("land"),
            compact,
            by,
            waiting_on: get("waiting_on"),
            phase,
            sort,
            parts,
        })
    }
    /// Whether this answer carries a section. The compact form is the lands alone unless asked.
    fn part(&self, name: &str) -> bool {
        match &self.parts {
            Some(p) => p.iter().any(|x| x == name),
            None => name == "lands" || (matches!(name, "overview" | "bottleneck") && self.compact) || (!self.compact && self.land.is_none()),
        }
    }
    fn by_worker(&self) -> bool {
        self.worker.is_some() || self.group.is_some()
    }
    fn wants_repo(&self, r: &Repo) -> bool {
        self.repo.as_deref().is_none_or(|x| x == r.name)
    }
    fn wants_place(&self, row: &Value) -> bool {
        self.place.as_deref().is_none_or(|p| row["stages"].as_array().into_iter().flatten().any(|s| s["where"].as_str() == Some(p)))
    }
    fn wants_change(&self, row: &Value) -> bool {
        self.phase.as_deref().is_none_or(|p| row["phase"].as_str() == Some(p)) && self.waiting_on.as_deref().is_none_or(|w| row["waiting_on"]["name"].as_str() == Some(w))
    }
    fn wants_state(&self, row: &Value) -> bool {
        let (state, stage) = (row["state"].as_str().unwrap_or(""), row["stage"].as_str().unwrap_or(""));
        match self.state.as_deref() {
            None => true,
            // On its way to production: in flight, or stopped so recently that somebody is on it.
            Some("upcoming") => state == "active" || (state == "failed" && row["elapsed_s"].as_i64().is_some_and(|s| s < STOPPED_STAYS_S)),
            Some("released") => matches!(state, "landed" | "live"),
            Some("finished") => state != "active",
            Some("active") => state == "active",
            Some("open") => matches!(state, "active" | "failed"),
            Some("landed") => matches!(state, "landed" | "live"),
            Some("failed") => state == "failed",
            Some("live") => state == "live",
            Some(s) => state == "active" && stage == s,
        }
    }
}

struct Ctx<'a> {
    workers: &'a Workers,
    viewer: &'a Viewer,
    filter: &'a Filter,
    now: i64,
}

impl Ctx<'_> {
    fn wants(&self, worker: &str) -> bool {
        let f = self.filter;
        self.viewer.sees(self.workers, worker)
            && f.worker.as_deref().is_none_or(|w| self.workers.current(worker) == self.workers.current(w))
            && f.group.as_deref().is_none_or(|g| self.workers.groups(worker).iter().any(|x| x == g))
    }
    fn who(&self, worker: &str) -> String {
        if worker.is_empty() {
            "someone with no worker name".into()
        } else if self.viewer.sees(self.workers, worker) {
            self.workers.current(worker).to_string()
        } else {
            "another worker".into()
        }
    }
    fn worker_json(&self, worker: &str) -> Value {
        if worker.is_empty() { Value::Null } else { json!(self.workers.current(worker)) }
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

fn stage(name: &str, state: &str, at: Option<i64>, secs: Option<i64>) -> Value {
    json!({"name": name, "state": state, "at": at, "secs": secs.map(|s| s.max(0))})
}

/// Where each stage ran, when it ended, and whether its time was waiting or working. A stage
/// that ran with no record of where says "unknown"; one that has not run says nothing.
struct Ran<'a> {
    pool_runner: Option<&'a str>,
    pool_work: Option<i64>,
    tests_on_ci: bool,
    /// The builder's word for how it got the binary.
    deploy: Option<&'a str>,
}

fn locate(mut stages: Vec<Value>, ran: &Ran) -> Vec<Value> {
    for s in &mut stages {
        let name = s["name"].as_str().unwrap_or("").to_string();
        let state = s["state"].as_str().unwrap_or("").to_string();
        let secs = s["secs"].as_i64();
        s["end"] = match (state.as_str(), s["at"].as_i64(), secs) {
            ("done", Some(at), Some(n)) => json!(at + n),
            _ => Value::Null,
        };
        // What part of the stage was work. The rest of it was waiting.
        let work = match name.as_str() {
            "queued" => secs.map(|_| 0),
            "push" => secs.map(|n| (n - s["waited"].as_i64().unwrap_or(0)).max(0)),
            "pool" => ran.pool_work.map(|w| w.min(secs.unwrap_or(w))),
            _ => secs,
        };
        s["work_s"] = json!(work);
        s["wait_s"] = json!(secs.zip(work).map(|(s, w)| s - w));
        if !matches!(state.as_str(), "done" | "active" | "failed") {
            s["where"] = Value::Null;
            continue;
        }
        s["where"] = json!(match name.as_str() {
            "pool" => ran.pool_runner.map(data::place_of).unwrap_or("unknown"),
            "gate" if ran.tests_on_ci => "github",
            "build" | "live" => match ran.deploy { Some("prebuilt") => "unknown", _ => "local" },
            _ => "local",
        });
        if name == "pool" {
            s["runner"] = json!(ran.pool_runner);
        }
    }
    stages
}

fn commit_url(repo: Option<&Repo>, sha: &str) -> Value {
    match repo.and_then(|r| r.url.as_ref()) {
        Some(u) if sha.len() == 40 => json!(format!("{u}/commit/{sha}")),
        _ => Value::Null,
    }
}

fn active_row(cx: &Ctx, a: &Active, repo: Option<&Repo>, commit: Option<&Commit>, waited: Option<i64>) -> Value {
    let here = STAGES.iter().position(|s| *s == a.stage).unwrap_or(0);
    let stages: Vec<Value> = STAGES.iter().enumerate().map(|(i, s)| match i {
        // The step before this one ended when this one began; earlier ones are not written down.
        i if i < here && i + 1 == here && a.started < a.since => stage(s, "done", Some(a.started), Some(a.since - a.started)),
        // The line it stood in for its slot, which it wrote down when it got one.
        0 if here > 0 && waited.is_some() => stage(s, "done", None, waited),
        i if i < here => stage(s, "done", None, None),
        i if i == here => stage(s, "active", Some(a.since), Some(cx.now - a.since)),
        _ => stage(s, "todo", None, None),
    }).collect();
    let sha = commit.map(|c| c.sha.as_str()).unwrap_or(&a.sha);
    json!({
        "id": a.id, "source": "amux", "kind": "land", "state": "active", "stage": a.stage,
        "phase": changes::phase("active", &a.stage), "waiting_on": changes::waits_on(a), "reviews": [], "reviews_recorded": false, "repo": repo.map(|r| r.name.as_str()),
        "sha": if sha.is_empty() { Value::Null } else { json!(sha) }, "subject": commit.map(|c| c.subject.as_str()),
        // A composed land's commit is not on GitHub, so it links nowhere until it lands.
        "commit_url": Value::Null, "worker": cx.worker_json(&a.worker), "author": commit.map(|c| c.author.as_str()),
        "groups": cx.workers.groups(&a.worker), "requests": commit.map(|c| c.requests.clone()).unwrap_or_default(),
        "trace": commit.map(|c| c.trace.as_str()), "conversation": commit.map(|c| c.conversation.as_str()),
        "dir": a.dir, "idle": a.wait.idle(), "committed_at": commit.map(|c| c.ts),
        "since": a.since, "started": a.started, "elapsed_s": (cx.now - a.since).max(0), "total_s": (cx.now - a.started).max(0),
        "waiting_for": a.wait.say(&|w| cx.who(w)),
        // The same with nobody named, for the search index, which every viewer shares.
        "waiting_plain": a.wait.say(&|_| "another worker".into()),
        "stages": locate(stages, &Ran { pool_runner: a.runner.as_deref(), pool_work: a.wait.idle().then_some(0), tests_on_ci: false, deploy: None }), "run_url": a.run_url, "receipt": Value::Null,
        "landed_at": Value::Null, "live_at": Value::Null,
    })
}

fn receipt_json(r: &Receipt) -> Value {
    json!({"id": r.id, "pass": r.pass, "at": r.at, "secs": r.secs, "blocked_by": r.blocked_by, "review_usd": r.review_usd, "path": format!("land-gate/receipts/{}.json", r.id)})
}

/// Where a commit on main stands: its stage, its state, when it went live and, when it is
/// not live yet, why.
fn landed_state(live: Option<Live>, gate: Option<&Value>) -> (&'static str, &'static str, Option<i64>, Option<String>) {
    match live {
        None => ("push", "landed", None, Some("On main. This server does not record this repository's production deploys.".into())),
        Some(Live::Before) => ("live", "live", None, None),
        Some(Live::At(t)) => ("live", "live", Some(t), None),
        Some(Live::NotYet) => {
            let why = match gate.and_then(|g| g["tip_state"].as_str()) {
                Some("pending") => "CI on main, which is still running; the builder deploys the newest commit that passes",
                Some("red") => "main to pass CI; its newest commit is failing",
                Some(_) => "the builder to build this commit and swap it in",
                None => "the builder; its CI gate has not been recorded here",
            };
            ("build", "active", None, Some(why.into()))
        }
    }
}

/// How long this worker's gate waited in line before `at`, from the line it writes when it gets
/// its slot. `within` bounds how long before `at` that can have been.
fn slot_wait(logs: &Logs, worker: &str, at: i64, within: i64) -> Option<i64> {
    logs.gate.as_ref()?.iter().rev().skip_while(|r| r.ts > at + 60).take_while(|r| r.ts >= at - within)
        .find(|r| r.what == "slot_wait" && r.worker == worker).and_then(|r| r.kv.get("waited_s")?.parse().ok())
}

/// The merge step with the part of it that was spent behind other lands.
fn merged(mut s: Value, wait: Option<i64>) -> Value {
    s["waited"] = json!(wait);
    s
}

struct Joins<'a> {
    /// land.log's finished lands by the first 7 characters of their sha.
    timeline: HashMap<&'a str, Vec<&'a LogRow>>,
    receipts: &'a [Receipt],
    gate: Option<&'a Value>,
    /// How the deploy at each time got its binary.
    deploys: HashMap<i64, &'a str>,
    /// GitHub's runner name by run id.
    runner_of: &'a Value,
    logs: &'a Logs,
}

impl Joins<'_> {
    fn runner(&self, receipt: Option<&Receipt>) -> Option<&str> {
        let id = receipt.filter(|r| r.pool_secs.is_some())?.run_url.as_deref().and_then(data::run_id)?;
        self.runner_of[id].as_str().filter(|n| !n.is_empty())
    }
}

fn landed_row(cx: &Ctx, j: &Joins, repo: &Repo, c: &Commit, live: Option<Live>) -> Value {
    let (stage_now, state, live_at, waiting) = landed_state(live, j.gate);
    let t = j.timeline.get(c.sha.get(..7).unwrap_or("")).and_then(|v| v.iter().find(|r| {
        r.key == repo.key && r.what == "landed" && r.kv.get("sha").is_some_and(|s| c.sha.starts_with(s.as_str()))
    }));
    let secs = |k: &str| t.and_then(|r| r.kv.get(k)).and_then(|v| v.parse::<i64>().ok());
    let sum = |ks: &[&str]| ks.iter().filter_map(|k| secs(k)).reduce(|a, b| a + b);
    // The gate judged this subject for this worker shortly before the commit landed.
    // By patch first, which a rebase and a land of several commits both keep; then by title.
    let near = |r: &&Receipt| r.pass && r.at <= c.ts + 3600 && c.ts - r.at < 2 * 86400;
    let patch = data::patch_of(&c.sha);
    let receipt = patch.as_ref().and_then(|p| j.receipts.iter().filter(near).find(|r| r.patches.contains(p)))
        .or_else(|| j.receipts.iter().filter(near).find(|r| !c.subject.is_empty() && r.subject == c.subject && cx.workers.current(&r.worker) == cx.workers.current(&c.worker)));
    let known = |name: &str, at: Option<i64>, s: Option<i64>| stage(name, if s.is_some() { "done" } else { "unmeasured" }, at, s);
    let has_live = live.is_some();
    let stages = vec![
        known("queued", None, receipt.and_then(|r| slot_wait(j.logs, &r.worker, r.at - r.secs, 86400))),
        // A repository with no land gate checks a change before it joins the merge queue.
        known("gate", receipt.map(|r| r.at - r.secs), secs("gate_s").or(receipt.map(|r| r.secs)).or(secs("enqueue_s").filter(|_| !repo.has_gate))),
        match receipt { Some(r) if r.pool_secs.is_none() => stage("pool", "skipped", None, None), r => known("pool", None, r.and_then(|r| r.pool_secs)) },
        known("review", None, receipt.and_then(|r| r.review_secs)),
        merged(stage("push", "done", Some(c.ts), sum(&["queued_s", "lease_wait_s", "compose_s", "push_s"])), sum(&["queued_s", "lease_wait_s"])),
        if !has_live { stage("build", "unmeasured", None, None) }
            else if state == "active" { stage("build", "active", Some(c.ts), Some(cx.now - c.ts)) }
            else { known("build", Some(c.ts), live_at.map(|t| t - c.ts)) },
        if !has_live { stage("live", "unmeasured", None, None) }
            else if state == "active" { stage("live", "todo", None, None) }
            else { stage("live", "done", live_at, None) },
    ];
    let since = live_at.unwrap_or(c.ts);
    json!({
        "id": format!("commit/{}", c.sha), "source": "amux", "kind": "land", "state": state, "stage": stage_now,
        "phase": changes::phase(state, stage_now), "waiting_on": if state == "active" { json!({"kind": "runner", "name": "the builder"}) } else { Value::Null },
        // The receipt is for this very change: the version its review saw is the one that landed.
        "reviews": receipt.and_then(|r| changes::automatic_review(r, true)).into_iter().collect::<Vec<_>>(), "reviews_recorded": false, "repo": repo.name, "sha": c.sha, "subject": c.subject,
        "commit_url": commit_url(Some(repo), &c.sha), "worker": cx.worker_json(&c.worker), "author": c.author,
        "groups": cx.workers.groups(&c.worker), "requests": c.requests, "trace": c.trace, "conversation": c.conversation, "since": since,
        "started": secs("total_s").map(|s| t.map(|r| r.ts).unwrap_or(c.ts) - s), "elapsed_s": (cx.now - since).max(0),
        "total_s": live_at.map(|t| (t - c.ts).max(0) + secs("total_s").unwrap_or(0)).or(secs("total_s")),
        "waiting_for": waiting,
        "stages": locate(stages, &Ran {
            pool_runner: j.runner(receipt), pool_work: receipt.and_then(|r| r.pool_work_secs), tests_on_ci: receipt.is_some_and(|r| r.tests_on_ci),
            deploy: live_at.and_then(|t| j.deploys.get(&t).copied()),
        }),
        "run_url": receipt.and_then(|r| r.run_url.clone()),
        "receipt": receipt.map(receipt_json), "patch_id": receipt.map(|r| r.id.as_str()), "landed_at": c.ts, "live_at": live_at, "committed_at": c.ts,
    })
}

/// A land that did not make it, from the gate's verdict or the land log.
struct Failure<'a> {
    row: &'a LogRow,
    repo: &'a Repo,
    sha: String,
    receipt: Option<&'a Receipt>,
}

fn failed_row(cx: &Ctx, j: &Joins, f: &Failure, commit: Option<&Commit>, tries: usize, since_then: Option<&str>) -> Value {
    let kv = &f.row.kv;
    let blocked: Vec<String> = f.receipt.map(|r| r.blocked_by.clone()).unwrap_or_else(|| {
        kv.get("blocked_by").map(|b| b.split(',').filter(|x| *x != "-").map(str::to_string).collect()).unwrap_or_default()
    });
    let at_gate = f.row.what == "gate_fail";
    let secs = kv.get(if at_gate { "secs" } else { "total_s" }).and_then(|s| s.parse::<i64>().ok());
    let failed_at = if !at_gate { "push" } else if blocked.iter().any(|b| b == "pool") { "pool" } else if blocked == ["review"] { "review" } else { "gate" };
    let here = STAGES.iter().position(|s| *s == failed_at).unwrap_or(1);
    let stages: Vec<Value> = STAGES.iter().enumerate().map(|(i, s)| match i {
        i if i == here => stage(s, "failed", Some(f.row.ts), match *s { "pool" => f.receipt.and_then(|r| r.pool_secs), "review" => f.receipt.and_then(|r| r.review_secs), _ => None }.or(secs)),
        i if i < here => stage(s, "unmeasured", None, None),
        _ => stage(s, "todo", None, None),
    }).collect();
    let why = if at_gate {
        format!("Stopped by {}", if blocked.is_empty() { "the land gate".into() } else { blocked.join(" and ") })
    } else {
        format!("The land ended before it pushed (exit {})", kv.get("rc").map(String::as_str).unwrap_or("not recorded"))
    };
    let subject = commit.map(|c| c.subject.clone()).or_else(|| f.receipt.map(|r| r.subject.clone())).filter(|s| !s.is_empty());
    json!({
        "id": format!("failed/{}/{}", f.row.ts, f.sha), "source": "amux", "kind": "land", "state": "failed", "stage": failed_at,
        "phase": "stopped", "waiting_on": if blocked.iter().any(|b| b == "owner") { json!({"kind": "person", "name": "the owner"}) }
            else if f.row.worker.is_empty() { Value::Null } else { json!({"kind": "worker", "name": cx.workers.current(&f.row.worker)}) },
        "reviews": f.receipt.and_then(|r| changes::automatic_review(r, true)).into_iter().collect::<Vec<_>>(), "reviews_recorded": false, "repo": f.repo.name,
        "sha": f.sha, "subject": subject, "commit_url": Value::Null, "worker": cx.worker_json(&f.row.worker),
        "author": commit.map(|c| c.author.as_str()), "groups": cx.workers.groups(&f.row.worker),
        "requests": commit.map(|c| c.requests.clone()).unwrap_or_default(), "trace": commit.map(|c| c.trace.as_str()), "conversation": commit.map(|c| c.conversation.as_str()), "since": f.row.ts,
        "started": secs.map(|s| f.row.ts - s), "elapsed_s": (cx.now - f.row.ts).max(0), "total_s": secs, "waiting_for": why,
        "stages": locate(stages, &Ran { pool_runner: j.runner(f.receipt), pool_work: f.receipt.and_then(|r| r.pool_work_secs), tests_on_ci: f.receipt.is_some_and(|r| r.tests_on_ci), deploy: None }),
        "run_url": f.receipt.and_then(|r| r.run_url.clone()), "receipt": f.receipt.map(receipt_json),
        "landed_at": Value::Null, "live_at": Value::Null, "tries": tries, "since_then": since_then,
    })
}

// ---------------------------------------------------------------------------
// The calendar
// ---------------------------------------------------------------------------

pub(crate) fn midnight(d: chrono::NaiveDate) -> i64 {
    use chrono::TimeZone;
    let t = d.and_hms_opt(0, 0, 0).unwrap_or_default();
    // A zone that skips midnight on a clock change starts that day an hour later.
    chrono::Local.from_local_datetime(&t).earliest().map(|x| x.timestamp())
        .unwrap_or_else(|| chrono::Local.from_utc_datetime(&t).timestamp())
}

/// The first Sunday of a 53-week grid that ends in this week.
fn grid_start(today: chrono::NaiveDate) -> chrono::NaiveDate {
    use chrono::Datelike;
    today - chrono::Duration::days(i64::from(today.weekday().num_days_from_sunday()) + 52 * 7)
}

struct Day {
    landed: u32,
    to_live: Vec<i64>,
    failed: u32,
}

/// The first moment failures were written down for this repository.
fn failures_from(logs: &Logs, repo: &Repo) -> Option<i64> {
    if repo.has_gate {
        logs.gate.as_ref().and_then(|g| g.first()).map(|r| r.ts)
    } else {
        logs.land.as_ref().and_then(|l| l.iter().find(|r| r.key == repo.key)).map(|r| r.ts)
    }
}

/// The failure rows of one repository: the gate's verdicts where it has a land gate, else the
/// lands that ended before their push.
fn failures<'a>(logs: &'a Logs, repo: &'a Repo) -> Box<dyn Iterator<Item = &'a LogRow> + 'a> {
    if repo.has_gate {
        Box::new(logs.gate.iter().flat_map(|g| g.iter()).filter(|r| r.what == "gate_fail"))
    } else {
        Box::new(logs.land.iter().flatten().filter(move |r| r.what == "failed" && r.key == repo.key))
    }
}

fn calendar(cx: &Ctx, repos: &[Arc<Repo>], live: &HashMap<String, Vec<Live>>, logs: &Logs, today: chrono::NaiveDate) -> Value {
    let start = grid_start(today);
    let n = (today - start).num_days() as usize + 1;
    let edges: Vec<i64> = (0..=n as i64).map(|i| midnight(start + chrono::Duration::days(i))).collect();
    let day_of = |ts: i64| match edges.partition_point(|e| *e <= ts) {
        0 => None,
        i if i > n => None,
        i => Some(i - 1),
    };
    let mut days: Vec<Day> = (0..n).map(|_| Day { landed: 0, to_live: vec![], failed: 0 }).collect();
    let picked: Vec<&Arc<Repo>> = repos.iter().filter(|r| cx.filter.wants_repo(r)).collect();
    let narrowed = cx.filter.by_worker() || !cx.viewer.whole();
    let mut considered = 0usize;
    for r in &picked {
        let wants: Vec<bool> = r.workers.iter().map(|w| cx.wants(w)).collect();
        let lives = live.get(&r.key);
        for (i, m) in r.marks.iter().enumerate() {
            considered += 1;
            if !wants[m.worker as usize] {
                continue;
            }
            let Some(d) = day_of(m.ts) else { continue };
            days[d].landed += 1;
            if let Some(Live::At(t)) = lives.and_then(|l| l.get(i)) {
                days[d].to_live.push((t - m.ts).max(0));
            }
        }
        for f in failures(logs, r).filter(|f| cx.wants(&f.worker)) {
            if let Some(d) = day_of(f.ts) {
                days[d].failed += 1;
            }
        }
    }
    // A day is measured once some repository in view had a record of it: its first commit, and
    // for one worker's days, the first commit that names its worker.
    let from = picked.iter().filter_map(|r| if narrowed { r.first_named } else { r.born }).min();
    let fail_from = picked.iter().filter_map(|r| failures_from(logs, r)).min();
    let total: u32 = days.iter().map(|d| d.landed).sum();
    let out: Vec<Value> = days.iter_mut().enumerate().map(|(i, d)| {
        let measured = from.is_some_and(|f| edges[i + 1] > f);
        d.to_live.sort_unstable();
        json!({
            "day": (start + chrono::Duration::days(i as i64)).to_string(), "measured": measured,
            "landed": measured.then_some(d.landed),
            "failed": fail_from.is_some_and(|f| edges[i + 1] > f).then_some(d.failed),
            "p95_live_s": d.to_live.get((d.to_live.len() * 95).div_ceil(100).saturating_sub(1)),
            "median_live_s": d.to_live.get(d.to_live.len().saturating_sub(1) / 2),
        })
    }).collect();
    json!({
        "measured": from.is_some(), "n_considered": considered,
        "why_unmeasured": from.is_none().then(|| if narrowed && picked.iter().any(|r| r.born.is_some()) { "no commit on main names its worker" } else { "no repository's main could be read" }),
        "counts": "commits on origin/main, by the day they landed in this server's time zone",
        "live_counts": "from the push to main until this server runs the commit",
        "total": total, "from": start.to_string(), "to": today.to_string(),
        "recorded_from": from, "failures_from": fail_from, "days": out,
    })
}

// ---------------------------------------------------------------------------
// GitHub sections and releases
// ---------------------------------------------------------------------------

/// The name GitHub knows a run's commit by, joined to the worker who made it.
type Known = HashMap<String, Commit>;

fn run_json(cx: &Ctx, run: &Value, slug: &str, known: &Known) -> Value {
    let mut r = run.clone();
    let c = known.get(run["sha"].as_str().unwrap_or(""));
    r["repo"] = json!(slug);
    r["worker"] = c.map(|c| if cx.viewer.sees(cx.workers, &c.worker) { cx.worker_json(&c.worker) } else { json!("another worker") }).unwrap_or(Value::Null);
    r["subject"] = json!(c.map(|c| c.subject.as_str()));
    r
}

fn github_rows<'a>(gh: &'a Value, kind: &str) -> Vec<(&'a str, &'a Value)> {
    gh[kind].as_object().map(|o| o.iter().map(|(k, v)| (k.as_str(), v)).collect()).unwrap_or_default()
}

/// Why a GitHub section has nothing, or None when it was read.
fn github_why(cx: &Ctx, gh: &Value, kind: &str) -> Option<String> {
    if !cx.viewer.whole() {
        return Some("shared by the whole workspace, so it is outside your access".into());
    }
    if gh.is_null() {
        return Some("GitHub has not answered yet".into());
    }
    let rows = github_rows(gh, kind);
    if rows.iter().any(|(_, v)| v["rows"].is_array()) {
        return None;
    }
    gh["why"].as_str().map(str::to_string)
        .or_else(|| rows.iter().find_map(|(_, v)| v["why"].as_str().map(str::to_string)))
        .or_else(|| Some("no repository here has one to read".into()))
}

fn workflows(cx: &Ctx, gh: &Value, known: &Known) -> Value {
    let why = github_why(cx, gh, "runs");
    let mut considered = 0;
    let mut out: Vec<Value> = Vec::new();
    for (slug, v) in github_rows(gh, "runs").into_iter().filter(|_| why.is_none()) {
        if cx.filter.repo.as_deref().is_some_and(|r| r != slug) {
            continue;
        }
        let mut by: Vec<(&str, Vec<&Value>)> = Vec::new();
        for r in v["rows"].as_array().into_iter().flatten() {
            considered += 1;
            if cx.filter.by_worker() && !known.get(r["sha"].as_str().unwrap_or("")).is_some_and(|c| cx.wants(&c.worker)) {
                continue;
            }
            let name = r["workflow"].as_str().unwrap_or("");
            match by.iter_mut().find(|(n, _)| *n == name) {
                Some((_, rows)) => rows.push(r),
                None => by.push((name, vec![r])),
            }
        }
        for (name, rows) in by {
            let count = |s: &str| rows.iter().filter(|r| r["status"] == json!(s) || r["conclusion"] == json!(s)).count();
            out.push(json!({
                "repo": slug, "workflow": name, "read": rows.len(),
                "running": count("in_progress"), "queued": count("queued") + count("pending") + count("waiting"),
                "passed": count("success"), "failed": count("failure"),
                "runs": rows.iter().take(12).map(|r| run_json(cx, r, slug, known)).collect::<Vec<_>>(),
            }));
        }
    }
    json!({"measured": why.is_none(), "why_unmeasured": why, "n_considered": considered, "at": gh["tried"], "counts": "the newest 100 runs of each repository", "workflows": out})
}

fn reconciliation(cx: &Ctx, gh: &Value, known: &Known) -> Value {
    let why = github_why(cx, gh, "reconcile");
    let runs: Vec<Value> = github_rows(gh, "reconcile").into_iter().filter(|_| why.is_none())
        .filter(|(slug, _)| cx.filter.repo.as_deref().is_none_or(|r| r == *slug))
        .flat_map(|(slug, v)| v["rows"].as_array().into_iter().flatten().map(|r| run_json(cx, r, slug, known)).collect::<Vec<_>>())
        .collect();
    json!({"measured": why.is_none(), "why_unmeasured": why, "n_considered": runs.len(), "workflow": "substrate-reconcile.yml", "runs": runs})
}

fn capacity(cx: &Ctx, gh: &Value, inflight: &InFlight) -> Value {
    let whole = cx.viewer.whole();
    let why = github_why(cx, gh, "runs");
    let mut pools: Vec<Value> = Vec::new();
    for (slug, v) in github_rows(gh, "runs").into_iter().filter(|_| why.is_none()) {
        let rows: Vec<&Value> = v["rows"].as_array().into_iter().flatten().collect();
        let n = |land: bool, st: &[&str]| rows.iter().filter(|r| (r["workflow"] == json!("land")) == land && st.contains(&r["status"].as_str().unwrap_or(""))).count();
        const WAITING: &[&str] = &["queued", "pending", "waiting", "requested"];
        // Runner state is a separate permission; without it only the runs are known.
        let own = &gh["runners"][slug];
        let listed = own["rows"].as_array();
        let online = listed.map(|a| a.iter().filter(|r| r["online"] == json!(true)).count());
        let busy = listed.map(|a| a.iter().filter(|r| r["busy"] == json!(true)).count());
        if listed.is_some_and(|a| !a.is_empty()) || rows.iter().any(|r| r["workflow"] == json!("land")) {
            pools.push(json!({
                "repo": slug, "name": "Land runners", "busy": busy.unwrap_or_else(|| n(true, &["in_progress"])), "queued": n(true, WAITING),
                "idle": online.zip(busy).map(|(o, b)| o.saturating_sub(b)), "maximum": listed.map(Vec::len),
                "why_unmeasured": listed.is_none().then(|| format!("idle and maximum: {}", own["why"].as_str().unwrap_or("GitHub has not been asked yet"))),
            }));
        }
        pools.push(json!({
            "repo": slug, "name": "GitHub workflow runs", "busy": n(false, &["in_progress"]), "queued": n(false, WAITING), "idle": Value::Null, "maximum": Value::Null,
            "why_unmeasured": "idle and maximum: GitHub does not publish them for its hosted runners",
        }));
    }
    let lines: Vec<Value> = inflight.lines.iter().filter(|_| whole).map(|l| json!({"name": l.name, "busy": l.busy, "queued": l.waiting})).collect();
    json!({
        "measured": why.is_none(), "why_unmeasured": why, "n_considered": pools.len(), "pools": pools,
        "lines": {"measured": whole && inflight.measured, "n_considered": lines.len(),
                  "why_unmeasured": if !whole { Some("outside your access") } else if !inflight.measured { Some("this machine has no land locks folder") } else { None }, "rows": lines},
    })
}

fn releases(cx: &Ctx, repos: &[Arc<Repo>], deploys: Option<&[Deploy]>) -> Value {
    let Some(deploys) = deploys else {
        return json!({"measured": false, "n_considered": 0, "why_unmeasured": "the builder has recorded no deploy on this server", "rows": []});
    };
    let mut rows: Vec<Value> = Vec::new();
    for r in repos.iter().filter(|r| cx.filter.wants_repo(r)) {
        let wanted: HashSet<u64> = deploys.iter().map(|d| data::sha_key(&d.sha)).collect();
        let at: HashMap<u64, usize> = r.marks.iter().enumerate().filter(|(_, m)| wanted.contains(&m.key)).map(|(i, m)| (m.key, i)).collect();
        let total = r.marks.len();
        let mut last: Option<usize> = None;
        for d in deploys {
            let Some(&p) = at.get(&data::sha_key(&d.sha)) else { continue };
            // `recent` is newest first and ends where `marks` ends.
            let from = last.map_or(p, |l| l + 1);
            last = Some(last.map_or(p, |l| l.max(p)));
            let carried: Vec<&Commit> = (from..=p).rev().filter_map(|i| r.recent.get(total - 1 - i)).collect();
            let shown: Vec<Value> = carried.iter().filter(|c| cx.wants(&c.worker)).take(20).map(|c| json!({
                "sha": c.sha, "subject": c.subject, "worker": cx.worker_json(&c.worker), "requests": c.requests, "commit_url": commit_url(Some(r), &c.sha),
            })).collect();
            if shown.is_empty() && (cx.filter.by_worker() || !cx.viewer.whole()) {
                continue;
            }
            rows.push(json!({
                "repo": r.name, "sha": d.sha, "at": d.at, "from_push_s": d.from_push_s, "kind": d.kind, "commit_url": commit_url(Some(r), &d.sha),
                "carried": if from <= p { p + 1 - from } else { 0 }, "commits": shown,
            }));
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r["at"].as_i64()));
    rows.truncate(RELEASES);
    json!({"measured": true, "n_considered": deploys.len(), "running": cx.viewer.whole().then(|| crate::activation::served().full.clone()), "rows": rows})
}

// ---------------------------------------------------------------------------
// The endpoint
// ---------------------------------------------------------------------------

struct Files {
    workers: Workers,
    logs: Logs,
    receipts: Option<Vec<Receipt>>,
    deploys: Option<Vec<Deploy>>,
    inflight: InFlight,
}

fn read_files(home: &Path) -> Files {
    let logs = data::read_logs(home);
    let empty = Vec::new();
    let gate = logs.gate.as_deref().unwrap_or(&empty);
    let starts = data::process_starts(crate::config::now_f64() as i64);
    // Two minutes of slack: a record can be written a moment before `ps` rounds the start.
    let alive = |pid: i32, at: i64| match starts.get(&pid) {
        Some(began) => *began <= at + 120,
        None => starts.is_empty() && crate::runtime_jobs::shell_detached::pid_alive(pid),
    };
    let mut inflight = data::read_in_flight(home, gate, &alive);
    let ask: Vec<i32> = inflight.lands.iter().filter(|a| a.sha.is_empty() && a.dir.is_empty() && a.pid > 0).map(|a| a.pid).collect();
    let at = data::folders(&ask);
    for a in inflight.lands.iter_mut().filter(|a| a.dir.is_empty()) {
        a.dir = at.get(&a.pid).cloned().unwrap_or_default();
    }
    Files { workers: data::read_workers(home), receipts: data::read_receipts(home, RECEIPT_DAYS), deploys: data::read_deploys(home), inflight, logs }
}

/// Each land in flight with the repository and commit it is for, when the record names them.
async fn place(inflight: &InFlight, repos: &[Arc<Repo>]) -> Vec<(Option<Arc<Repo>>, Option<Commit>)> {
    let shas: Vec<String> = inflight.lands.iter().map(|a| a.sha.clone()).filter(|s| !s.is_empty()).collect();
    let mut found: Vec<HashMap<String, Commit>> = Vec::new();
    for r in repos {
        found.push(data::commits_by_sha(r, &shas).await);
    }
    futures::future::join_all(inflight.lands.iter().map(|a| {
        let found = &found;
        async move {
            let keyed = repos.iter().position(|r| !a.key.is_empty() && r.key == a.key);
            if !a.sha.is_empty() {
                let at = keyed.or_else(|| found.iter().position(|m| m.contains_key(&a.sha)));
                if let Some(c) = at.and_then(|i| found[i].get(&a.sha).cloned()) {
                    return (at.map(|i| repos[i].clone()), Some(c));
                }
                // Not in the clones read here: the record names the one it lands from.
                for dir in [&a.clone, &a.dir].into_iter().filter(|d| d.starts_with('/')) {
                    let Some(r) = data::repo_at(dir).await else { continue };
                    let commit = data::commits_by_sha(&r, std::slice::from_ref(&a.sha)).await.remove(&a.sha);
                    // The repository as already read, when it is one of those, so a filter finds it.
                    let known = repos.iter().find(|x| x.key == r.key).cloned();
                    return (Some(known.unwrap_or_else(|| Arc::new(r))), commit);
                }
                return (at.map(|i| repos[i].clone()), None);
            }
            if a.dir.is_empty() {
                return (keyed.map(|i| repos[i].clone()), None);
            }
            // The land runs from this folder, so its checked-out commit is what it lands.
            let head = crate::fanout_workspace::git(&a.dir, &["rev-parse", "HEAD"]).await.unwrap_or_default();
            for r in repos {
                if let Some(c) = data::commits_by_sha(r, std::slice::from_ref(&head)).await.remove(&head) {
                    return (Some(r.clone()), Some(c));
                }
            }
            if let Some(r) = data::repo_at(&a.dir).await {
                let commit = data::commits_by_sha(&r, std::slice::from_ref(&head)).await.remove(&head);
                return (Some(Arc::new(r)), commit);
            }
            (keyed.map(|i| repos[i].clone()), None)
        }
    })).await
}

async fn list(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let filter = match Filter::of(&q) {
        Ok(f) => f,
        Err(e) => return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"ok": false, "code": "bad_filter", "error": e}))).into_response(),
    };
    let viewer = Viewer::of(&headers);
    // A member's view follows their grant, which can change, so it is read each time.
    if viewer.scope.is_some() {
        return read(state, viewer, filter).await.map_or_else(|e| *e, |v| Json(v).into_response());
    }
    let mut asked: Vec<(&String, &String)> = q.iter().collect();
    asked.sort();
    let key = format!("{}|{}|{asked:?}", viewer.peer.as_deref().unwrap_or(""), viewer.isolated);
    let on_disk = viewer.peer.is_none() && filter.compact && filter.offset == 0 && !["land", "worker", "group", "repo", "day", "where", "phase", "waiting_on"].iter().any(|k| q.contains_key(*k));
    super::pipelines_snapshot::answer(&crate::config::amux_home(), key, on_disk, read(state, viewer, filter)).await.map_or_else(|e| *e, |v| Json(v).into_response())
}

/// Every land in flight or stopped, for the search index. None when it could not be read.
pub(crate) async fn open_rows(state: AppState) -> Option<Vec<Value>> {
    let ask = HashMap::from([("state".to_string(), "open".to_string()), ("parts".into(), "lands".into())]);
    let mut filter = Filter::of(&ask).ok()?;
    filter.limit = 5000;
    let mut v = read(state, Viewer::everyone(), filter).await.ok()?;
    match v["lands"].take() {
        Value::Array(rows) => Some(rows),
        _ => None,
    }
}

/// What the endpoint says, read now.
async fn read(state: AppState, viewer: Viewer, filter: Filter) -> Result<Value, Box<Response>> {
    let home = crate::config::amux_home();
    let h = home.clone();
    let files = match tokio::task::spawn_blocking(move || read_files(&h)).await {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_read_failed", "the land records could not be read");
            return Err(Box::new((axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "measured": false, "n_considered": 0, "error": "the land records could not be read"}))).into_response()));
        }
    };
    let now = crate::config::now_f64() as i64;
    let cx = Ctx { workers: &files.workers, viewer: &viewer, filter: &filter, now };
    let history = data::history(&home, &files.workers, files.logs.keys()).await.unwrap_or_default();
    let repos = &history.repos;
    let gh = if viewer.whole() {
        // The receipts' checks, newest first, so their runners are known once GitHub has said.
        let checks = files.receipts.iter().flatten().filter(|r| r.pool_secs.is_some()).filter_map(|r| {
            let url = r.run_url.as_deref()?;
            let slug = url.strip_prefix("https://github.com/")?.split_once("/actions/")?.0;
            Some((slug.to_string(), data::run_id(url)?.to_string()))
        }).collect();
        data::github(&home, repos.iter().filter_map(|r| r.slug.clone().map(|s| (s, r.has_reconcile))).collect(), checks).await
    } else {
        Value::Null
    };

    // Which commit is live, per repository the builder deploys.
    let live: HashMap<String, Vec<Live>> = repos.iter()
        .filter_map(|r| data::live_times(&r.marks, files.deploys.as_deref()?).map(|l| (r.key.clone(), l))).collect();

    // The day to list, or the newest.
    let mut commits: Vec<(Arc<Repo>, Vec<Commit>)> = Vec::new();
    let today = chrono::Local::now().date_naive();
    let today_from = midnight(today);
    let span = filter.day.map(|d| (midnight(d), midnight(d + chrono::Duration::days(1))));
    let mut day_error: Option<String> = None;
    for r in repos.iter().filter(|r| filter.wants_repo(r)) {
        let rows = match span {
            None => r.recent.clone(),
            Some((a, b)) => data::commits_between(r, a, b).await.unwrap_or_else(|e| {
                day_error = Some(format!("{}: {e}", r.name));
                Vec::new()
            }),
        };
        let mut rows = rows;
        // A search finds changes older than the list; the page of one reads just that commit.
        if let Some(sha) = filter.land.as_deref().and_then(|l| l.strip_prefix("commit/")).filter(|s| !rows.iter().any(|c| c.sha == *s)) {
            rows.extend(data::commits_by_sha(r, &[sha.to_string()]).await.remove(sha));
        }
        commits.push((r.clone(), rows.into_iter().filter(|c| cx.wants(&c.worker)).collect()));
    }

    let empty = Vec::new();
    let receipts = files.receipts.as_ref().unwrap_or(&empty);
    let mut timeline: HashMap<&str, Vec<&LogRow>> = HashMap::new();
    for r in files.logs.land.iter().flatten() {
        if let Some(k) = r.kv.get("sha").and_then(|s| s.get(..7)) {
            timeline.entry(k).or_default().push(r);
        }
    }
    let gate = super::self_update::gate_state();
    let deploys = files.deploys.iter().flatten().map(|d| (d.at, d.kind.as_str())).collect();
    let joins = Joins { timeline, receipts, gate: gate.as_ref(), deploys, runner_of: &gh["runner_of"], logs: &files.logs };

    let mut rows: Vec<Value> = Vec::new();
    if span.is_none() {
        let placed = place(&files.inflight, repos).await;
        for (a, (repo, commit)) in files.inflight.lands.iter().zip(&placed) {
            if cx.wants(&a.worker) && filter.repo.as_deref().is_none_or(|x| repo.as_ref().is_some_and(|r| r.name == x)) {
                let waited = a.id.contains("/slot-").then(|| slot_wait(&files.logs, &a.worker, a.started, 120)).flatten();
                rows.push(active_row(&cx, a, repo.as_deref(), commit.as_ref(), waited));
            }
        }
        rows.extend(server_queue(&cx, &state, repos).await);
        rows.sort_by_key(|r| r["started"].as_i64());
    }
    let in_flight = rows.len();
    let running: HashSet<String> = rows.iter().filter_map(|r| r["worker"].as_str().map(str::to_string)).collect();

    let mut done: Vec<Value> = Vec::new();
    for (r, cs) in &commits {
        let keys: HashSet<u64> = cs.iter().map(|c| data::sha_key(&c.sha)).collect();
        let lives = live.get(&r.key);
        let at: HashMap<u64, usize> = if lives.is_some() {
            r.marks.iter().enumerate().filter(|(_, m)| keys.contains(&m.key)).map(|(i, m)| (m.key, i)).collect()
        } else {
            HashMap::new()
        };
        done.extend(cs.iter().map(|c| {
            let l = lives.map(|l| at.get(&data::sha_key(&c.sha)).map_or(Live::Before, |i| l[*i]));
            landed_row(&cx, &joins, r, c, l)
        }));
    }

    // Failures, one row for all of a change's tries.
    for (r, cs) in &commits {
        let from = span.map_or(now - RECEIPT_DAYS * 86400, |s| s.0);
        let to = span.map_or(i64::MAX, |s| s.1);
        let fails: Vec<Failure> = failures(&files.logs, r).filter(|f| f.ts >= from && f.ts < to && cx.wants(&f.worker)).map(|row| {
            let patch = row.kv.get("patch_id").map(String::as_str).unwrap_or("-");
            let receipt = receipts.iter().find(|x| x.id.starts_with(patch) && !x.pass);
            let sha = receipt.map(|x| x.head.clone()).filter(|h| !h.is_empty()).or_else(|| row.kv.get(if r.has_gate { "head" } else { "sha" }).cloned()).unwrap_or_default();
            Failure { row, repo: r, sha, receipt }
        }).collect();
        let known = data::commits_by_sha(r, &fails.iter().map(|f| f.sha.clone()).collect::<Vec<_>>()).await;
        let mut groups: Vec<(String, Vec<Failure>)> = Vec::new();
        for f in fails {
            let subject = known.get(&f.sha).map(|c| c.subject.clone()).or_else(|| f.receipt.map(|x| x.subject.clone())).filter(|s| !s.is_empty()).unwrap_or_else(|| f.sha.clone());
            let k = format!("{}\n{subject}", f.row.worker);
            match groups.iter_mut().find(|(g, _)| *g == k) {
                Some((_, v)) => v.push(f),
                None => groups.push((k, vec![f])),
            }
        }
        for (k, v) in groups {
            let Some(newest) = v.iter().max_by_key(|f| f.row.ts) else { continue };
            let subject = k.split_once('\n').map(|(_, s)| s).unwrap_or("");
            // A change that landed after these tries has one row, and they are part of it.
            if let Some(c) = cs.iter().find(|c| c.subject == subject && c.ts >= newest.row.ts) {
                let id = json!(format!("commit/{}", c.sha));
                if let Some(r) = done.iter_mut().find(|r| r["id"] == id) {
                    r["tries"] = json!(v.len() + 1);
                    let old: Vec<Value> = v.iter().filter_map(|f| changes::automatic_review(f.receipt?, false)).collect();
                    if let Some(all) = r["reviews"].as_array_mut() {
                        all.splice(0..0, old);
                    }
                    continue;
                }
            }
            // The same change, tried again and in flight now: one release, with the tries it took.
            if let Some(r) = rows.iter_mut().find(|r| r["subject"] == json!(subject) && r["worker"] == cx.worker_json(&newest.row.worker)) {
                r["tries"] = json!(v.len() + 1);
                let old: Vec<Value> = v.iter().filter_map(|f| changes::automatic_review(f.receipt?, false)).collect();
                if let Some(all) = r["reviews"].as_array_mut() {
                    all.splice(0..0, old);
                }
                continue;
            }
            let again = running.contains(cx.workers.current(&newest.row.worker));
            let then = if again { Some("this worker has a land in flight now") } else { None };
            done.push(failed_row(&cx, &joins, newest, known.get(&newest.sha), v.len(), then));
        }
    }
    // A commit on main that is not live yet is still in flight, and reads with the others.
    done.sort_by_key(|r| (r["state"] != json!("active"), std::cmp::Reverse(r["landed_at"].as_i64().or(r["since"].as_i64()))));
    let building = done.iter().filter(|r| r["state"] == json!("active")).count();
    rows.extend(done);
    let mut audit = if viewer.whole() { data::audit(&home) } else { Value::Null };
    if let Some(usual) = files.deploys.as_deref().filter(|_| audit["metrics"].is_object()).and_then(|d| data::compiled_usual(d, now)) {
        audit["metrics"]["main_to_live"] = usual;
    }
    let main_red = gate.as_ref().is_some_and(|g| g["tip_state"] == json!("red"));
    for r in &mut rows {
        let idle = r["idle"] == json!(true);
        r["track"] = json!(releases_view::track(&r["stages"]));
        // The audit's medians are of this server's own repository, and so are its deploys.
        let ours = repos.iter().any(|x| r["repo"] == json!(x.name) && live.contains_key(&x.key));
        r["late"] = if idle { Value::Null } else { releases_view::late(r, &audit, ours) };
        r["status"] = json!(releases_view::status(r, main_red, idle));
        r["estimate"] = releases_view::estimate(r, idle, &audit, ours);
    }
    // Counted before the list's own filters, so tapping a phase does not empty the others.
    let open: Vec<changes::Open> = rows.iter().filter(|r| r["state"] == json!("failed") || (r["state"] == json!("active") && r["stage"] != json!("build"))).map(|r| {
        let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
        changes::Open {
            id: s("id"), repo: s("repo"), worker: s("worker"), since: r["since"].as_i64().unwrap_or(now), on: r["waiting_on"].clone(),
            phase: changes::PHASES.iter().find(|p| r["phase"] == json!(p)).copied().unwrap_or("written"),
            reviewer: r["reviews"].as_array().and_then(|v| v.last()).and_then(|v| v["reviewer"]["name"].as_str()).map(str::to_string),
        }
    }).filter(|o| o.phase != "stopped" || o.since >= now - changes::WEEK).collect();
    let money = if viewer.whole() { spend_report(&cx, &files, repos, &gh, today) } else { json!({"measured": false, "n_considered": 0, "why_unmeasured": "shared by the whole workspace, so it is outside your access", "budgets": []}) };
    let top = json!({
        // The workspace's day, whatever the filters: its budget is the workspace's too.
        "spend": {"measured": money["measured"], "today": money["today"], "review_today": money["review"]["today"], "why_unmeasured": money["why_unmeasured"],
                  "budget": money["budgets"].as_array().into_iter().flatten().find(|b| b["scope"] == json!("workspace"))
                      .and_then(|b| b["periods"].as_array()?.iter().find(|p| p["period"] == json!("day")).cloned())},
        "live": rows.iter().filter(|r| r["state"] == json!("live") && !r["live_at"].is_null()).max_by_key(|r| (r["live_at"].as_i64(), r["landed_at"].as_i64()))
            .map(|r| json!({"sha": r["sha"], "subject": r["subject"], "worker": r["worker"], "at": r["live_at"], "id": r["id"]})),
        "stuck": rows.iter().filter(|r| stuck(r)).count(),
        "stuck_longest_s": rows.iter().filter(|r| stuck(r)).filter_map(|r| r["elapsed_s"].as_i64()).max(),
        "stuck_after_s": STUCK_S,
        "landed_today": rows.iter().filter(|r| r["landed_at"].as_i64().is_some_and(|t| t >= today_from)).count(),
        "failed_today": rows.iter().filter(|r| r["state"] == json!("failed") && r["since"].as_i64().is_some_and(|t| t >= today_from)).count(),
    });
    let from_messages = if filter.part("asked") { asked_report(&cx, &state, &rows).await } else { Value::Null };
    // What the bottleneck counts, by name, so its number opens the rows behind it.
    let named: HashMap<String, Value> = if filter.part("bottleneck") {
        rows.iter().filter(|r| r["state"] == json!("active")).filter_map(|r| Some((r["id"].as_str()?.to_string(), json!({"id": r["id"], "subject": r["subject"], "worker": r["worker"], "repo": r["repo"], "sha": r["sha"], "dir": r["dir"], "elapsed_s": r["elapsed_s"]})))).collect()
    } else {
        HashMap::new()
    };
    // The first screen's numbers are of everything in view; only the list is narrowed.
    rows.retain(|r| filter.wants_state(r) && filter.wants_place(r) && filter.wants_change(r));
    let found = rows.len();
    let all: Vec<Value> = if filter.land.is_some() { rows.iter().filter(|r| r["state"] == json!("active")).cloned().collect() } else { Vec::new() };
    if let Some(id) = &filter.land {
        rows.retain(|r| r["id"] == json!(id));
    }
    match filter.sort.as_deref().or((filter.state.as_deref() == Some("upcoming")).then_some("nearest")) {
        Some("nearest") => rows.sort_by_key(|r| (std::cmp::Reverse(releases_view::nearness(r)), r["since"].as_i64())),
        Some("waiting") => rows.sort_by_key(|r| (r["state"] == json!("failed"), std::cmp::Reverse(r["elapsed_s"].as_i64()))),
        Some("newest") => rows.sort_by_key(|r| std::cmp::Reverse(r["landed_at"].as_i64().max(r["since"].as_i64()))),
        Some("priority") => {
            let set = priority::read(&home);
            rows.sort_by_key(|r| {
                let keys = r["requests"].as_array().into_iter().flatten().chain([&r["patch_id"]]).filter_map(Value::as_str);
                (std::cmp::Reverse(priority::of(&set, keys).and_then(|(_, v)| priority::head_start(v["state"].as_str()?)).unwrap_or(0)), std::cmp::Reverse(releases_view::nearness(r)), r["since"].as_i64())
            });
        }
        Some("worker") => rows.sort_by_key(|r| (r["worker"].as_str().unwrap_or("~").to_string(), std::cmp::Reverse(releases_view::nearness(r)))),
        _ => {}
    }
    // What this release goes live with, waits for and holds up, before the page is cut.
    let related = filter.land.as_ref().map(|id| related(&all, id)).unwrap_or(Value::Null);
    let mut rows: Vec<Value> = rows.into_iter().skip(filter.offset).take(filter.limit).collect();
    for r in &mut rows {
        r["stuck"] = json!(stuck(r));
        if filter.compact {
            slim(r);
        }
    }

    if viewer.whole() {
        for r in rows.iter_mut().filter(|_| filter.land.is_none()) {
            let (worker, subject) = (r["worker"].as_str().unwrap_or(""), r["subject"].as_str().unwrap_or(""));
            let tries: Vec<&Receipt> = receipts.iter().filter(|x| !subject.is_empty() && x.subject == subject && cx.workers.current(&x.worker) == worker).collect();
            r["cost"] = spend::release_cost(&tries, &home, &gh["runner_of"]);
        }
    }
    releases_view::messages(&state, &mut rows, filter.land.is_some()).await;
    if let (Some(_), Some(r)) = (&filter.land, rows.first_mut()) {
        let repo = repos.iter().find(|x| r["repo"] == json!(x.name)).map(|x| x.as_ref());
        let (worker, subject, sha) = (r["worker"].as_str().unwrap_or("").to_string(), r["subject"].as_str().unwrap_or("").to_string(), r["sha"].as_str().unwrap_or("").to_string());
        let tries: Vec<&Receipt> = receipts.iter()
            .filter(|x| cx.workers.current(&x.worker) == worker && ((!subject.is_empty() && x.subject == subject) || (!sha.is_empty() && x.head == sha))).collect();
        // The runner's step shows the check that last finished on it.
        if let Some(u) = tries.iter().max_by_key(|x| x.at).and_then(|x| usage::longest(&x.usage)) {
            if let Some(s) = r["stages"].as_array_mut().and_then(|a| a.iter_mut().find(|s| s["name"] == json!("pool") && matches!(s["state"].as_str(), Some("done" | "failed")))) {
                s["usage"] = u.clone();
            }
        }
        r["cost"] = spend::release_cost(&tries, &home, &gh["runner_of"]);
        r["detail"] = releases_view::detail(r, repo, tries, related).await;
        own_tasks(r).await;
    }
    let set = priority::read(&home);
    for r in &mut rows {
        r["trail"] = json!(trail::of_release(r));
        let keys: Vec<String> = r["requests"].as_array().into_iter().flatten().chain([&r["patch_id"]]).filter_map(|k| k.as_str().map(str::to_string)).collect();
        r["priority"] = priority::shown(&set, keys.iter().map(String::as_str));
    }

    // Who made the commits GitHub ran.
    let mut known: Known = HashMap::new();
    let mut asked: Vec<(String, Vec<String>)> = Vec::new();
    for kind in ["runs", "reconcile"].into_iter().filter(|_| filter.part("workflows") || filter.part("reconciliation")) {
        for (slug, v) in github_rows(&gh, kind) {
            asked.push((slug.to_string(), v["rows"].as_array().into_iter().flatten().filter_map(|x| x["sha"].as_str().map(str::to_string)).collect()));
        }
    }
    for (slug, shas) in &asked {
        if let Some(r) = repos.iter().find(|r| r.slug.as_ref() == Some(slug)) {
            known.extend(data::commits_by_sha(r, shas).await);
        }
    }

    let source = |name: &str, measured: bool, n: usize, why: Option<String>| json!({"name": name, "measured": measured, "n_considered": n, "why_unmeasured": if measured { None } else { why }});
    let git_errors: Vec<String> = repos.iter().filter_map(|r| r.error.as_ref().map(|e| format!("{}: {e}", r.name))).chain(day_error).collect();
    let history_read = !repos.is_empty() && git_errors.is_empty();
    let sources = vec![
        source("lands in flight", files.inflight.measured, files.inflight.lands.len(), Some("this machine has no land locks folder".into())),
        source("commits on main", history_read, repos.iter().map(|r| r.marks.len()).sum(), Some(if git_errors.is_empty() { "no repository was found, or the first read is still running".into() } else { git_errors.join("; ") })),
        source("land gate log", files.logs.gate.is_some(), files.logs.gate.as_ref().map_or(0, |g| g.len()), Some("no land-gate.log".into())),
        source("land log", files.logs.land.is_some(), files.logs.land.as_ref().map_or(0, Vec::len), Some("no land.log".into())),
        source("land gate receipts", files.receipts.is_some(), receipts.len(), Some("no receipts folder".into())),
        source("deploys", files.deploys.is_some(), files.deploys.as_ref().map_or(0, Vec::len), Some("no deploy-latency.jsonl".into())),
        source("GitHub", viewer.whole() && gh["why"].is_null() && !gh.is_null(), github_rows(&gh, "runs").len(), Some(github_why(&cx, &gh, "runs").unwrap_or_else(|| gh["why"].as_str().unwrap_or("GitHub was not read").to_string()))),
    ];
    let measured = files.inflight.measured || history_read;
    let mut repo_names: Vec<&str> = repos.iter().map(|r| r.name.as_str()).collect();
    repo_names.sort_unstable();
    let unread: Vec<&str> = sources.iter().filter(|s| s["measured"] == json!(false)).filter_map(|s| s["name"].as_str()).collect();
    tracing::debug!(rows = rows.len(), found, in_flight, unread = %unread.join(", "), measured, n_considered = found, verdict = "pipelines_listed", "Pipelines read");
    let mut out = json!({
        "measured": measured, "n_considered": found, "why_unmeasured": (!measured).then_some("neither the land locks nor a repository's main could be read"),
        "now": now, "history_at": history.at as i64, "repos": repo_names, "target_s": TARGET_S, "priorities": priority::offered(&home),
        "places": {"local": if cfg!(target_os = "macos") { "This Mac" } else { "This server" }, "gke": "GCP", "github": "GitHub", "hetzner": "Hetzner", "unknown": "Unknown"},
        "filters": {"worker": filter.worker, "group": filter.group, "repo": filter.repo, "state": filter.state, "where": filter.place, "day": filter.day.map(|d| d.to_string())},
        "in_flight": in_flight + building, "leftovers": if viewer.whole() { files.inflight.leftovers.iter().map(|(f, w, t)| json!({"record": f, "worker": cx.who(w), "at": t})).collect::<Vec<_>>() } else { vec![] }, "sources": sources, "top": top,
    });
    if filter.part("bottleneck") {
        out["bottleneck"] = bottleneck_now(&cx, &files, &gh, &live, repos, gate.as_ref(), &audit);
        for f in out["bottleneck"]["found"].as_array_mut().into_iter().flatten() {
            let of: Vec<Value> = f["ids"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|id| named.get(id).cloned().unwrap_or_else(|| json!({"id": id}))).collect();
            f["changes"] = json!(of);
        }
    }
    if filter.part("overview") {
        let picked: Vec<&Repo> = repos.iter().filter(|r| filter.wants_repo(r)).map(|r| r.as_ref()).collect();
        let midnights: Vec<i64> = (-13..=1).map(|n| midnight(today + chrono::Duration::days(n))).collect();
        out["overview"] = changes::overview(&picked, &live, &open, &changes::Scope {
            wants: &|w| cx.wants(w), groups: &|w| cx.workers.groups(w), name: &|w| cx.workers.current(w).to_string(), now, midnights: &midnights, by: &filter.by,
        });
        let left = tokio::task::spawn_blocking(|| crate::runtime_jobs::release_keeper::read(&crate::config::amux_home())).await.unwrap_or_default();
        let waiting: Vec<i64> = left.workers.iter().filter(|u| !u.landing && u.landed_as.is_none() && cx.wants(&u.worker)).filter_map(|u| u.commits.first()).map(|c| c.at).collect();
        changes::fill_written(&mut out["overview"], left.measured, &waiting, now);
    }
    if filter.part("lands") {
        out["truncated"] = json!(found > filter.offset + rows.len());
        out["offset"] = json!(filter.offset);
        out["lands"] = json!(rows);
    }
    if filter.part("calendar") {
        out["calendar"] = calendar(&cx, repos, &live, &files.logs, today);
    }
    if filter.part("capacity") {
        out["capacity"] = capacity(&cx, &gh, &files.inflight);
    }
    if filter.part("workflows") {
        out["workflows"] = workflows(&cx, &gh, &known);
    }
    if filter.part("reconciliation") {
        out["reconciliation"] = reconciliation(&cx, &gh, &known);
    }
    if filter.part("releases") {
        out["releases"] = releases(&cx, repos, files.deploys.as_deref());
    }
    if filter.part("audit") {
        out["audit"] = if viewer.whole() { audit } else { json!({"measured": false, "n_considered": 0, "why_unmeasured": "outside your access"}) };
    }
    if filter.part("asked") {
        out["asked"] = from_messages;
    }
    if filter.part("usage") {
        out["usage"] = if viewer.whole() { usage::rollup(files.receipts.as_deref(), now - changes::WEEK, &|w| cx.workers.current(w).to_string()) } else { json!({"measured": false, "n_considered": 0, "why_unmeasured": "outside your access"}) };
    }
    if filter.part("spend") {
        out["spend"] = money;
    }
    Ok(out)
}

/// The workspace's spend. Receipts name no repository, so theirs is the one with the land gate.
fn spend_report(cx: &Ctx, files: &Files, repos: &[Arc<Repo>], gh: &Value, today: chrono::NaiveDate) -> Value {
    use chrono::Datelike;
    let day = |n: i64| midnight(today + chrono::Duration::days(n));
    let first = today.with_day(1).unwrap_or(today);
    let midnights: Vec<i64> = (-29..=1).map(day).collect();
    let gated: Vec<&Arc<Repo>> = repos.iter().filter(|r| r.has_gate).collect();
    let week = cx.now - changes::WEEK;
    spend::report(&spend::Inputs {
        home: &crate::config::amux_home(), receipts: files.receipts.as_deref(), repo: gated.first().map(|r| r.name.as_str()).unwrap_or("not recorded"),
        runner_of: &gh["runner_of"], groups: &|w| cx.workers.groups(w), current: &|w| cx.workers.current(w).to_string(),
        clock: spend::Clock { now: cx.now, today: day(0), yesterday: day(-1), month: midnight(first), next_month: midnight(first + chrono::Months::new(1)) },
        midnights: &midnights,
        private: github_rows(gh, "runs").iter().filter_map(|(_, v)| v["private"].as_bool()).reduce(|a, b| a || b),
        landed_7d: gated.iter().map(|r| r.marks.iter().filter(|m| m.ts >= week).count()).sum(),
        failed_7d: gated.iter().map(|r| failures(&files.logs, r).filter(|f| f.ts >= week).count()).sum(),
        day: cx.filter.day.map(|d| (midnight(d), midnight(d + chrono::Duration::days(1)))),
    })
}

/// The releases beside one: those it goes live with, those ahead of it on the way to main, those
/// behind it, and the same worker's others.
fn related(all: &[Value], id: &str) -> Value {
    let Some(me) = all.iter().find(|r| r["id"] == json!(id)) else { return json!({"measured": false, "why_unmeasured": "it is not in flight, so nothing waits on it"}) };
    let brief = |r: &Value| json!({"id": r["id"], "subject": r["subject"], "worker": r["worker"], "stage": r["stage"], "repo": r["repo"], "sha": r["sha"], "dir": r["dir"]});
    let pick = |f: &dyn Fn(&Value) -> bool| all.iter().filter(|r| r["id"] != me["id"] && f(r)).take(20).map(brief).collect::<Vec<_>>();
    let line = |r: &Value| r["repo"] == me["repo"] && r["stage"] == me["stage"] && matches!(me["stage"].as_str(), Some("push" | "queued"));
    json!({
        "measured": true,
        "together": pick(&|r| me["stage"] == json!("build") && r["stage"] == json!("build") && r["repo"] == me["repo"]),
        "waits_for": pick(&|r| line(r) && r["since"].as_i64() < me["since"].as_i64()),
        "holds_up": pick(&|r| line(r) && r["since"].as_i64() > me["since"].as_i64()),
        "same_worker": pick(&|r| !me["worker"].is_null() && r["worker"] == me["worker"]),
    })
}

/// Runners taken: the larger of the claims on this machine and the land runs GitHub shows in
/// progress. A claim comes before its run, and a run can come from outside the claims.
fn runners_taken(claims: usize, gh: &Value, gated: &[&str]) -> usize {
    let runs = github_rows(gh, "runs").into_iter().filter(|(slug, _)| gated.contains(slug))
        .map(|(_, v)| v["rows"].as_array().into_iter().flatten().filter(|r| r["workflow"] == json!("land") && r["status"] == json!("in_progress")).count()).max();
    claims.max(runs.unwrap_or(0))
}

/// Every message the owner sent in the last days, each with what it produced.
async fn asked_report(cx: &Ctx<'_>, state: &AppState, rows: &[Value]) -> Value {
    let from = cx.now - trail::ASKED_DAYS * 86400;
    let mut asks = match trail::asked(state, from, 1500, 200, false).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_asked_unread", "the owner's messages could not be read");
            return json!({"measured": false, "n_considered": 0, "why_unmeasured": "the message history could not be read"});
        }
    };
    asks.retain(|a| cx.wants(&a.worker));
    let workers: HashSet<String> = asks.iter().map(|a| a.worker.clone()).collect();
    // The ledger the worker cards already read: cached, and computed behind the reply.
    let mut said: HashMap<String, (String, String)> = HashMap::new();
    let mut pending = 0;
    for w in &workers {
        let v = super::sessions_legacy::owner_requests_one(state, w.clone(), 7.0);
        pending += usize::from(v["computing"] == json!(true));
        said.extend(v["requests"].as_array().into_iter().flatten().filter_map(|r| {
            let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
            Some((r["id"].as_str()?.to_string(), (s("status"), s("evidence"))))
        }));
    }
    let metas: HashMap<String, serde_json::Map<String, Value>> = tokio::task::spawn_blocking(move || workers.into_iter().map(|w| { let m = super::session_verbs::load_meta(&w); (w, m) }).collect())
        .await.unwrap_or_default();
    let turns = trail::turns(state, metas.keys().cloned().collect()).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_turns_unread", "whether workers took their messages could not be read");
        HashMap::new()
    });
    for a in &mut asks {
        a.ledger = said.remove(&format!("MSG-{}", a.id));
        a.turn = turns.get(&a.worker).and_then(|t| trail::turn_for(a.at, *t));
    }
    // What was committed for a request and left behind stays in sight past the window, until it
    // is live or its request is closed.
    let left = tokio::task::spawn_blocking(|| crate::runtime_jobs::release_keeper::read(&crate::config::amux_home())).await.unwrap_or_default();
    let mut held: HashMap<String, (String, String)> = HashMap::new();
    for u in left.workers.iter().filter(|u| !u.landing && u.landed_as.is_none() && cx.wants(&u.worker)) {
        for m in u.requests() {
            held.insert(m.to_string(), (format!("{} commit(s) by {} are not on main: {}", u.commits.len(), u.worker, u.blocker), u.next.clone()));
        }
    }
    for a in &mut asks {
        a.held = held.remove(&format!("MSG-{}", a.id));
    }
    let older: Vec<i64> = held.keys().filter_map(|m| m.strip_prefix("MSG-")?.parse().ok()).collect();
    match trail::asked_by_id(state, older, 200).await {
        Ok(more) => asks.extend(more.into_iter().map(|mut a| { a.held = held.remove(&format!("MSG-{}", a.id)); a })),
        Err(e) => tracing::warn!(error = %e, measured = false, n_considered = held.len(), verdict = "pipelines_older_asks_unread", "requests with work left behind from before the window could not be read"),
    }
    let made = trail::products(&asks, rows);
    let set = priority::read(&crate::config::amux_home());
    let none = Vec::new();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let out: Vec<Value> = asks.iter().map(|a| {
        let tasks: Vec<Value> = a.card.clone().or_else(|| trail::title_task(metas.get(&a.worker)?, a.at, a.newest)).into_iter().collect();
        let mut row = trail::message_row(a, tasks, made.get(&a.id).unwrap_or(&none), cx.workers.groups(&a.worker));
        row["priority"] = priority::shown(&set, [format!("MSG-{}", a.id).as_str()]);
        if let Some(s) = trail::STANDINGS.iter().find(|s| row["state"] == json!(s)) {
            *counts.entry(*s).or_default() += 1;
        }
        row
    }).collect();
    json!({
        "measured": true, "n_considered": out.len(), "window_days": trail::ASKED_DAYS, "counts": counts, "rows": out.into_iter().take(300).collect::<Vec<_>>(),
        "computing": pending, "why_partial": (pending > 0).then(|| format!("whether a message was answered is still being worked out for {pending} worker(s)")),
    })
}

/// The tasks the worker wrote in its own conversation, for the page of one release.
async fn own_tasks(row: &mut Value) {
    let Some(conversation) = row["conversation"].as_str().filter(|c| !c.is_empty()).map(str::to_string) else {
        row["own_tasks_why"] = json!("the commit names no conversation, so the worker's own task list cannot be found");
        return;
    };
    // Between the message and the commit: with no recorded message there is no telling whose tasks they are.
    let Some(from) = row["messages"].as_array().into_iter().flatten().filter(|m| m["how"] != json!("inferred")).filter_map(|m| m["at"].as_i64()).min() else {
        row["own_tasks_why"] = json!("no message is recorded for this change, so the worker's own task list cannot be matched to it");
        return;
    };
    let to = row["committed_at"].as_i64().unwrap_or(i64::MAX);
    let read = tokio::task::spawn_blocking(move || {
        let path = super::sessions_legacy::transcript_for(&conversation).ok_or("its conversation is not on this machine")?;
        trail::tail(&path, 24 << 20).map(|t| trail::own_tasks(&t, from, to)).map_err(|_| "its conversation could not be read")
    }).await.unwrap_or(Err("its conversation could not be read"));
    match read {
        Ok(found) => {
            row["own_tasks_why"] = if found.is_empty() { json!("the worker wrote no task list for this") } else { Value::Null };
            if let Some(t) = row["tasks"].as_array_mut() {
                t.extend(found);
            }
        }
        Err(why) => row["own_tasks_why"] = json!(why),
    }
}

/// The evidence for a bottleneck, from what this request already read.
fn bottleneck_now(cx: &Ctx, files: &Files, gh: &Value, live: &HashMap<String, Vec<Live>>, repos: &[Arc<Repo>], gate: Option<&Value>, audit: &Value) -> Value {
    let mine: Vec<Active> = files.inflight.lands.iter().filter(|a| cx.viewer.whole() || cx.viewer.sees(cx.workers, &a.worker)).cloned().collect();
    let verdicts: Vec<&LogRow> = files.logs.gate.iter().flat_map(|g| g.iter()).filter(|r| r.what.starts_with("gate_")).collect();
    let last_failed = |w: &str| verdicts.iter().rev().find(|r| r.worker == w).filter(|r| r.what == "gate_fail")
        .map(|r| r.kv.get("blocked_by").map(|b| b.replace(',', " and ")).unwrap_or_else(|| "its gate".into()));
    let not_live: Vec<i64> = repos.iter().filter_map(|r| Some((r, live.get(&r.key)?)))
        .flat_map(|(r, l)| r.marks.iter().zip(l).filter(|(_, l)| **l == Live::NotYet).map(|(m, _)| m.ts)).collect();
    let mut load = [0f64; 3];
    // SAFETY: getloadavg writes at most the three doubles it is given.
    let read = unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0);
    let limit = std::env::var("AMUX_LAND_GATE_POOL_RUNNERS").ok().and_then(|v| v.trim().parse().ok());
    let gated: Vec<&str> = repos.iter().filter(|r| r.has_gate).map(|r| r.name.as_str()).collect();
    bottleneck::detect(&bottleneck::Evidence {
        taken: runners_taken(files.inflight.claims, gh, &gated),
        lands: files.inflight.measured.then_some(&mine), lines: &files.inflight.lines, now: cx.now, load: (read >= 1).then_some((load[0], cores)), last_failed: &last_failed,
        finished_3h: files.logs.gate.as_ref().map(|_| verdicts.iter().filter(|r| r.ts >= cx.now - 3 * 3600).count()),
        runner_limit: Some(limit.map_or((4, "4, the default of AMUX_LAND_GATE_POOL_RUNNERS in scripts/land_gate.py"), |n| (n, "AMUX_LAND_GATE_POOL_RUNNERS"))),
        main: gate.and_then(|g| g["tip_state"].as_str()), not_live: &not_live, audit, who: &|w| cx.who(w),
    })
}

pub(crate) fn stuck(row: &Value) -> bool {
    row["state"] == json!("active") && row["elapsed_s"].as_i64().is_some_and(|s| s >= STUCK_S)
}

/// A row for a list: the stages with a time, by the four fields that draw them.
fn slim(row: &mut Value) {
    let stages: Vec<Value> = row["stages"].as_array().into_iter().flatten().filter(|s| s["secs"].as_i64().is_some_and(|n| n > 0))
        .map(|s| json!({"name": s["name"], "state": s["state"], "secs": s["secs"], "wait_s": s["wait_s"], "where": s["where"]})).collect();
    row["stages"] = json!(stages);
    if let Some(o) = row.as_object_mut() {
        for k in ["waiting_plain", "receipt", "run_url", "source", "kind", "reviews_recorded", "idle"] {
            o.remove(k);
        }
    }
}

/// The lands the server's own queue holds (api/land_queue.rs), for the workers that use it.
async fn server_queue(cx: &Ctx<'_>, state: &AppState, repos: &[Arc<Repo>]) -> Vec<Value> {
    type Row = (i64, String, String, String, String, f64, Option<f64>);
    let rows: Vec<Row> = state.store.read_async(|c| {
        let mut st = c.prepare("SELECT id, repo, lane, sha, state, queued_at, started_at FROM land_queue WHERE state IN ('queued','running') ORDER BY priority DESC, id LIMIT 200")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?.collect::<rusqlite::Result<Vec<Row>>>()?;
        Ok(v)
    }).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "pipelines_queue_unread", "the server's land queue could not be read for the Pipelines tab");
        Vec::new()
    });
    let of = rows.iter().filter(|r| r.4 == "queued").count();
    let mut place = 0;
    let mut out = Vec::new();
    for (id, dir, lane, sha, st, queued, started) in rows {
        let waiting = st == "queued";
        place += usize::from(waiting);
        let repo = repos.iter().find(|r| r.git_dir == dir);
        if !cx.wants(&lane) || cx.filter.repo.as_deref().is_some_and(|x| repo.is_none_or(|r| r.name != x)) {
            continue;
        }
        let commit = match repo { Some(r) => data::commits_by_sha(r, std::slice::from_ref(&sha)).await.remove(&sha), None => None };
        let a = Active {
            id: format!("land/{id}"), worker: lane, stage: if waiting { "queued" } else { "push" }.into(),
            since: started.filter(|_| !waiting).unwrap_or(queued) as i64, started: queued as i64, sha,
            wait: if waiting { data::Wait::Line { place, of, line: "server's land queue" } } else { data::Wait::Pushing }, ..Default::default()
        };
        out.push(active_row(cx, &a, repo.map(|r| r.as_ref()), commit.as_ref(), None));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::{parse_deploys, parse_gate_log, parse_land_log, parse_log, parse_receipt, place_of, read_in_flight, request_ids, sha_key, Mark, Wait};

    fn mark(ts: i64, sha: &str) -> Mark {
        Mark { ts, key: sha_key(sha), worker: 0 }
    }

    #[test]
    fn a_repository_that_cannot_be_read_says_what_git_said_and_not_every_time() {
        let d = tempfile::tempdir().unwrap();
        let e = data::patch_ids(&d.path().display().to_string(), &["a".repeat(40)]).unwrap_err();
        assert!(e.starts_with("git log ended with") && e.contains("fatal"), "{e}");
        let git = |a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(d.path()).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]).args(a).output().unwrap().status.success());
        git(&["init", "-q"]);
        std::fs::write(d.path().join("f"), "x").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-qm", "one"]);
        git(&["commit", "-qm", "nothing in it", "--allow-empty"]);
        let out = std::process::Command::new("git").arg("-C").arg(d.path()).args(["log", "--format=%H"]).output().unwrap();
        let shas: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect();
        let got = data::patch_ids(&d.path().display().to_string(), &shas).unwrap();
        assert_eq!((got.len(), &got[0].0, got[0].1.len()), (1, &shas[1], 40), "the empty commit has no patch");
        let key = format!("test {}", d.path().display());
        assert!(data::say_again(&key, 3600) && !data::say_again(&key, 3600) && data::say_again(&key, 0));
    }

    #[test]
    fn a_commit_names_its_worker_and_its_requests() {
        let sha = "a".repeat(40);
        let log = format!("{sha}\u{1f}100\u{1f}Ethan\u{1f}desktop\u{1f}MSG-7, MSG-8,MSG-7\u{1f}t1, t2\u{1f}c1\u{1f}fix: a thing\n\
                           {sha}\u{1f}90\u{1f}w2 (amux)\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}no trailer\n\
                           {sha}\u{1f}80\u{1f}Ethan\u{1f}(human)\u{1f}\u{1f}\u{1f}\u{1f}by hand");
        let c = parse_log(&log);
        assert_eq!((c[0].worker.as_str(), c[0].requests.clone(), c[0].subject.as_str()), ("desktop", vec!["MSG-7".to_string(), "MSG-8".into()], "fix: a thing"));
        assert_eq!((c[0].trace.as_str(), c[0].conversation.as_str(), c[2].subject.as_str()), ("t1", "c1", "by hand"));
        assert_eq!(c[1].worker, "w2", "an author stamped by amux is the worker");
        assert_eq!(c[2].worker, "", "a person is not a worker");
        assert!(request_ids("MSG- none MSG-x").is_empty());
    }

    #[test]
    fn a_deploy_makes_every_commit_up_to_it_live_and_older_ones_have_no_time() {
        let shas = ["111111111111", "222222222222", "333333333333", "444444444444", "555555555555"];
        let marks: Vec<Mark> = shas.iter().enumerate().map(|(i, s)| mark(i as i64, s)).collect();
        let deploys = parse_deploys("{\"sha\":\"222222222222aa\",\"at\":50,\"from_push_s\":5,\"kind\":\"compiled\"}\nnot json\n{\"sha\":\"444444444444bb\",\"at\":90,\"from_push_s\":null,\"kind\":\"restamp\"}");
        assert_eq!(data::live_times(&marks, &deploys).unwrap(), vec![Live::Before, Live::At(50), Live::At(90), Live::At(90), Live::NotYet]);
        assert!(data::live_times(&marks[..1], &deploys).is_none(), "a repository the builder never deployed is unmeasured, never live");
    }

    #[test]
    fn a_runner_name_says_where_it_ran() {
        assert_eq!(place_of("GitHub Actions 1000286309"), "github");
        assert_eq!(place_of("amux-land-3-x7k2p-runner-9fkq2"), "gke");
        assert_eq!(place_of("amux-land-1-1"), "hetzner");
        assert_eq!(place_of("somebody-else"), "unknown");
    }

    #[test]
    fn a_runner_is_taken_by_a_claim_or_by_a_run() {
        let row = |w: &str, st: &str| json!({"workflow": w, "status": st});
        let gh = json!({"runs": {"o/a": {"rows": [row("land", "in_progress"), row("land", "in_progress"), row("land", "queued"), row("rust", "in_progress")]}, "o/b": {"rows": vec![row("land", "in_progress"); 9]}}});
        assert_eq!((runners_taken(1, &gh, &["o/a"]), runners_taken(4, &gh, &["o/a"])), (2, 4));
        assert_eq!(runners_taken(3, &Value::Null, &["o/a"]), 3, "GitHub not read yet: the claims still count");
    }

    #[test]
    fn the_logs_give_verdicts_and_timings() {
        let g = parse_gate_log("2026-12-25T10:30:04 land_gate verdict=land_gate_pass head=0de95ce5d8e4 patch_id=dc4e secs=123 lane=amux-gtm\nnoise verdict=land_ci_poll\n2026-12-25T10:50:59 land_gate verdict=land_gate_fail head=02190753a27c patch_id=1244 blocked_by=pool,review secs=2460 lane=w");
        assert_eq!(g.iter().map(|r| r.what.as_str()).collect::<Vec<_>>(), ["gate_pass", "gate_fail"]);
        let l = parse_land_log("2026-12-25T16:08:03Z mixpeek-funnel verdict=land_timeline outcome=landed rc=0 sha=00d1b63d914 gate_s=- enqueue_s=171 total_s=301 [329fce997bdd914f]");
        assert_eq!((l[0].worker.as_str(), l[0].key.as_str(), l[0].kv["total_s"].as_str(), l[0].ts), ("mixpeek-funnel", "329fce997bdd914f", "301", 1798214883));
    }

    #[test]
    fn a_receipt_separates_the_pools_work_from_its_wait() {
        let r = parse_receipt(&json!({"patch_id": "p", "head": "h", "lane": "w", "at": 10.5, "secs": 2460, "pass": false, "blocked_by": ["pool"],
            "legs": {"pool": {"via": "pool", "secs": 2400, "run_url": "https://github.com/o/r/actions/runs/42", "legs": {"rust": {"secs": 1292}, "e2e": {"secs": 433}, "load": {"secs": null}}},
                     "review": {"key": "req:MSG-1|subject:fix: x", "secs": 208.2, "cost_usd": 0.97}}})).unwrap();
        assert_eq!((r.subject.as_str(), r.pool_secs, r.pool_work_secs, r.review_usd), ("fix: x", Some(2400), Some(1292), Some(0.97)));
        let out = locate(vec![stage("pool", "failed", Some(9), Some(2400)), stage("live", "todo", None, None)],
            &Ran { pool_runner: None, pool_work: r.pool_work_secs, tests_on_ci: false, deploy: None });
        assert_eq!((out[0]["where"].as_str(), out[0]["wait_s"].as_i64(), out[1]["where"].as_str()), (Some("unknown"), Some(1108), None));
    }

    /// The shapes the land CLI and the gate write, with every process alive but one.
    #[test]
    fn lands_in_flight_say_what_they_wait_for() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let put = |p: &str, t: &str| {
            let f = home.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, t).unwrap();
        };
        let req = "1798185414098-20-1b6ad8337928";
        put("locks/land-gate-ci/slot-1/owner", "10 desktop 1798185400\n");
        put("locks/land-gate-ci/slot-1/ci-wait-land-ci_cd8d-10-0", "10\n");
        put(&format!("locks/land-gate-ci/slot-1/ci-wait-pool-{req}"), "10\n");
        put("locks/land-gate-ci/slot-2/owner", "11 learning 1798185500\n");
        put(&format!("locks/land-gate-ci/slot-2/ci-wait-pool-{req}"), "11\n");
        put("locks/land-gate-ci/slot-3/owner", "99 dead-worker 1798185500\n");
        put("locks/land-gate-ci/slot-4/owner", "12 done-pool 1798185500\n");
        put(&format!("land-ci/pool/req/{req}"), &json!({"head": "f".repeat(40), "at": 1798185414.0, "lane": "desktop"}).to_string());
        put("land-ci/state/land-ci_cd8d-10-0.json", &json!({"run": {"status": "in_progress", "html_url": "https://github.com/o/r/actions/runs/1"}, "jobs": [{"runner_name": "amux-land-2-a-runner-b"}]}).to_string());
        for (slot, n, pid, rec) in [(5, "1-17-a", 17, json!({"pid": 17, "lane": "own", "at": 1798185600.0, "claimed": 1798185700.0, "head": "c".repeat(40)})),
            (6, "2-18-b", 18, json!({"pid": 18, "lane": "next", "at": 1798185600.0, "head": "b".repeat(40)}))] {
            put(&format!("land-ci/pool/one/{n}"), &rec.to_string());
            put(&format!("locks/land-gate-ci/slot-{slot}/owner"), &format!("{pid} {} 1798185500\n", rec["lane"].as_str().unwrap()));
            put(&format!("locks/land-gate-ci/slot-{slot}/ci-wait-pool-{n}"), "1\n");
        }
        put("locks/land-gate-ci/wait-001798208979-13", "13\nFri\namux-admin\n");
        put("locks/land-gate-ci/wait-001798209304-14", "14\nFri\nresearch\n");
        put("locks/land-329fce997bdd914f/pid", "15\n");
        put("locks/land-329fce997bdd914f/who", "funnel\n");
        put("locks/land-329fce997bdd914f/since", "1798215466\n");
        put("locks/land-329fce997bdd914f/ticket", &format!("funnel\n{}\n", "e".repeat(40)));
        put("locks/land-329fce997bdd914f.q/001798215387-16", &format!("presales\n{}\n/x/.git\n", "d".repeat(40)));
        put("locks/land-329fce997bdd914f.q/.adopt-1", "001798215387-16\n");
        let gate_log = vec![LogRow { ts: 1798186000, worker: "done-pool".into(), what: "pool".into(), ..Default::default() }];
        let f = read_in_flight(home, &gate_log, &|pid, _| pid != 99);
        let of = |w: &str| f.lands.iter().find(|a| a.worker == w).unwrap_or_else(|| panic!("no {w} in {:?}", f.lands));
        let say = |w: &str| of(w).wait.say(&|n| n.to_string());
        assert!(f.measured);
        assert_eq!(f.leftovers.iter().map(|l| l.1.as_str()).collect::<Vec<_>>(), ["dead-worker"], "a slot whose process is gone is a leftover, never a land");
        assert_eq!((of("learning").stage.as_str(), say("learning").as_str()), ("pool", "the check desktop started for several lands, 1 run"));
        assert_eq!(say("desktop"), "its check, running on a land runner");
        assert_eq!((of("desktop").runner.as_deref(), of("desktop").sha.len()), (Some("amux-land-2-a-runner-b"), 40));
        assert_eq!((say("own").as_str(), of("own").since), ("its check on a land runner", 1798185700));
        assert!(of("next").wait.idle() && !of("learning").wait.idle());
        assert_eq!(say("next"), "a runner, place 1 of 1");
        assert_eq!(f.claims, 1, "the claim counts; the check that waits does not");
        assert_eq!(of("done-pool").stage, "review", "the pool answered after this gate took its slot");
        assert_eq!(say("amux-admin"), "a slot in the CI line, place 1 of 2");
        assert_eq!(say("research"), "a slot in the CI line, place 2 of 2");
        assert_eq!((of("funnel").stage.as_str(), of("funnel").since), ("push", 1798215466));
        assert_eq!((say("presales").as_str(), of("presales").sha.len()), ("its turn in the merge queue, place 1 of 1, behind funnel", 40));
        assert_eq!(of("learning").wait.say(&|_| "another worker".into()), "the check another worker started for several lands, 1 run");
        assert_eq!((f.lines[0].busy, f.lines[0].waiting), (5, 2));
        assert!(!read_in_flight(&home.join("nowhere"), &[], &|_, _| true).measured, "no locks folder is unmeasured, never an empty line");
        assert_eq!(Wait::default().say(&|n| n.into()), "something its record does not name");
        assert_eq!((data::elapsed("04-04:01:29"), data::elapsed("05:30"), data::elapsed("x")), (Some(4 * 86400 + 4 * 3600 + 89), Some(330), None));
    }

    #[test]
    fn the_calendar_is_53_weeks_starting_on_a_sunday() {
        use chrono::Datelike;
        for d in ["2026-12-25", "2026-12-26", "2026-12-27"] {
            let today: chrono::NaiveDate = d.parse().unwrap();
            let s = grid_start(today);
            assert_eq!(s.weekday(), chrono::Weekday::Sun);
            let n = (today - s).num_days() + 1;
            assert!((365..=data::CALENDAR_DAYS).contains(&n), "{d}: {n}");
        }
    }

    #[test]
    fn a_commit_on_main_says_why_it_is_not_live() {
        let pending = json!({"tip_state": "pending"});
        assert_eq!(landed_state(Some(Live::NotYet), Some(&pending)).1, "active");
        assert!(landed_state(Some(Live::NotYet), Some(&pending)).3.unwrap().contains("still running"));
        assert_eq!(landed_state(Some(Live::At(9)), None), ("live", "live", Some(9), None));
        assert_eq!(landed_state(None, None).1, "landed", "a repository with no deploy record is on main, not live");
    }

    #[test]
    fn a_bad_filter_is_refused_by_name() {
        let q = |k: &str, v: &str| Filter::of(&HashMap::from([(k.to_string(), v.to_string())]));
        assert!(q("day", "yesterday").is_err());
        assert!(q("state", "sleeping").is_err());
        assert!(q("where", "moon").is_err());
        assert!(q("where", "gke").is_ok() && q("state", "pool").is_ok());
    }

    #[test]
    fn a_viewer_sees_the_workers_the_worker_list_would_show_them() {
        use crate::api::org::MemberScope;
        let mut workers = Workers::default();
        for (n, g, isolated) in [("a", "ops", false), ("b", "gtm", false), ("iso", "gtm", true)] {
            workers.by_name.insert(n.into(), data::Worker { groups: vec![g.into()], isolated, dir: String::new() });
        }
        workers.renamed.insert("old-a".into(), "a".into());
        let see = |v: &Viewer| ["a", "old-a", "b", "iso", ""].iter().map(|n| v.sees(&workers, n)).collect::<Vec<_>>();
        let owner = Viewer { scope: None, peer: None, isolated: false };
        assert_eq!((see(&owner), owner.whole()), (vec![true; 5], true));
        let member = Viewer { scope: Some(MemberScope::Worker("a".into())), peer: None, isolated: false };
        assert_eq!((see(&member), member.whole()), (vec![true, true, false, false, false], false));
        let peer = Viewer { scope: None, peer: Some("b".into()), isolated: false };
        assert_eq!(see(&peer), [true, true, true, false, true]);
        let alone = Viewer { scope: None, peer: Some("iso".into()), isolated: true };
        assert_eq!((see(&alone), alone.whole()), (vec![false, false, false, true, false], false));
    }
}
