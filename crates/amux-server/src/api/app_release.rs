//! One release of an App: fetch the commit, run the repository's checks and
//! build in a sandbox, switch the page, check its health, and put the last
//! version back when that fails (docs/design/apps-cicd.md).
//!
//! The row in `app_releases` is written before the page changes, so a crash
//! at any point leaves enough to know which version is serving and to restore
//! the one before it ([`recover`]).
//!
//! Log signal: `verdict=app_release_finished` with the state, stage and reason
//! of every release, and `app_release_recovered` for each one a restart ended.

use super::app_packages;
use super::app_run;
use super::app_sandbox::{self as sandbox, Ended, Room};
use crate::db::{SharedStore, WriteOutcome};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const MAX_ARTIFACT: u64 = 10 * 1024 * 1024;
const LOG_TAIL: usize = 16 * 1024;
const KEEP_RELEASES: usize = 20;
pub(crate) const FETCH_LIMIT: Duration = Duration::from_secs(300);
pub(crate) const RUN_LIMIT: Duration = Duration::from_secs(600);
const HEALTH_LIMIT: Duration = Duration::from_secs(90);
/// One land or release works at a time: they share the mirrors and this machine.
pub(crate) static ONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Debug, Clone, PartialEq)]
pub enum Remote {
    Github { owner: String, name: String },
    Https(String),
    /// A repository on this server. Only the owner may link one.
    Local(PathBuf),
}

impl Remote {
    pub fn parse(raw: &str) -> Result<Remote, String> {
        let raw = raw.trim();
        if raw.starts_with('/') {
            if raw.chars().any(char::is_control) {
                return Err("that path has characters a repository path cannot have".into());
            }
            return Ok(Remote::Local(PathBuf::from(raw)));
        }
        let Some(rest) = raw.strip_prefix("https://") else {
            return Err("a repository is https://github.com/owner/name, another https:// address, or an absolute path on this server; ssh is not supported yet".into());
        };
        if rest.contains('@') {
            return Err("leave the login out of the address: amux keeps no credential in a link".into());
        }
        if rest.is_empty() || !rest.contains('/') || rest.chars().any(|c| c.is_whitespace() || c.is_control() || "?#\\\"'".contains(c)) {
            return Err("that is not a repository address".into());
        }
        let Some(path) = rest.strip_prefix("github.com/") else { return Ok(Remote::Https(raw.to_string())) };
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        let ok = |s: &str| !s.is_empty() && !s.starts_with(['.', '-']) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        match path.split_once('/') {
            Some((o, n)) if ok(o) && ok(n) => Ok(Remote::Github { owner: o.into(), name: n.into() }),
            _ => Err("a GitHub repository is https://github.com/owner/name".into()),
        }
    }
    pub fn url(&self) -> String {
        match self {
            Remote::Github { owner, name } => format!("https://github.com/{owner}/{name}"),
            Remote::Https(u) => u.clone(),
            Remote::Local(p) => p.to_string_lossy().into_owned(),
        }
    }
}

pub fn valid_branch(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 200
        && !b.starts_with(['-', '/', '.'])
        && !b.starts_with("refs/")
        && !b.ends_with(['/', '.'])
        && !b.ends_with(".lock")
        && !b.contains("..")
        && !b.contains("//")
        && b.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_./".contains(&c))
}

pub fn valid_artifact(a: &str) -> bool {
    !a.is_empty() && a.len() <= 300 && !a.starts_with(['/', '-']) && !a.split('/').any(|s| s == ".." || s.is_empty()) && !a.chars().any(char::is_control)
}

pub fn valid_sha(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// ── A token for one repository ──────────────────────────────────────────────

/// A credential that cannot be printed by accident.
struct Token(String);
impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(hidden)")
    }
}

/// What a token may do with the repository's contents.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Access {
    Read,
    Write,
}

struct GithubApp {
    id: String,
    pem: String,
    api: String,
}

impl GithubApp {
    /// `None` when the owner has not configured one: a public repository needs none.
    fn from_env() -> Result<Option<GithubApp>, String> {
        let get = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let (Some(id), Some(key)) = (get("AMUX_GITHUB_APP_ID"), get("AMUX_GITHUB_APP_KEY")) else { return Ok(None) };
        let pem = std::fs::read_to_string(&key).map_err(|e| format!("AMUX_GITHUB_APP_KEY could not be read: {e}"))?;
        Ok(Some(GithubApp { id, pem, api: "https://api.github.com".into() }))
    }

    /// A token for `owner/name` alone, for its contents and nothing else.
    /// `Ok(None)`: the App is not installed on that repository.
    async fn token(&self, owner: &str, name: &str, access: Access) -> Result<Option<Token>, String> {
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(self.pem.as_bytes()).map_err(|_| "AMUX_GITHUB_APP_KEY is not an RSA key".to_string())?;
        let now = crate::config::now_f64() as i64;
        let jwt = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
            &json!({"iat": now - 60, "exp": now + 300, "iss": self.id}),
            &key,
        ).map_err(|_| "the GitHub App request could not be signed".to_string())?;
        let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).user_agent("amux").build().map_err(|e| e.to_string())?;
        let ask = |r: reqwest::RequestBuilder| r.bearer_auth(&jwt).header("accept", "application/vnd.github+json").send();
        let found = ask(http.get(format!("{}/repos/{owner}/{name}/installation", self.api))).await.map_err(|e| format!("GitHub did not answer: {}", e.without_url()))?;
        if found.status().as_u16() == 404 {
            return Ok(None);
        }
        if !found.status().is_success() {
            return Err(format!("GitHub refused the App (HTTP {})", found.status().as_u16()));
        }
        let install = found.json::<Value>().await.ok().and_then(|v| v["id"].as_i64()).ok_or("GitHub named no installation")?;
        let made = ask(http.post(format!("{}/app/installations/{install}/access_tokens", self.api))
            .json(&json!({"repositories": [name], "permissions": {"contents": if access == Access::Write { "write" } else { "read" }}}))).await
            .map_err(|e| format!("GitHub did not answer: {}", e.without_url()))?;
        if !made.status().is_success() {
            return Err(format!("GitHub made no token for that repository (HTTP {})", made.status().as_u16()));
        }
        match made.json::<Value>().await.ok().and_then(|v| v["token"].as_str().map(String::from)) {
            Some(t) => Ok(Some(Token(t))),
            None => Err("GitHub's answer held no token".into()),
        }
    }
}

/// Remove a folder and everything in it. One that is not there is fine; one that
/// stays is the caller's error, because what is left in it would be used again.
fn clear(dir: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{} could not be cleared: {e}", dir.display())),
        _ => Ok(()),
    }
}

/// Remove what a finished release no longer needs. What stays costs disk and
/// nothing else, so it is reported and the release goes on.
pub(crate) fn discard(path: &Path) {
    let gone = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
    match gone {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => tracing::warn!(target: "amux::apps", path = %path.display(), error = %e,
            measured = true, n_considered = 1, verdict = "app_release_files_left", "files of a finished App release could not be removed"),
        _ => {}
    }
}

// ── git, which runs none of the repository's code ───────────────────────────

pub(crate) fn git(mirror: &Path) -> tokio::process::Command {
    let mut c = tokio::process::Command::new("git");
    c.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin".into()))
        .env("HOME", mirror)
        .env("GIT_DIR", mirror)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.hooksPath=/dev/null", "-c", "credential.helper=", "-c", "gc.auto=0", "-c", "protocol.allow=never", "-c", "protocol.https.allow=always"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    c
}

pub(crate) async fn said(mut c: tokio::process::Command, limit: Duration) -> Result<String, String> {
    let run = c.kill_on_drop(true).output();
    let out = tokio::time::timeout(limit, run).await.map_err(|_| format!("git took over {} s", limit.as_secs()))?.map_err(|e| format!("git could not start: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    Err(String::from_utf8_lossy(&out.stderr).trim().chars().take(600).collect())
}

/// Let one git command reach `remote`, with a token for that repository when the
/// owner linked it. Answers what to add to an error, naming what is missing.
pub(crate) async fn credential(c: &mut tokio::process::Command, remote: &Remote, linked_by: &str, access: Access) -> Result<&'static str, String> {
    match remote {
        Remote::Local(_) => {
            c.args(["-c", "protocol.file.allow=always"]);
        }
        Remote::Github { owner, name } if linked_by == "owner" => match GithubApp::from_env()? {
            None => return Ok(". If it is private, the owner sets AMUX_GITHUB_APP_ID and AMUX_GITHUB_APP_KEY in server.env"),
            Some(app) => match app.token(owner, name, access).await? {
                None => return Ok(". If it is private, the owner installs the GitHub App on it"),
                Some(t) => {
                    use base64::Engine as _;
                    let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{}", t.0));
                    // The environment of this one git process: not argv, not the mirror's config.
                    c.env("GIT_CONFIG_COUNT", "1")
                        .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
                        .env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {basic}"));
                }
            },
        },
        Remote::Github { .. } => return Ok(". A worker linked it, so amux used no credential; if it is private, the owner links it"),
        Remote::Https(_) => {}
    }
    Ok("")
}

/// The App's mirror, with the linked branch, and only it, fetched now.
pub(crate) async fn sync(home: &Path, app: &str, repo: &str, branch: &str, linked_by: &str) -> Result<PathBuf, String> {
    let remote = Remote::parse(repo)?;
    let mirror = home.join("app-repos").join(format!("{app}.git"));
    // Another repository linked since the last release starts over.
    let marker = mirror.join("amux-remote");
    if std::fs::read_to_string(&marker).ok().as_deref() != Some(repo) {
        clear(&mirror)?;
        std::fs::create_dir_all(&mirror).map_err(|e| e.to_string())?;
        let mut c = git(&mirror);
        c.args(["init", "-q", "--bare"]);
        said(c, FETCH_LIMIT).await?;
        std::fs::write(&marker, repo).map_err(|e| e.to_string())?;
    }
    let mut c = git(&mirror);
    let hint = credential(&mut c, &remote, linked_by, Access::Read).await?;
    let tip = format!("refs/heads/{branch}");
    c.args(["fetch", "-q", "--no-tags", "--no-recurse-submodules", "--", &remote.url(), &format!("+{tip}:{tip}")]);
    said(c, FETCH_LIMIT).await.map_err(|e| format!("could not fetch {branch} from {}: {e}{hint}", remote.url()))?;
    Ok(mirror)
}

/// The commit to release: the one asked for when it is on the linked branch,
/// else the branch's newest.
async fn fetch(home: &Path, job: &Job) -> Result<(PathBuf, String, String), String> {
    let mirror = sync(home, &job.app, &job.repo, &job.branch, &job.linked_by).await?;
    let tip = format!("refs/heads/{}", job.branch);
    let want = if job.sha.is_empty() { tip.clone() } else { job.sha.clone() };
    let mut c = git(&mirror);
    c.args(["rev-parse", "--verify", "-q", &format!("{want}^{{commit}}")]);
    let sha = said(c, FETCH_LIMIT).await.map_err(|_| format!("{} is not a commit on {}", job.sha, job.branch))?;
    let mut c = git(&mirror);
    c.args(["merge-base", "--is-ancestor", &sha, &tip]);
    said(c, FETCH_LIMIT).await.map_err(|_| format!("{sha} is not on {}: land it first", job.branch))?;
    let mut c = git(&mirror);
    c.args(["log", "-1", "--format=%s", &sha]);
    let subject = said(c, FETCH_LIMIT).await?;
    Ok((mirror, sha, subject.chars().take(200).collect()))
}

/// A fresh room holding exactly `sha`'s files.
pub(crate) async fn checkout(mirror: &Path, sha: &str, at: &Path) -> Result<Room, String> {
    clear(at)?;
    let room = Room::new(at).map_err(|e| format!("could not make a checkout: {e}"))?;
    let mut c = git(mirror);
    c.env("GIT_WORK_TREE", room.src()).env("GIT_INDEX_FILE", room.root.join("index")).current_dir(room.src());
    c.args(["read-tree", "-u", "--reset", sha]);
    said(c, FETCH_LIMIT).await.map_err(|e| format!("could not check out {sha}: {e}"))?;
    Ok(room)
}

// ── The page ────────────────────────────────────────────────────────────────

pub fn digest(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn page_file(app: &str) -> PathBuf {
    super::pages::root().join(app).join("index.html")
}

/// Hash of what the App serves now.
pub fn serving(app: &str) -> Option<String> {
    std::fs::read(page_file(app)).ok().map(|b| digest(&b))
}

/// Replace `path` in one step: a reader sees the whole old file or the whole new one.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_file_name(".index.html.release");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(d) = path.parent() {
        // The new file is in place whether or not this succeeds, so it is not an
        // error of the switch: a power cut now could bring the old name back.
        if let Err(e) = std::fs::File::open(d).and_then(|d| d.sync_all()) {
            tracing::warn!(target: "amux::apps", path = %path.display(), error = %e, measured = true, n_considered = 1,
                verdict = "app_release_unsynced", "an App's page was replaced and its folder could not be synced to disk");
        }
    }
    Ok(())
}

pub fn release_dir(home: &Path, app: &str, id: &str) -> PathBuf {
    home.join("app-releases").join(app).join(id)
}

#[derive(Debug, PartialEq)]
enum Restored {
    /// The last version is serving.
    Yes,
    /// Someone changed the page after the switch; their version stays.
    Edited,
}

/// Put the saved version back, only over the bytes this release wrote.
fn put_back(home: &Path, app: &str, id: &str, artifact: &str, previous: &str) -> Result<Restored, String> {
    match serving(app) {
        Some(h) if h == previous => Ok(Restored::Yes),
        Some(h) if h == artifact => {
            let saved = std::fs::read(release_dir(home, app, id).join("previous.html")).map_err(|e| format!("the saved version could not be read: {e}"))?;
            if digest(&saved) != previous {
                return Err("the saved version does not match its recorded hash".into());
            }
            replace(&page_file(app), &saved).map_err(|e| format!("the saved version could not be put back: {e}"))?;
            Ok(Restored::Yes)
        }
        Some(_) => Ok(Restored::Edited),
        None => Err("the App's page could not be read".into()),
    }
}

/// The one outcome that leaves an unhealthy version serving: its own error line.
fn rollback_failed(app: &str, id: &str, why: &str) {
    tracing::error!(target: "amux::apps", app, release = id, reason = why, measured = true, n_considered = 1,
        verdict = "app_release_rollback_failed", "an App is serving a version that did not pass its health check");
}

// ── The run ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    pub app: String,
    pub repo: String,
    pub branch: String,
    /// The commit asked for; empty for the branch's newest.
    pub sha: String,
    pub checks: String,
    pub build: String,
    pub artifact: String,
    pub health: String,
    pub linked_by: String,
    /// `page`, or `port` with the command that serves `$PORT`.
    pub kind: String,
    pub start: String,
    /// `npm`, or empty for no packages.
    pub install: String,
}

pub(crate) struct Stop {
    pub state: &'static str,
    pub why: String,
}
pub(crate) fn failed(why: impl Into<String>) -> Stop {
    Stop { state: "failed", why: why.into() }
}

pub(crate) fn now() -> i64 {
    crate::config::now_f64() as i64
}

fn running() -> &'static Mutex<HashSet<String>> {
    static R: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

pub(crate) fn is_running(id: &str) -> bool {
    running().lock().unwrap_or_else(|e| e.into_inner()).contains(id)
}

/// This process is working on the release or land; `recover` leaves it alone.
pub(crate) struct Running(String);
impl Running {
    pub(crate) fn new(id: &str) -> Running {
        running().lock().unwrap_or_else(|e| e.into_inner()).insert(id.into());
        Running(id.into())
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        running().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

pub(crate) async fn write<F>(store: &SharedStore, f: F) -> Result<(), String>
where
    F: FnOnce(&Connection) -> rusqlite::Result<usize> + Send + 'static,
{
    store.write_async(move |c| f(c).map(|n| WriteOutcome { applied: n > 0, events: vec![] })).await.map(|_| ()).map_err(|e| format!("{e:#}"))
}

/// A stage beginning now, as Pipelines reads it.
pub(crate) fn opened(name: &str) -> Value {
    json!({"name": name, "state": "active", "at": now(), "secs": null, "where": "local"})
}

/// End the stage that is running, if one is.
pub(crate) fn close(stages: &mut [Value], state: &str) {
    if let Some(s) = stages.last_mut().filter(|s| s["state"] == "active") {
        s["secs"] = json!((now() - s["at"].as_i64().unwrap_or_else(now)).max(0));
        s["state"] = json!(state);
    }
}

/// One of the repository's commands, in the sandbox: how it ended, and what it
/// printed, for the record.
pub(crate) async fn command(room: &Room, what: &str, script: &str, env: &[(&str, String)], limit: Duration) -> (Result<(), String>, String) {
    let out = room.root.with_extension("log");
    let ended = match sandbox::run(room, &["/bin/sh", "-c", script], env, &out, limit).await {
        Ok(e) => e,
        Err(e) => return (Err(e), String::new()),
    };
    let log = format!("$ {what}: {script}\n{}\n", tail(&out));
    let r = match ended {
        Ended::Exit(0) => Ok(()),
        Ended::Exit(n) => Err(format!("{what} exited {n}")),
        Ended::TimedOut => Err(format!("{what} took over {} s", limit.as_secs())),
    };
    (r, log)
}

struct Run {
    store: SharedStore,
    home: PathBuf,
    job: Job,
    stages: Vec<Value>,
    log: String,
}

impl Run {
    async fn stage(&mut self, name: &'static str) -> Result<(), Stop> {
        close(&mut self.stages, "done");
        self.stages.push(opened(name));
        let (id, stages) = (self.job.id.clone(), Value::Array(self.stages.clone()).to_string());
        write(&self.store, move |c| c.execute("UPDATE app_releases SET stage = ?2, stages = ?3 WHERE id = ?1", params![id, name, stages]))
            .await.map_err(|e| failed(format!("the release could not be recorded: {e}")))
    }

    async fn command(&mut self, room: &Room, what: &str, script: &str, env: &[(&str, String)], limit: Duration) -> Result<(), String> {
        let (r, log) = command(room, what, script, env, limit).await;
        self.log.push_str(&log);
        r
    }

    /// A fresh checkout with its packages in place, when the link asks for them.
    async fn room(&mut self, mirror: &Path, sha: &str, at: &Path) -> Result<Room, String> {
        let room = checkout(mirror, sha, at).await?;
        let (r, log) = app_packages::install(&self.home, &room, &self.job.install).await;
        self.log.push_str(&log);
        r.map(|_| room)
    }

    async fn steps(&mut self) -> Result<(), Stop> {
        let _turn = ONE.acquire().await.map_err(|e| failed(e.to_string()))?;
        let job = self.job.clone();
        let dir = release_dir(&self.home, &job.app, &job.id);
        std::fs::create_dir_all(&dir).map_err(|e| failed(format!("no room for the release: {e}")))?;

        self.stage("fetch").await?;
        let (mirror, sha, subject) = fetch(&self.home, &job).await.map_err(failed)?;
        let (id, s2) = (job.id.clone(), sha.clone());
        write(&self.store, move |c| c.execute("UPDATE app_releases SET sha = ?2, subject = ?3 WHERE id = ?1", params![id, s2, subject])).await.map_err(failed)?;
        let env = [("AMUX_COMMIT", sha.clone())];

        self.stage("checks").await?;
        let room = self.room(&mirror, &sha, &dir.join("work-checks")).await.map_err(failed)?;
        self.command(&room, "checks", &job.checks, &env, RUN_LIMIT).await.map_err(failed)?;

        if job.kind == "port" {
            return self.port(&mirror, &sha, &env).await;
        }
        self.stage("build").await?;
        let room = self.room(&mirror, &sha, &dir.join("work-build")).await.map_err(failed)?;
        if !job.build.is_empty() {
            self.command(&room, "build", &job.build, &env, RUN_LIMIT).await.map_err(failed)?;
        }
        // Read from inside the sandbox: a link out of the checkout finds nothing.
        let built = dir.join("artifact.html");
        let ended = sandbox::run(&room, &["/bin/cat", "--", &job.artifact], &[], &built, HEALTH_LIMIT).await.map_err(failed)?;
        let size = std::fs::metadata(&built).map(|m| m.len()).unwrap_or(0);
        if ended != Ended::Exit(0) {
            discard(&built);
            return Err(failed(format!("the build left no readable {}", job.artifact)));
        }
        if size == 0 || size > MAX_ARTIFACT {
            return Err(failed(format!("{} is {size} bytes; an App's page is 1 byte to {MAX_ARTIFACT}", job.artifact)));
        }
        let bytes = std::fs::read(&built).map_err(|e| failed(e.to_string()))?;
        if !looks_like_html(&bytes) {
            return Err(failed(format!("{} is not an HTML page", job.artifact)));
        }

        self.stage("switch").await?;
        let page = page_file(&job.app);
        let old = std::fs::read(&page).map_err(|e| failed(format!("the App's page could not be read: {e}")))?;
        let (new_hash, old_hash) = (digest(&bytes), digest(&old));
        let page_dir = page.parent().map(Path::to_path_buf).unwrap_or_default();
        let snap = tokio::task::spawn_blocking(move || super::pages::take_snapshot(&page_dir, "before-release")).await;
        let snap = snap.map_err(|e| e.to_string()).and_then(|s| s);
        if let Err(e) = snap {
            return Err(failed(format!("the App could not be snapshotted, so it was not changed: {e}")));
        }
        std::fs::File::create(dir.join("previous.html"))
            .and_then(|mut f| { use std::io::Write; f.write_all(&old)?; f.sync_all() })
            .map_err(|e| failed(format!("the serving version could not be saved: {e}")))?;
        // Recorded before the page changes: this is what recovery reads.
        let (id, a, p) = (job.id.clone(), new_hash.clone(), old_hash.clone());
        write(&self.store, move |c| c.execute("UPDATE app_releases SET artifact_sha256 = ?2, previous_sha256 = ?3 WHERE id = ?1", params![id, a, p])).await.map_err(failed)?;
        if serving(&job.app).as_deref() != Some(old_hash.as_str()) {
            return Err(Stop { state: "edited", why: "the page was edited while this release was switching; it was left alone".into() });
        }
        replace(&page, &bytes).map_err(|e| failed(format!("the page could not be switched: {e}")))?;

        let healthy = self.healthy(&mirror, &sha, &dir, &new_hash, &env).await;
        let Err(why) = healthy else { return Ok(()) };
        match put_back(&self.home, &job.app, &job.id, &new_hash, &old_hash) {
            Ok(Restored::Yes) => Err(Stop { state: "rolled_back", why: format!("{why}; the last version is serving again") }),
            Ok(Restored::Edited) => Err(Stop { state: "edited", why: format!("{why}; the page was edited meanwhile and was left alone") }),
            Err(e) => {
                rollback_failed(&job.app, &job.id, &e);
                Err(failed(format!("{why}; ROLLBACK FAILED: {e}. The App's snapshots hold the last version")))
            }
        }
    }

    /// An App on a port: the new version is started and checked beside the one
    /// serving, then the App's link moves to it.
    async fn port(&mut self, mirror: &Path, sha: &str, env: &[(&str, String)]) -> Result<(), Stop> {
        let (job, home) = (self.job.clone(), self.home.clone());
        self.stage("build").await?;
        let room = self.room(mirror, sha, &app_run::room_dir(&home, &job.app, &job.id)).await.map_err(failed)?;
        if !job.build.is_empty() {
            self.command(&room, "build", &job.build, env, RUN_LIMIT).await.map_err(failed)?;
        }
        self.stage("start").await?;
        let log = room.root.with_extension("log");
        discard(&log);
        let port = app_run::start(&home, &job.app, &job.id, sha, &job.start, 0).await.map_err(failed)?;
        let id = job.id.clone();
        let mut up = write(&self.store, move |c| c.execute("UPDATE app_releases SET port = ?2 WHERE id = ?1", params![id, port])).await;
        if up.is_ok() {
            up = app_run::ready(&home, &job.id, port, &job.health).await;
        }
        if let Err(why) = up {
            app_run::stop(&home, &job.id).await;
            self.log.push_str(&format!("$ start: {}\n{}\n", job.start, tail(&log)));
            return Err(failed(why));
        }
        let end = self.switch_port(port).await;
        self.log.push_str(&format!("$ start: {}\n{}\n", job.start, tail(&log)));
        if end.is_err() {
            app_run::stop(&home, &job.id).await;
        }
        end
    }

    async fn switch_port(&mut self, port: u16) -> Result<(), Stop> {
        let (job, home) = (self.job.clone(), self.home.clone());
        self.stage("switch").await?;
        let old = app_run::link_port(&home, &job.app).ok_or_else(|| failed("the App's link is gone"))?;
        let id = job.id.clone();
        // Recorded before the link changes: this is what recovery reads.
        write(&self.store, move |c| c.execute("UPDATE app_releases SET previous_port = ?2 WHERE id = ?1", params![id, old])).await.map_err(failed)?;
        super::static_files::public_links::set_port(&home, &job.app, old, port).map_err(failed)?;
        let settled = match self.stage("health").await {
            Ok(()) => app_run::settled(&home, &job.app, port, &job.health).await,
            Err(s) => Err(s.why),
        };
        let Err(why) = settled else { return Ok(()) };
        match super::static_files::public_links::set_port(&home, &job.app, port, old) {
            Ok(()) => Err(Stop { state: "rolled_back", why: format!("{why}; the last version is serving again") }),
            Err(e) => {
                rollback_failed(&job.app, &job.id, &e);
                Err(Stop { state: "edited", why: format!("{why}; {e}") })
            }
        }
    }

    async fn healthy(&mut self, mirror: &Path, sha: &str, dir: &Path, want: &str, env: &[(&str, String)]) -> Result<(), String> {
        self.stage("health").await.map_err(|s| s.why)?;
        let served = std::fs::read(page_file(&self.job.app)).map_err(|e| format!("the page could not be read after the switch: {e}"))?;
        if digest(&served) != want {
            return Err("the App is not serving what was built".into());
        }
        if self.job.health.is_empty() {
            return Ok(());
        }
        // A room no command has run in: a link planted by the build cannot redirect this write.
        let room = self.room(mirror, sha, &dir.join("work-health")).await?;
        let copy = room.root.join("tmp").join("served.html");
        std::fs::write(&copy, &served).map_err(|e| e.to_string())?;
        let mut env = env.to_vec();
        env.push(("AMUX_APP_HTML", copy.to_string_lossy().into_owned()));
        let script = self.job.health.clone();
        self.command(&room, "health", &script, &env, HEALTH_LIMIT).await?;
        // The check can take a while; what it judged must still be what serves.
        match serving(&self.job.app).as_deref() == Some(want) {
            true => Ok(()),
            false => Err("the page changed during the health check".into()),
        }
    }
}

fn looks_like_html(b: &[u8]) -> bool {
    let Ok(t) = std::str::from_utf8(b) else { return false };
    let t = t.to_ascii_lowercase();
    ["<!doctype html", "<html", "<body"].iter().any(|k| t.contains(k))
}

fn tail(p: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(p)?;
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL as u64)))?;
        let mut buf = Vec::new();
        f.take(LOG_TAIL as u64).read_to_end(&mut buf)?;
        Ok(buf)
    };
    // An unread log is not an empty one, and the record says which.
    read().map_or_else(|e| format!("(what it printed could not be read: {e})"), |b| String::from_utf8_lossy(&b).into_owned())
}

pub enum Begin {
    Started(String),
    /// Another release of this App is running.
    Busy,
    NoLink,
}

/// Record a release of the App as it is linked now, and start it.
pub async fn begin(store: &SharedStore, home: &Path, app: &str, sha: &str, by: &str, request: &str) -> Result<Begin, String> {
    let id = ulid::Ulid::new().to_string();
    let (i, a, s, who, req) = (id.clone(), app.to_string(), sha.to_string(), by.to_string(), request.to_string());
    write(store, move |c| {
        c.execute("INSERT INTO app_releases (id, app, repo, branch, sha, checks, build, artifact, health, linked_by, kind, start, install, requested_by, request, created_at) \
            SELECT ?1, app, repo, branch, ?3, checks, build, artifact, health, linked_by, kind, start, install, ?4, ?5, ?6 FROM app_repos \
            WHERE app = ?2 AND NOT EXISTS (SELECT 1 FROM app_releases WHERE app = ?2 AND finished_at IS NULL)",
            params![i, a, s, who, req, now()])
    }).await?;
    // Read back: the insert adds nothing with no link, or while another release runs.
    let (i, a) = (id.clone(), app.to_string());
    let (job, linked) = store.read_async(move |c| {
        let job = c.query_row("SELECT id, app, repo, branch, sha, checks, build, artifact, health, linked_by, kind, start, install FROM app_releases WHERE id = ?1", [i], |r| {
            Ok(Job { id: r.get(0)?, app: r.get(1)?, repo: r.get(2)?, branch: r.get(3)?, sha: r.get(4)?, checks: r.get(5)?,
                build: r.get(6)?, artifact: r.get(7)?, health: r.get(8)?, linked_by: r.get(9)?, kind: r.get(10)?, start: r.get(11)?, install: r.get(12)? })
        }).optional()?;
        let linked = c.query_row("SELECT 1 FROM app_repos WHERE app = ?1", [a], |_| Ok(())).optional()?.is_some();
        Ok((job, linked))
    }).await.map_err(|e| format!("{e:#}"))?;
    let Some(job) = job else { return Ok(if linked { Begin::Busy } else { Begin::NoLink }) };
    super::attribution::note(store, "app_release", &id, "requested", by, (!request.is_empty()).then(|| request.to_string())).await;
    let (store, home) = (store.clone(), home.to_path_buf());
    crate::db::interactions::spawn(async move {
        // A panic inside the run leaves its row open; ending it here puts the last version back.
        let ran = tokio::spawn(super::attribution::carry(run(store.clone(), home.clone(), job))).await;
        if let Err(e) = ran {
            tracing::error!(target: "amux::apps", error = %e, measured = true, n_considered = 1, verdict = "app_release_panicked", "an App release stopped unexpectedly");
            recover(&store, &home).await;
        }
    });
    Ok(Begin::Started(id))
}

/// Run one release to its end. The row must exist and be active.
pub async fn run(store: SharedStore, home: PathBuf, job: Job) {
    let _mark = Running::new(&job.id);
    let mut r = Run { store: store.clone(), home: home.clone(), stages: vec![], log: String::new(), job: job.clone() };
    let end = r.steps().await;
    let (state, why) = match end {
        Ok(()) => ("live", String::new()),
        Err(s) => (s.state, s.why),
    };
    close(&mut r.stages, if state == "live" { "done" } else { "failed" });
    let stage = r.stages.last().and_then(|s| s["name"].as_str()).unwrap_or("queued").to_string();
    let (id, w, stages, log) = (job.id.clone(), why.clone(), Value::Array(r.stages).to_string(), r.log);
    let kept = write(&store, move |c| {
        c.execute("UPDATE app_releases SET state = ?2, error = ?3, stages = ?4, log = ?5, finished_at = ?6 WHERE id = ?1", params![id, state, w, stages, log, now()])
    }).await;
    tracing::warn!(target: "amux::apps", app = %job.app, release = %job.id, state, stage = %stage, reason = %why, recorded = kept.is_ok(), record_error = kept.as_ref().err().map(String::as_str).unwrap_or(""),
        measured = true, n_considered = 1, verdict = "app_release_finished", "an App release ended");
    let app = job.app.clone();
    let mut keep = store.read_async(move |c| Ok(app_run::versions(c, &app)?)).await.unwrap_or_default().into_iter().map(|v| v.id).collect::<Vec<_>>();
    if state == "live" {
        keep.push(job.id.clone());
    }
    tidy(&home, &job.app, &job.id, &keep);
}

/// Drop the checkouts, which can be large, and the oldest releases' files. A
/// version in `keep` runs from its own.
fn tidy(home: &Path, app: &str, id: &str, keep: &[String]) {
    let dir = release_dir(home, app, id);
    let kept = keep.iter().any(|k| k == id);
    for w in ["work-checks", "work-build", "work-health", "work-run"].into_iter().filter(|w| !(kept && *w == "work-run")) {
        discard(&dir.join(w));
        discard(&dir.join(format!("{w}.log")));
    }
    let mut all: Vec<PathBuf> = std::fs::read_dir(home.join("app-releases").join(app))
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    all.sort(); // ULIDs sort by time.
    let extra = all.len().saturating_sub(KEEP_RELEASES);
    for old in all.into_iter().take(extra).filter(|p| !p.file_name().is_some_and(|n| keep.iter().any(|k| n.to_string_lossy() == *k))) {
        discard(&old);
    }
}

/// End every release no process is running: one amux was in the middle of when
/// it stopped. Before the switch nothing changed. After it, the new version's
/// health is unknown, so the saved one goes back. Returns how many were
/// ended; None when the unfinished ones could not be read, which is not "none".
pub async fn recover(store: &SharedStore, home: &Path) -> Option<usize> {
    let rows = store.read_async(|c| {
        let mut q = c.prepare("SELECT id, app, artifact_sha256, previous_sha256, stages, kind, port, previous_port FROM app_releases WHERE finished_at IS NULL")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, u16>(6)?, r.get::<_, u16>(7)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }).await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(target: "amux::apps", error = %e, measured = false, verdict = "app_release_recovery_unread", "unfinished App releases could not be read");
            return None;
        }
    };
    let mut ended = 0;
    for (id, app, artifact, previous, stages, kind, port, previous_port) in rows {
        if is_running(&id) {
            continue;
        }
        let (state, why) = if kind == "port" {
            let moved = previous_port > 0 && port > 0 && app_run::link_port(home, &app) == Some(port);
            let back = if moved { super::static_files::public_links::set_port(home, &app, port, previous_port) } else { Ok(()) };
            app_run::stop(home, &id).await;
            match (moved, back) {
                (false, _) => ("interrupted", "amux stopped before the switch; the App was not changed".to_string()),
                (true, Ok(())) => ("rolled_back", "amux stopped before the health check answered; the last version is serving".into()),
                (true, Err(e)) => {
                    rollback_failed(&app, &id, &e);
                    ("failed", format!("amux stopped during the release; ROLLBACK FAILED: {e}"))
                }
            }
        } else if artifact.is_empty() {
            ("interrupted", "amux stopped before the switch; the App was not changed".to_string())
        } else {
            match put_back(home, &app, &id, &artifact, &previous) {
                Ok(Restored::Yes) => ("rolled_back", "amux stopped before the health check answered; the last version is serving".into()),
                Ok(Restored::Edited) => ("edited", "amux stopped during the release and the page was edited since; it was left alone".into()),
                Err(e) => {
                    rollback_failed(&app, &id, &e);
                    ("failed", format!("amux stopped during the release; ROLLBACK FAILED: {e}. The App's snapshots hold the last version"))
                }
            }
        };
        let mut s: Vec<Value> = serde_json::from_str(&stages).unwrap_or_default();
        if let Some(l) = s.last_mut() {
            l["state"] = json!("failed");
        }
        tracing::warn!(target: "amux::apps", app = %app, release = %id, state, reason = %why, measured = true, n_considered = 1,
            verdict = "app_release_recovered", "an App release cut off by a restart was ended");
        let (i, s) = (id.clone(), Value::Array(s).to_string());
        match write(store, move |c| c.execute("UPDATE app_releases SET state = ?2, error = ?3, stages = ?4, finished_at = ?5 WHERE id = ?1", params![i, state, why, s, now()])).await {
            Ok(()) => ended += 1,
            // The page is settled; the row stays open and the next start ends it.
            Err(e) => tracing::warn!(target: "amux::apps", app = %app, release = %id, error = %e, measured = true, n_considered = 1,
                verdict = "app_release_recovery_unrecorded", "an App release cut off by a restart was settled and could not be recorded"),
        }
        let a = app.clone();
        let keep = store.read_async(move |c| Ok(app_run::versions(c, &a)?)).await.unwrap_or_default().into_iter().map(|v| v.id).collect::<Vec<_>>();
        tidy(home, &app, &id, &keep);
    }
    Some(ended)
}

/// Put back the page the App's live release replaced. Refused when the page was
/// edited since, so nobody's edit is lost.
pub async fn roll_back(store: &SharedStore, home: &Path, app: &str, by: &str) -> Result<String, String> {
    let _turn = ONE.acquire().await.map_err(|e| e.to_string())?;
    let a = app.to_string();
    let live = store.read_async(move |c| {
        Ok(c.query_row("SELECT id, artifact_sha256, previous_sha256 FROM app_releases WHERE app = ?1 AND kind = 'page' AND state = 'live' ORDER BY id DESC LIMIT 1", [a],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).optional()?)
    }).await.map_err(|e| format!("{e:#}"))?;
    let Some((id, artifact, previous)) = live else { return Err("no release of this App is live".into()) };
    match put_back(home, app, &id, &artifact, &previous)? {
        Restored::Edited => return Err("the page was edited since its release; restore a version from the App's Versions instead".into()),
        Restored::Yes => {}
    }
    let (i, why) = (id.clone(), format!("rolled back by {by}"));
    write(store, move |c| c.execute("UPDATE app_releases SET state = 'rolled_back', error = ?2 WHERE id = ?1", params![i, why])).await?;
    tracing::warn!(target: "amux::apps", app, release = %id, by, measured = true, n_considered = 1, verdict = "app_release_rolled_back", "an App was moved back to its last version");
    Ok(id)
}

/// The hash the App's newest live release put in place.
pub fn live_hash(c: &Connection, app: &str) -> rusqlite::Result<Option<String>> {
    c.query_row("SELECT artifact_sha256 FROM app_releases WHERE app = ?1 AND state = 'live' ORDER BY id DESC LIMIT 1", [app], |r| r.get(0)).optional()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_is_https_or_a_path_and_carries_no_login() {
        assert_eq!(Remote::parse("https://github.com/acme/site.git").unwrap(), Remote::Github { owner: "acme".into(), name: "site".into() });
        assert_eq!(Remote::parse("https://git.example.com/a/b").unwrap(), Remote::Https("https://git.example.com/a/b".into()));
        assert_eq!(Remote::parse("/srv/a.git").unwrap(), Remote::Local("/srv/a.git".into()));
        for bad in ["https://x:tok@github.com/a/b", "ext::sh -c id", "git@github.com:a/b", "file:///etc", "--upload-pack=x", "https://github.com/a",
            "https://github.com/a/b/pull/3", "https://github.com/../b", "http://x/y", "https://h/a b", ""] {
            assert!(Remote::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_branch_or_file_name_cannot_be_an_option_or_leave_its_place() {
        assert!(valid_branch("main") && valid_branch("release/1.2"));
        for b in ["", "-x", "refs/pull/1/head", "a..b", "a b", "a:b", "+main", "x.lock", "a@{1}"] {
            assert!(!valid_branch(b), "{b}");
        }
        assert!(valid_artifact("dist/index.html"));
        for a in ["", "/etc/passwd", "../x", "a/../../x", "-n", "a//b"] {
            assert!(!valid_artifact(a), "{a}");
        }
        assert!(valid_sha("abcdef1") && !valid_sha("main") && !valid_sha("HEAD~1") && !valid_sha("abc"));
    }

    #[tokio::test]
    async fn the_github_token_is_for_one_repository_and_reads_only() {
        use axum::{extract::State, routing::{get, post}, Json, Router};
        type Seen = std::sync::Arc<Mutex<Vec<Value>>>;
        let seen: Seen = Default::default();
        let app = Router::new()
            .route("/repos/acme/site/installation", get(|| async { Json(json!({"id": 7})) }))
            .route("/app/installations/7/access_tokens", post(|State(s): State<Seen>, Json(b): Json<Value>| async move {
                s.lock().unwrap().push(b);
                Json(json!({"token": "tok-value"}))
            }))
            .with_state(seen.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let made = tokio::process::Command::new("openssl").args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"]).output().await.unwrap();
        assert!(made.status.success());
        let gh = GithubApp { id: "1".into(), pem: String::from_utf8(made.stdout).unwrap(), api };
        let t = gh.token("acme", "site", Access::Read).await.unwrap().unwrap();
        assert_eq!(t.0, "tok-value");
        assert!(!format!("{t:?}").contains("tok-value"));
        gh.token("acme", "site", Access::Write).await.unwrap().unwrap();
        assert_eq!(*seen.lock().unwrap(), ["read", "write"].map(|p| json!({"repositories": ["site"], "permissions": {"contents": p}})));
        assert!(gh.token("acme", "other", Access::Write).await.unwrap().is_none(), "a repository without the App gets no token");
    }
}
