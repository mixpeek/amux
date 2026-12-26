//! `amux app land`: a worker's commits are put on the linked branch, checked in
//! the App's sandbox, and pushed (docs/design/apps-cicd.md, "Landing").
//!
//! The worker sends a git bundle: its own objects, from its own checkout, so
//! this server never reads a path a worker names. Each commit is replayed onto
//! the branch's newest one without a working tree, the link's checks run on the
//! result, and that exact commit is pushed. A push that loses a race fetches,
//! replays and checks again. Nothing here can force a push.
//!
//! The row in `app_lands` holds the commit before it is pushed, so a crash in
//! the middle of a push is answered by asking the branch ([`recover`]).
//!
//! Log signal: `verdict=app_land_finished` with the state, stage, attempts and
//! reason of every land; `app_land_recovered` for each one a restart ended.

use super::app_release::{self as release, failed, git, now, said, write, Access, Begin, Running, Stop, FETCH_LIMIT, ONE, RUN_LIMIT};
use crate::db::SharedStore;
use rusqlite::params;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Times a land is composed again because someone else pushed first.
const ATTEMPTS: usize = 5;
const MAX_COMMITS: usize = 200;
pub const MAX_BUNDLE: usize = 50 * 1024 * 1024;
/// Lands of one App that may wait or run at once.
pub const QUEUE: i64 = 10;
/// How long a land waits for another release of its App before giving up on its own.
const RELEASE_WAIT: Duration = Duration::from_secs(1800);

#[derive(Debug, Clone)]
pub struct Land {
    pub id: String,
    pub app: String,
    pub repo: String,
    pub branch: String,
    pub checks: String,
    pub linked_by: String,
    pub requested_by: String,
    pub request: String,
    pub release: bool,
    /// `npm`, or empty for no packages.
    pub install: String,
}

pub fn land_dir(home: &Path, id: &str) -> PathBuf {
    home.join("app-lands").join(id)
}

/// The messages a land serves: the one named, and those its commits name.
fn requests(named: &str, messages: &str) -> String {
    let mut all: Vec<String> = Vec::new();
    let trailers = messages.lines().filter_map(|l| l.trim().strip_prefix("Amux-Request:"));
    for r in std::iter::once(named).chain(trailers).flat_map(|t| t.split(',')).map(str::trim) {
        if valid_request(r) && !all.iter().any(|a| a == r) {
            all.push(r.to_string());
        }
    }
    all.join(", ")
}

pub fn valid_request(r: &str) -> bool {
    r.strip_prefix("MSG-").is_some_and(|n| !n.is_empty() && n.len() < 16 && n.bytes().all(|b| b.is_ascii_digit()))
}

async fn ask(mirror: &Path, args: &[&str]) -> Result<String, String> {
    let mut c = git(mirror);
    c.args(args);
    said(c, FETCH_LIMIT).await
}

/// Replay `tip..head` onto `tip` with no working tree. A change already there is
/// dropped; a conflict ends the land and names its files.
async fn compose(mirror: &Path, dir: &Path, tip: &str, head: &str) -> Result<String, String> {
    let range = format!("{tip}..{head}");
    ask(mirror, &["merge-base", tip, head]).await.map_err(|_| "this change shares no history with the branch".to_string())?;
    if ask(mirror, &["rev-list", "--min-parents=2", "--count", &range]).await? != "0" {
        return Err("this change holds a merge commit; rebase it onto the branch so it is a line of commits".into());
    }
    let list = ask(mirror, &["rev-list", "--reverse", &range]).await?;
    let commits: Vec<&str> = list.lines().collect();
    if commits.is_empty() {
        return Err("nothing to land: every commit is already on the branch".into());
    }
    if commits.len() > MAX_COMMITS {
        return Err(format!("{} commits; a land takes at most {MAX_COMMITS}", commits.len()));
    }
    // Already on top of the branch: land the worker's own commits, unchanged.
    if ask(mirror, &["merge-base", "--is-ancestor", tip, head]).await.is_ok() {
        return Ok(head.to_string());
    }
    let mut onto = tip.to_string();
    for c in commits {
        let base = format!("--merge-base={c}^");
        let tree = ask(mirror, &["merge-tree", "--write-tree", "--name-only", "--no-messages", &base, &onto, c]).await;
        let tree = match tree {
            Ok(t) => t.lines().next().unwrap_or("").to_string(),
            Err(_) => {
                // A conflict exits 1 with its files on stdout, which `said` drops.
                let mut g = git(mirror);
                g.args(["merge-tree", "--write-tree", "--name-only", "--no-messages", &base, &onto, c]);
                let run = g.kill_on_drop(true).output();
                let out = tokio::time::timeout(FETCH_LIMIT, run).await.map_err(|_| "git took too long".to_string())?.map_err(|e| e.to_string())?;
                let text = String::from_utf8_lossy(&out.stdout).into_owned();
                let files: Vec<&str> = text.lines().skip(1).filter(|l| !l.is_empty()).take(20).collect();
                return Err(format!("{} conflicts with the branch in {}; rebase it and land again", &c[..10], if files.is_empty() { "files git did not name".into() } else { files.join(", ") }));
            }
        };
        if tree == ask(mirror, &["rev-parse", &format!("{onto}^{{tree}}")]).await? {
            continue;
        }
        let who = ask(mirror, &["log", "-1", "--date=raw", "--format=%an%x00%ae%x00%ad%x00%cn%x00%ce", c]).await?;
        let who: Vec<&str> = who.split('\0').collect();
        let [an, ae, ad, cn, ce] = who[..] else { return Err(format!("{c} has no readable author")) };
        let msg = dir.join("message");
        std::fs::write(&msg, ask(mirror, &["log", "-1", "--format=%B", c]).await? + "\n").map_err(|e| e.to_string())?;
        let mut g = git(mirror);
        g.env("GIT_AUTHOR_NAME", an).env("GIT_AUTHOR_EMAIL", ae).env("GIT_AUTHOR_DATE", ad).env("GIT_COMMITTER_NAME", cn).env("GIT_COMMITTER_EMAIL", ce);
        g.args(["commit-tree", &tree, "-p", &onto, "-F"]).arg(&msg);
        onto = said(g, FETCH_LIMIT).await?;
    }
    if onto == tip {
        return Err("nothing to land: the branch already has every change here".into());
    }
    Ok(onto)
}

struct Run {
    store: SharedStore,
    home: PathBuf,
    land: Land,
    stages: Vec<Value>,
    log: String,
    attempts: usize,
}

impl Run {
    async fn stage(&mut self, name: &'static str) -> Result<(), Stop> {
        release::close(&mut self.stages, "done");
        self.stages.push(release::opened(name));
        let (id, stages, n) = (self.land.id.clone(), Value::Array(self.stages.clone()).to_string(), self.attempts as i64);
        write(&self.store, move |c| c.execute("UPDATE app_lands SET stage = ?2, stages = ?3, attempts = ?4 WHERE id = ?1", params![id, name, stages, n]))
            .await.map_err(|e| failed(format!("the land could not be recorded: {e}")))
    }

    /// The commit now on the branch.
    async fn steps(&mut self) -> Result<String, Stop> {
        let l = self.land.clone();
        let _turn = ONE.acquire().await.map_err(|e| failed(e.to_string()))?;
        let dir = land_dir(&self.home, &l.id);
        let bundle = dir.join("change.bundle");
        let tip_ref = format!("refs/heads/{}", l.branch);
        let mine = format!("refs/amux/land/{}", l.id);
        let mut lost = String::new();
        while self.attempts < ATTEMPTS {
            self.attempts += 1;
            self.stage("fetch").await?;
            let mirror = release::sync(&self.home, &l.app, &l.repo, &l.branch, &l.linked_by).await.map_err(failed)?;
            let tip = ask(&mirror, &["rev-parse", "--verify", "-q", &tip_ref]).await.map_err(failed)?;
            let mut c = git(&mirror);
            c.args(["-c", "protocol.file.allow=always", "-c", "transfer.fsckObjects=true", "fetch", "-q", "--no-tags", "--no-recurse-submodules", "--"])
                .arg(&bundle).arg(format!("+HEAD:{mine}"));
            said(c, FETCH_LIMIT).await.map_err(|e| failed(format!("the change could not be read: {e}. Fetch the branch, rebase onto it and land again")))?;
            let head = ask(&mirror, &["rev-parse", "--verify", "-q", &format!("{mine}^{{commit}}")]).await.map_err(failed)?;

            self.stage("compose").await?;
            let sha = compose(&mirror, &dir, &tip, &head).await.map_err(failed)?;
            let subject = ask(&mirror, &["log", "-1", "--format=%s", &sha]).await.map_err(failed)?;
            let messages = ask(&mirror, &["log", "--format=%B", &format!("{tip}..{sha}")]).await.map_err(failed)?;
            let count: i64 = ask(&mirror, &["rev-list", "--count", &format!("{tip}..{sha}")]).await.ok().and_then(|n| n.parse().ok()).unwrap_or(0);
            let (id, b, h, s, req) = (l.id.clone(), tip.clone(), head, sha.clone(), requests(&l.request, &messages));
            write(&self.store, move |c| {
                c.execute("UPDATE app_lands SET base = ?2, head = ?3, sha = ?4, subject = ?5, request = ?6, commits = ?7 WHERE id = ?1",
                    params![id, b, h, s, subject.chars().take(200).collect::<String>(), req, count])
            }).await.map_err(failed)?;

            self.stage("checks").await?;
            let room = release::checkout(&mirror, &sha, &dir.join("work")).await.map_err(failed)?;
            let (ready, said_) = super::app_packages::install(&self.home, &room, &l.install).await;
            self.log.push_str(&said_);
            ready.map_err(failed)?;
            let (ran, said_) = release::command(&room, "checks", &l.checks, &[("AMUX_COMMIT", sha.clone())], RUN_LIMIT).await;
            self.log.push_str(&said_);
            ran.map_err(failed)?;

            self.stage("push").await?;
            let pushed = push(&l, &mirror, &sha).await;
            let Err(why) = pushed else { return Ok(sha) };
            // Lost a race only if the branch moved; anything else is the remote's answer.
            let mirror = release::sync(&self.home, &l.app, &l.repo, &l.branch, &l.linked_by).await.map_err(failed)?;
            if ask(&mirror, &["merge-base", "--is-ancestor", &sha, &tip_ref]).await.is_ok() {
                return Ok(sha);
            }
            if ask(&mirror, &["rev-parse", &tip_ref]).await.map_err(failed)? == tip {
                return Err(failed(format!("{} refused the push: {why}", l.repo)));
            }
            lost = why;
            release::close(&mut self.stages, "failed");
            self.log.push_str(&format!("attempt {}: someone pushed to {} first; composing and checking again\n", self.attempts, l.branch));
        }
        Err(failed(format!("{} moved during each of {ATTEMPTS} attempts; land again when it is quieter ({lost})", l.branch)))
    }
}

/// Push one commit to one branch. The remote refuses anything that is not a
/// fast-forward, and nothing here asks it to do otherwise.
async fn push(l: &Land, mirror: &Path, sha: &str) -> Result<(), String> {
    let remote = release::Remote::parse(&l.repo)?;
    let mut c = git(mirror);
    let hint = release::credential(&mut c, &remote, &l.linked_by, Access::Write).await?;
    c.args(["push", "-q", "--", &remote.url(), &format!("{sha}:refs/heads/{}", l.branch)]);
    said(c, FETCH_LIMIT).await.map(|_| ()).map_err(|e| format!("{e}{hint}"))
}

/// Run one land to its end, then the release the link asks for.
pub async fn run(store: SharedStore, home: PathBuf, land: Land) {
    let _mark = Running::new(&land.id);
    let mut r = Run { store: store.clone(), home: home.clone(), land: land.clone(), stages: vec![], log: String::new(), attempts: 0 };
    let end = r.steps().await;
    let (state, sha, why) = match end {
        Ok(sha) => ("landed", sha, String::new()),
        Err(s) => (s.state, String::new(), s.why),
    };
    release::close(&mut r.stages, if state == "landed" { "done" } else { "failed" });
    let stage = r.stages.last().and_then(|s| s["name"].as_str()).unwrap_or("queued").to_string();
    let (id, w, stages, log, attempts) = (land.id.clone(), why.clone(), Value::Array(r.stages).to_string(), r.log, r.attempts);
    let kept = write(&store, move |c| {
        c.execute("UPDATE app_lands SET state = ?2, error = ?3, stages = ?4, log = ?5, finished_at = ?6 WHERE id = ?1", params![id, state, w, stages, log, now()])
    }).await;
    tracing::warn!(target: "amux::apps", app = %land.app, land = %land.id, by = %land.requested_by, state, stage = %stage, attempts, sha = %sha, reason = %why,
        recorded = kept.is_ok(), record_error = kept.as_ref().err().map(String::as_str).unwrap_or(""), measured = true, n_considered = 1, verdict = "app_land_finished", "an App land ended");
    tidy(&home, &land.id);
    if state == "landed" && land.release {
        release_after(&store, &home, &land).await;
    }
}

/// Release the branch's newest commit, which holds this land and any after it.
/// It waits for a release already running, so two lands cannot go live in the
/// wrong order.
async fn release_after(store: &SharedStore, home: &Path, land: &Land) {
    let give_up = std::time::Instant::now() + RELEASE_WAIT;
    let why = loop {
        match release::begin(store, home, &land.app, "", &land.requested_by, &land.request).await {
            Ok(Begin::Started(rel)) => {
                let (id, r) = (land.id.clone(), rel.clone());
                if let Err(e) = write(store, move |c| c.execute("UPDATE app_lands SET release_id = ?2 WHERE id = ?1", params![id, r])).await {
                    tracing::warn!(target: "amux::apps", land = %land.id, release = %rel, error = %e, measured = true, n_considered = 1,
                        verdict = "app_land_release_unlinked", "a land's release started and was not written on the land");
                }
                return;
            }
            Ok(Begin::Busy) if std::time::Instant::now() < give_up => tokio::time::sleep(Duration::from_secs(2)).await,
            Ok(Begin::Busy) => break "another release of this App ran for 30 minutes".to_string(),
            Ok(Begin::NoLink) => break "the App was unlinked".to_string(),
            Err(e) => break e,
        }
    };
    let (id, w) = (land.id.clone(), format!("landed, and not released: {why}"));
    let kept = write(store, move |c| c.execute("UPDATE app_lands SET error = ?2 WHERE id = ?1", params![id, w])).await;
    tracing::warn!(target: "amux::apps", app = %land.app, land = %land.id, reason = %why, record_error = kept.as_ref().err().map(String::as_str).unwrap_or(""), measured = true, n_considered = 1,
        verdict = "app_land_not_released", "an App land did not start its release");
}

/// The worker's change and its checkout are not kept: the commits are on the
/// branch, or the worker still has them.
fn tidy(home: &Path, id: &str) {
    release::discard(&land_dir(home, id));
}

/// End every land no process is running. Before the push nothing left this
/// server. During it, the branch itself says whether the commit arrived.
/// None when the unfinished ones could not be read.
pub async fn recover(store: &SharedStore, home: &Path) -> Option<usize> {
    let rows = store.read_async(|c| {
        let mut q = c.prepare("SELECT id, app, repo, branch, linked_by, stage, sha, stages FROM app_lands WHERE finished_at IS NULL")?;
        let rows = q.query_map([], |r| {
            Ok(([r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?], r.get::<_, String>(7)?))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }).await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(target: "amux::apps", error = %e, measured = false, verdict = "app_land_recovery_unread", "unfinished App lands could not be read");
            return None;
        }
    };
    let mut ended = 0;
    for ([id, app, repo, branch, linked_by, stage, sha], stages) in rows {
        if release::is_running(&id) {
            continue;
        }
        let (state, why) = if stage != "push" || sha.is_empty() {
            ("interrupted", "amux stopped before the push; nothing was landed. Land it again".to_string())
        } else {
            let _turn = ONE.acquire().await;
            match release::sync(home, &app, &repo, &branch, &linked_by).await {
                Err(e) => ("unknown", format!("amux stopped during the push and the branch could not be read since: {e}. Look for {sha} on {branch}")),
                Ok(m) => match ask(&m, &["merge-base", "--is-ancestor", &sha, &format!("refs/heads/{branch}")]).await {
                    Ok(_) => ("landed", "amux stopped during the push, which had arrived. If the App should have been released, release it now".into()),
                    Err(_) => ("interrupted", "amux stopped during the push, which did not arrive. Land it again".into()),
                },
            }
        };
        let mut s: Vec<Value> = serde_json::from_str(&stages).unwrap_or_default();
        if let Some(l) = s.last_mut() {
            l["state"] = json!(if state == "landed" { "done" } else { "failed" });
        }
        tracing::warn!(target: "amux::apps", app = %app, land = %id, state, reason = %why, measured = true, n_considered = 1,
            verdict = "app_land_recovered", "an App land cut off by a restart was ended");
        let (i, s) = (id.clone(), Value::Array(s).to_string());
        match write(store, move |c| c.execute("UPDATE app_lands SET state = ?2, error = ?3, stages = ?4, finished_at = ?5 WHERE id = ?1", params![i, state, why, s, now()])).await {
            Ok(()) => ended += 1,
            Err(e) => tracing::warn!(target: "amux::apps", app = %app, land = %id, error = %e, measured = true, n_considered = 1,
                verdict = "app_land_recovery_unrecorded", "an App land cut off by a restart was settled and could not be recorded"),
        }
        tidy(home, &id);
    }
    Some(ended)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_land_carries_the_messages_it_names_and_its_commits_name() {
        let m = "fix: a\n\nAmux-Request: MSG-2, MSG-3\n\nfix: b\n\nAmux-Request: MSG-2\nAmux-Request: rm -rf\n";
        assert_eq!(requests("MSG-1", m), "MSG-1, MSG-2, MSG-3");
        assert_eq!(requests("", "no trailer"), "");
        assert!(!valid_request("MSG-") && !valid_request("MSG-1x") && !valid_request("1"));
    }
}
