//! `worker.deleted`: the hook point for owner-defined cleanup when a worker is
//! deleted (simulator-space for the owner, 2026-12-15).
//!
//! Deleting a worker unregisters it and reclaims only the worktree amux itself
//! cut (`CC_WORKTREE=1`). A folder the owner pointed the worker at (their own
//! worktree, an Xcode DerivedData cache keyed by that path) is theirs, and
//! what to do with it is their call, not a rule amux should hard-code.
//!
//! So amux ships the HOOK POINT, not the cleanup: every delete records one
//! `worker.deleted` event carrying what a script needs (the folder, the repo it
//! belongs to, the branch checked out there), and the owner attaches their own
//! action with the machinery that already exists:
//!
//! - **On delete:** a shell schedule with `trigger_on = "worker.deleted"`
//!   (api/schedule_trigger.rs). Its command runs with the event in
//!   `AMUX_EVENT` (JSON) and `AMUX_EVENT_TYPE`. Leave `trigger_sessions` empty
//!   for every worker, or set globs to scope it to some.
//! - **On a schedule:** a plain recurring shell schedule. Nothing new.
//!
//! The hook is ASYNCHRONOUS on purpose. The event is written to the ledger
//! (`session_events`) and the event dispatcher fires the schedule on its next
//! tick, so a slow or failing script can never hold up or undo a delete. The
//! scheduler's shell timeout, failure handling and run history apply as they do
//! to any shell schedule. The ledger row and the dispatcher's stored cursor
//! mean a server restart between the delete and the run still runs the hook.
//!
//! THE FACTS ARE CAPTURED BEFORE ANYTHING IS REMOVED ([`probe`]): after the
//! delete, the env file naming the folder is gone, and the folder itself may be
//! too (amux's own reclaim). `git_measured` says whether the git probe ran, so
//! an empty `repo` reads as "not a git folder" or "could not look", never both.
//!
//! The event is written AFTER the delete's cascade, which removes every
//! `session_events` row of that worker; written before it, the dispatcher
//! would never see it.

use serde_json::{json, Value};
use std::time::Duration;

use super::AppState;

/// The event type a hook listens to.
pub(crate) const EVENT: &str = "worker.deleted";

/// The fields every `worker.deleted` event carries, declared so a subscription
/// or a schedule trigger can filter on them before the first one fires.
pub(crate) const FIELDS: &[&str] = &[
    "worker",
    "key",
    "via",
    "deleted_at",
    "dir",
    "dir_exists",
    "toplevel",
    "repo",
    "branch",
    "linked_worktree",
    "git_measured",
    "git_why_unmeasured",
    "amux_worktree",
    "amux_worktree_reclaimed",
];

/// The git probe's budget per call. A delete waits on it, and a folder on a
/// hung network mount must not hold a delete for longer than this.
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// What git says about a worker's folder, read before the delete touches it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GitFacts {
    pub measured: bool,
    pub why_unmeasured: String,
    pub toplevel: String,
    pub repo: String,
    pub branch: String,
    pub linked_worktree: bool,
}

async fn git(dir: &str, args: &[&str]) -> Result<String, String> {
    let mut full = vec!["-C", dir];
    full.extend_from_slice(args);
    match super::session_verbs::run_cmd("git", &full, GIT_TIMEOUT).await {
        None => Err("git did not run or timed out".into()),
        Some(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Some(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
    }
}

/// The repository a git dir belongs to: the folder holding `.git`, or the
/// bare repository itself.
fn repo_of(common_dir: &str) -> String {
    let p = std::path::Path::new(common_dir.trim_end_matches('/'));
    if p.file_name().is_some_and(|n| n == ".git") {
        p.parent().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        p.to_string_lossy().into_owned()
    }
}

/// Read the folder's repo, branch and worktree-ness. Never fails: a folder
/// that is missing, not a repo, or that git could not read is a probe that
/// did not measure, and says why.
pub(crate) async fn probe(dir: &str) -> GitFacts {
    let unmeasured = |why: String| GitFacts { why_unmeasured: why, ..Default::default() };
    if dir.is_empty() {
        return unmeasured("the worker names no folder".into());
    }
    if !std::path::Path::new(dir).is_dir() {
        return unmeasured(format!("{dir} is not a folder"));
    }
    let out = match git(dir, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir", "--show-toplevel"]).await {
        Ok(o) => o,
        Err(e) => return unmeasured(format!("not a git work tree: {e}")),
    };
    let lines: Vec<&str> = out.lines().map(str::trim).collect();
    let [git_dir, common_dir, toplevel] = lines[..] else {
        return unmeasured(format!("git rev-parse answered {} line(s), not 3", lines.len()));
    };
    // `symbolic-ref -q` exits 1 on a detached HEAD: that is a measured empty
    // branch, not a failed probe.
    let branch = git(dir, &["symbolic-ref", "-q", "--short", "HEAD"]).await.unwrap_or_default();
    GitFacts {
        measured: true,
        why_unmeasured: String::new(),
        toplevel: toplevel.to_string(),
        repo: repo_of(common_dir),
        branch: branch.trim().to_string(),
        linked_worktree: git_dir != common_dir,
    }
}

/// What amux's own worktree reclaim did during this delete.
#[derive(Debug, Clone, Default)]
pub(crate) struct AmuxReclaim {
    /// The worktree amux cut for this worker (`CC_WORKTREE=1`), or empty.
    pub path: String,
    /// `None` when amux had no worktree to reclaim or could not resolve it.
    pub reclaimed: Option<bool>,
}

/// The event's data. `dir_exists` is read now, after amux's own reclaim, so a
/// hook can tell a folder that is still there from one amux already removed.
pub(crate) fn event_data(worker: &str, via: &str, deleted_at: &str, dir: &str, git: &GitFacts, amux: &AmuxReclaim) -> Value {
    json!({
        "worker": worker,
        // Unique per delete. A schedule trigger dedupes on `{{type}}|{{key}}`
        // inside its cooldown, so a key shared by two deletes would run the
        // hook for only the first of them.
        "key": format!("{worker}@{deleted_at}"),
        "via": via,
        "deleted_at": deleted_at,
        "dir": dir,
        "dir_exists": !dir.is_empty() && std::path::Path::new(dir).exists(),
        "toplevel": git.toplevel,
        "repo": git.repo,
        "branch": git.branch,
        "linked_worktree": git.linked_worktree,
        "git_measured": git.measured,
        "git_why_unmeasured": git.why_unmeasured,
        "amux_worktree": amux.path,
        "amux_worktree_reclaimed": amux.reclaimed,
    })
}

/// Record the event. Called after the delete's DB cascade.
pub(crate) async fn emit(state: &AppState, worker: &str, data: Value) {
    let idem = format!("{EVENT}:{}", data["key"].as_str().unwrap_or(worker));
    crate::api::session_verbs::emit_event_store(&state.store, worker, EVENT, Some(data.clone()), Some(idem), "amux").await;
    tracing::info!(
        session = worker, verdict = "worker_deleted_event_emitted", measured = true, n_considered = 1,
        via = data["via"].as_str().unwrap_or(""), dir = data["dir"].as_str().unwrap_or(""),
        repo = data["repo"].as_str().unwrap_or(""), git_measured = data["git_measured"].as_bool().unwrap_or(false),
        "recorded worker.deleted; a schedule with trigger_on=worker.deleted runs the owner's cleanup"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &std::path::Path, args: &[&str]) {
        let ok = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(ok.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&ok.stderr));
    }

    fn repo_with_commit(dir: &std::path::Path) {
        sh(dir, &["init", "-q", "-b", "main"]);
        sh(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"]);
    }

    #[tokio::test]
    async fn a_linked_worktree_names_its_repo_and_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        repo_with_commit(&repo);
        let wt = tmp.path().join("wt");
        sh(&repo, &["worktree", "add", "-q", "-b", "feature/x", wt.to_str().unwrap()]);
        let f = probe(wt.to_str().unwrap()).await;
        assert!(f.measured, "{}", f.why_unmeasured);
        assert!(f.linked_worktree);
        assert_eq!(f.branch, "feature/x");
        let canon = |p: &str| std::fs::canonicalize(p).unwrap();
        assert_eq!(canon(&f.repo), canon(repo.to_str().unwrap()));
        assert_eq!(canon(&f.toplevel), canon(wt.to_str().unwrap()));
    }

    #[tokio::test]
    async fn a_main_checkout_is_not_a_linked_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        repo_with_commit(tmp.path());
        let f = probe(tmp.path().to_str().unwrap()).await;
        assert!(f.measured);
        assert!(!f.linked_worktree);
        assert_eq!(f.branch, "main");
        assert_eq!(std::fs::canonicalize(&f.repo).unwrap(), std::fs::canonicalize(tmp.path()).unwrap());
    }

    #[tokio::test]
    async fn a_detached_head_is_measured_with_no_branch() {
        let tmp = tempfile::tempdir().unwrap();
        repo_with_commit(tmp.path());
        sh(tmp.path(), &["checkout", "-q", "--detach"]);
        let f = probe(tmp.path().to_str().unwrap()).await;
        assert!(f.measured, "a detached HEAD is still a measured folder");
        assert_eq!(f.branch, "");
    }

    #[tokio::test]
    async fn an_unreadable_folder_says_why_instead_of_reading_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = probe(tmp.path().to_str().unwrap()).await;
        assert!(!plain.measured);
        assert!(plain.why_unmeasured.contains("not a git work tree"), "{}", plain.why_unmeasured);
        let gone = probe(tmp.path().join("nope").to_str().unwrap()).await;
        assert!(!gone.measured);
        assert!(gone.why_unmeasured.contains("not a folder"));
        assert!(!probe("").await.measured);
    }

    #[test]
    fn the_key_is_unique_per_delete_and_every_declared_field_is_present() {
        let g = GitFacts::default();
        let a = event_data("w", "dashboard", "2026-12-15T00:00:00Z", "/nope", &g, &AmuxReclaim::default());
        let b = event_data("w", "dashboard", "2026-12-15T00:00:01Z", "/nope", &g, &AmuxReclaim::default());
        assert_ne!(a["key"], b["key"], "two deletes of one name must not dedupe into one hook run");
        for f in FIELDS {
            assert!(a.get(*f).is_some(), "declared field {f} missing from the event");
        }
        assert_eq!(a.as_object().unwrap().len(), FIELDS.len(), "an event field nobody declared");
        assert_eq!(a["dir_exists"], json!(false));
        assert_eq!(a["amux_worktree_reclaimed"], Value::Null);
    }

    #[test]
    fn repo_of_a_bare_repository_is_itself() {
        assert_eq!(repo_of("/r/.git"), "/r");
        assert_eq!(repo_of("/r/.git/"), "/r");
        assert_eq!(repo_of("/srv/r.git"), "/srv/r.git");
    }
}
