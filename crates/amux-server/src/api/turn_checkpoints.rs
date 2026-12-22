//! Per-turn checkpoints of a worker's checkout, and an owner-only restore.
//!
//! At each turn boundary (the Stop hook's idle report or a native `Stop`
//! event, both of which reach `turn_end::on_turn_end`) amux records the
//! worker's working tree as a commit under
//! `refs/amux/checkpoints/<worker>/<n>`. The commit is built from a
//! TEMPORARY index seeded from a copy of the real one, then `write-tree` and
//! `commit-tree`, so the worker's own index, HEAD and branch are never
//! touched. Untracked files are included; ignored files are not.
//!
//! | Rule | Why |
//! |---|---|
//! | `AMUX_TURN_CHECKPOINTS=1` turns it on (worker, group or global; default off) | every turn of every lane runs a `git add -A` against a copy of its index, which costs a stat walk of the whole checkout; on a shared monorepo with dozens of lanes that is the owner's call |
//! | a tree equal to HEAD's, or to the last checkpoint's, is skipped | "skip clean trees": nothing new to restore |
//! | `AMUX_TURN_CHECKPOINT_KEEP` (default 20) per worker | older refs are deleted; git's own gc then collects their objects |
//! | restore is the owner's | a worker gets 403 `checkpoint_restore_owner_only`, as a worker stop does |
//! | restore first checkpoints the current state | so a restore is undone by restoring that checkpoint |
//!
//! RECOVERY (docs/harness-recovery.md). A checkpoint has three side effects in
//! order: a temporary index file, loose objects (tree, commit), and the ref.
//! The ref is written by `git update-ref <ref> <sha> ""`, which creates
//! `<ref>.lock`, writes it and renames it into place, and refuses if the ref
//! already exists. So a kill at any point leaves either no ref or a complete
//! one, never a half-written ref. What a kill CAN leave is a stale temporary
//! index (and its `.lock`) and a stale `<ref>.lock`, which would block the next
//! checkpoint that picks the same number. Both are removed at the start of
//! every checkpoint for that worker and counted (`checkpoint_recovered_*`).
//! Unreferenced objects from a killed run are left to `git gc`.

use axum::{
    extract::{Path as AxPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

pub const ENABLE_KEY: &str = "AMUX_TURN_CHECKPOINTS";
pub const KEEP_KEY: &str = "AMUX_TURN_CHECKPOINT_KEEP";
pub const KEEP_DEFAULT: usize = 20;
const REF_ROOT: &str = "refs/amux/checkpoints";

fn truthy(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes")
}

/// Whether `lane` takes checkpoints: the process env wins, then the most
/// specific scope layer. Off by default.
pub fn enabled(lane: &str) -> bool {
    if let Some(v) = crate::environment::process(ENABLE_KEY).filter(|v| !v.trim().is_empty()) {
        return truthy(&v);
    }
    super::session_verbs::scoped_setting_in(&super::session_verbs::home(), lane, ENABLE_KEY)
        .is_some_and(|v| truthy(&v))
}

pub fn keep(lane: &str) -> usize {
    crate::environment::process(KEEP_KEY)
        .or_else(|| super::session_verbs::scoped_setting_in(&super::session_verbs::home(), lane, KEEP_KEY))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(KEEP_DEFAULT)
}

/// A worker name usable as one ref path component.
pub fn valid_worker(w: &str) -> bool {
    !w.is_empty()
        && w.len() <= 120
        && !w.starts_with('.')
        && !w.ends_with(".lock")
        && !w.contains("..")
        && w.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

// ── git plumbing ────────────────────────────────────────────────────────────

fn git(root: &Path, index: Option<&Path>, args: &[&str]) -> anyhow::Result<String> {
    let mut c = Command::new("git");
    c.arg("-C").arg(root).args(args).stdin(Stdio::null());
    // A checkpoint is amux's commit, not the worker's or the owner's: no
    // identity lookups that could fail, and no hooks (commit-tree runs none).
    c.env("GIT_AUTHOR_NAME", "amux checkpoint")
        .env("GIT_AUTHOR_EMAIL", "checkpoint@amux.invalid")
        .env("GIT_COMMITTER_NAME", "amux checkpoint")
        .env("GIT_COMMITTER_EMAIL", "checkpoint@amux.invalid")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    match index {
        Some(i) => c.env("GIT_INDEX_FILE", i),
        None => c.env_remove("GIT_INDEX_FILE"),
    };
    let out = c.output()?;
    if !out.status.success() {
        anyhow::bail!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string())
}

fn git_stdin(root: &Path, index: &Path, args: &[&str], input: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut s) = child.stdin.take() {
        s.write_all(input)?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        anyhow::bail!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// The top of the repository that holds `dir`, or None when it is not one.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    git(dir, None, &["rev-parse", "--show-toplevel"]).ok().filter(|s| !s.is_empty()).map(PathBuf::from)
}

fn abs_git_path(root: &Path, what: &str) -> anyhow::Result<PathBuf> {
    let p = PathBuf::from(git(root, None, &["rev-parse", "--git-path", what])?);
    Ok(if p.is_absolute() { p } else { root.join(p) })
}

fn common_dir(root: &Path) -> anyhow::Result<PathBuf> {
    let p = PathBuf::from(git(root, None, &["rev-parse", "--git-common-dir"])?);
    Ok(if p.is_absolute() { p } else { root.join(p) })
}

/// One lock per repository, so two lanes sharing a checkout never race each
/// other's numbering or a restore.
fn repo_lock(root: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut m = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    m.entry(root.to_path_buf()).or_default().clone()
}

fn scratch_index(home: &Path, worker: &str, what: &str) -> PathBuf {
    home.join("checkpoints").join(format!("{worker}.{what}.index"))
}

// ── listing ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    pub n: u64,
    pub sha: String,
    pub tree: String,
    pub at: i64,
    pub label: String,
}

pub fn list(root: &Path, worker: &str) -> anyhow::Result<Vec<Checkpoint>> {
    let out = git(root, None, &[
        "for-each-ref",
        "--format=%(refname)%09%(objectname)%09%(tree)%09%(committerdate:unix)%09%(contents:subject)",
        &format!("{REF_ROOT}/{worker}/"),
    ])?;
    let mut v: Vec<Checkpoint> = out
        .lines()
        .filter_map(|l| {
            let mut f = l.splitn(5, '\t');
            let name = f.next()?;
            let n = name.rsplit('/').next()?.parse::<u64>().ok()?;
            Some(Checkpoint {
                n,
                sha: f.next()?.to_string(),
                tree: f.next()?.to_string(),
                at: f.next()?.parse().unwrap_or(0),
                label: f.next().unwrap_or("").to_string(),
            })
        })
        .collect();
    v.sort_by_key(|c| c.n);
    Ok(v)
}

// ── taking one ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum Taken {
    Recorded(Checkpoint),
    SkippedClean,
    SkippedUnchanged,
}

/// Remove what a killed checkpoint can leave behind. Returns how many.
fn recover(root: &Path, home: &Path, worker: &str) -> usize {
    let mut n = 0;
    for what in ["turn", "restore"] {
        let idx = scratch_index(home, worker, what);
        for p in [idx.clone(), PathBuf::from(format!("{}.lock", idx.display()))] {
            if p.exists() && std::fs::remove_file(&p).is_ok() {
                n += 1;
            }
        }
    }
    if let Ok(cd) = common_dir(root) {
        if let Ok(rd) = std::fs::read_dir(cd.join(REF_ROOT).join(worker)) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("lock") && std::fs::remove_file(&p).is_ok() {
                    n += 1;
                }
            }
        }
    }
    if n > 0 {
        counters::bump("recovered_leftovers");
        tracing::warn!(session = worker, removed = n, verdict = "checkpoint_recovered_leftovers", measured = true,
            n_considered = n, "a previous checkpoint was interrupted; its scratch index or ref lock was removed");
    }
    n
}

/// Record the working tree of `root` for `worker`. `force` records even a
/// clean or unchanged tree (the undo point a restore takes first).
pub fn take(root: &Path, home: &Path, worker: &str, label: &str, force: bool, keep: usize) -> anyhow::Result<Taken> {
    anyhow::ensure!(valid_worker(worker), "worker name {worker:?} cannot name a ref");
    recover(root, home, worker);
    let idx = scratch_index(home, worker, "turn");
    if let Some(d) = idx.parent() {
        std::fs::create_dir_all(d)?;
    }
    // Seed from the real index so `add -A` only rehashes what changed.
    let real = abs_git_path(root, "index")?;
    if real.exists() {
        std::fs::copy(&real, &idx)?;
    }
    let res = (|| -> anyhow::Result<Taken> {
        git(root, Some(&idx), &["add", "-A", "--", "."])?;
        let tree = git(root, Some(&idx), &["write-tree"])?;
        let head = git(root, None, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]).ok().filter(|s| !s.is_empty());
        let existing = list(root, worker)?;
        if !force {
            if let Some(h) = &head {
                if git(root, None, &["rev-parse", &format!("{h}^{{tree}}")])? == tree {
                    return Ok(Taken::SkippedClean);
                }
            }
            if existing.last().is_some_and(|c| c.tree == tree) {
                return Ok(Taken::SkippedUnchanged);
            }
        }
        let n = existing.last().map(|c| c.n + 1).unwrap_or(1);
        let msg = format!("{label}\n\namux-checkpoint-worker: {worker}\namux-checkpoint-turn: {n}\n");
        let mut args = vec!["commit-tree", tree.as_str(), "-m", msg.as_str()];
        if let Some(h) = &head {
            args.push("-p");
            args.push(h.as_str());
        }
        let sha = git(root, None, &args)?;
        let r = format!("{REF_ROOT}/{worker}/{n}");
        // "" as the old value: create only. Atomic (lock + rename) in git.
        git(root, None, &["update-ref", "-m", "amux checkpoint", &r, &sha, ""])?;
        let mut all = existing;
        let at = git(root, None, &["show", "-s", "--format=%ct", &sha])?.parse().unwrap_or(0);
        let cp = Checkpoint { n, sha, tree, at, label: label.to_string() };
        all.push(cp.clone());
        if all.len() > keep {
            for old in &all[..all.len() - keep] {
                if let Err(e) = git(root, None, &["update-ref", "-d", &format!("{REF_ROOT}/{worker}/{}", old.n), &old.sha]) {
                    counters::bump("prune_failed");
                    tracing::warn!(session = worker, turn = old.n, error = %e, verdict = "checkpoint_prune_failed",
                        measured = true, n_considered = 1, "an old turn checkpoint could not be deleted; it is kept");
                }
            }
        }
        Ok(Taken::Recorded(cp))
    })();
    drop_scratch(&idx, worker);
    res
}

/// Remove a scratch index. A leftover is harmless (the next checkpoint
/// removes it first) but is counted, so a disk that refuses deletes shows.
fn drop_scratch(idx: &Path, worker: &str) {
    match std::fs::remove_file(idx) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            counters::bump("scratch_left");
            tracing::warn!(session = worker, error = %e, verdict = "checkpoint_scratch_left", measured = true,
                n_considered = 1, "a checkpoint scratch index was not removed; the next checkpoint removes it");
        }
    }
}

/// The turn-boundary consumer. Never fails the caller; every outcome is a
/// verdict line and a counter.
pub async fn on_turn_end(name: String) {
    if !enabled(&name) {
        return;
    }
    if super::session_verbs::session_is_isolated(&name) {
        // An isolated worker gets no harness automation of its own checkout.
        counters::bump("skipped_isolated");
        tracing::info!(session = %name, verdict = "checkpoint_skipped_isolated", measured = true, n_considered = 1,
            "turn checkpoint: isolated worker, not taken");
        return;
    }
    let dir = super::session_verbs::expanduser(&super::session_verbs::session_work_dir(&name));
    let home = super::session_verbs::home();
    let keep_n = keep(&name);
    let t0 = std::time::Instant::now();
    let w = name.clone();
    let out = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Taken>> {
        let Some(root) = repo_root(&dir) else { return Ok(None) };
        let lock = repo_lock(&root);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        take(&root, &home, &w, "turn", false, keep_n).map(Some)
    })
    .await;
    let ms = t0.elapsed().as_millis() as u64;
    let (verdict, detail) = match out {
        Ok(Ok(Some(Taken::Recorded(c)))) => ("recorded", format!("turn {} {}", c.n, &c.sha[..c.sha.len().min(12)])),
        Ok(Ok(Some(Taken::SkippedClean))) => ("skipped_clean", String::new()),
        Ok(Ok(Some(Taken::SkippedUnchanged))) => ("skipped_unchanged", String::new()),
        Ok(Ok(None)) => ("skipped_not_git", String::new()),
        Ok(Err(e)) => ("failed", e.to_string()),
        Err(e) => ("failed", e.to_string()),
    };
    counters::bump(verdict);
    if verdict == "failed" {
        tracing::warn!(session = %name, verdict = "checkpoint_failed", %detail, ms, measured = true, n_considered = 1,
            "turn checkpoint failed");
    } else {
        tracing::info!(session = %name, verdict = %format!("checkpoint_{verdict}"), %detail, ms, measured = true,
            n_considered = 1, "turn checkpoint");
    }
}

// ── restoring one ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Restored {
    pub n: u64,
    pub undo: Checkpoint,
    pub written: usize,
    pub deleted: usize,
}

/// Put the working tree back to checkpoint `n`. Takes an undo checkpoint of
/// the current state first. The index and HEAD are not touched, so the
/// restored files show as changes against HEAD, exactly as the worker left
/// them at that turn. Ignored files are neither saved nor touched.
pub fn restore(root: &Path, home: &Path, worker: &str, n: u64, keep: usize) -> anyhow::Result<Restored> {
    let all = list(root, worker)?;
    let target = all.iter().find(|c| c.n == n).cloned().ok_or_else(|| anyhow::anyhow!("no checkpoint {n} for {worker}"))?;
    // keep+1 so taking the undo point never prunes the target itself.
    let undo = match take(root, home, worker, &format!("before restoring turn {n}"), true, keep.max(all.len() + 1))? {
        Taken::Recorded(c) => c,
        _ => anyhow::bail!("the undo checkpoint was not recorded"),
    };
    let diff = git(root, None, &["diff-tree", "-r", "-z", "--no-renames", "--name-status", &undo.tree, &target.tree])?;
    let mut write: Vec<String> = Vec::new();
    let mut delete: Vec<String> = Vec::new();
    let mut it = diff.split('\0').filter(|s| !s.is_empty());
    while let (Some(st), Some(path)) = (it.next(), it.next()) {
        if st.starts_with('D') {
            delete.push(path.to_string());
        } else {
            write.push(path.to_string());
        }
    }
    let idx = scratch_index(home, worker, "restore");
    let res = (|| -> anyhow::Result<()> {
        git(root, Some(&idx), &["read-tree", &target.tree])?;
        if !write.is_empty() {
            let mut input = Vec::new();
            for p in &write {
                input.extend_from_slice(p.as_bytes());
                input.push(0);
            }
            git_stdin(root, &idx, &["checkout-index", "-f", "-z", "--stdin"], &input)?;
        }
        for p in &delete {
            let abs = root.join(p);
            if abs.is_file() || abs.is_symlink() {
                std::fs::remove_file(&abs)?;
            }
        }
        Ok(())
    })();
    drop_scratch(&idx, worker);
    res?;
    Ok(Restored { n, undo, written: write.len(), deleted: delete.len() })
}

// ── HTTP ────────────────────────────────────────────────────────────────────

fn worker_root(name: &str) -> Result<PathBuf, Value> {
    let home = super::session_verbs::home();
    if !valid_worker(name) || !home.join("sessions").join(format!("{name}.env")).exists() {
        return Err(json!({"error": format!("no worker named {name}")}));
    }
    let dir = super::session_verbs::expanduser(&super::session_verbs::session_work_dir(name));
    repo_root(&dir).ok_or_else(|| json!({"error": format!("{name}'s folder is not a git checkout"), "code": "checkpoint_not_git"}))
}

/// `GET /api/workers/{name}/checkpoints`: the owner or the worker itself.
pub async fn list_handler(State(_s): State<super::AppState>, AxPath(name): AxPath<String>, headers: HeaderMap) -> Response {
    let home = super::session_verbs::home();
    let me = super::capabilities::acting_worker(&home, &headers);
    if me.is_some() && me.as_deref() != Some(name.as_str()) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "a worker may list only its own checkpoints", "code": "checkpoint_list_refused"})))
            .into_response();
    }
    let on = enabled(&name);
    let keep_n = keep(&name);
    let root = match worker_root(&name) {
        Ok(r) => r,
        Err(v) => return (StatusCode::NOT_FOUND, Json(v)).into_response(),
    };
    let r2 = root.clone();
    let n2 = name.clone();
    let h2 = home.clone();
    let items = tokio::task::spawn_blocking(move || -> anyhow::Result<(Vec<Value>, Vec<String>)> {
        let all = list(&r2, &n2)?;
        let mut out = Vec::new();
        let mut prev: Option<&Checkpoint> = None;
        for c in &all {
            // Files changed since the previous checkpoint (or its parent).
            let base = prev.map(|p| p.tree.clone()).unwrap_or_else(|| format!("{}^", c.sha));
            let files = git(&r2, None, &["diff-tree", "-r", "--name-only", "--no-renames", &base, &c.tree])
                .map(|s| s.lines().filter(|l| !l.is_empty()).count() as i64)
                .unwrap_or(-1);
            out.push(json!({"n": c.n, "sha": c.sha, "at": c.at, "label": c.label, "files_changed": files}));
            prev = Some(c);
        }
        out.reverse();
        // Other workers sharing this checkout: a restore rewrites their files too.
        let shared: Vec<String> = super::capabilities::worker_folders(&h2)
            .into_iter()
            .filter(|(w, d)| w != &n2 && d.strip_prefix(&r2).is_ok_and(|rel| !rel.starts_with(".worktrees")))
            .map(|(w, _)| w)
            .collect();
        Ok((out, shared))
    })
    .await;
    match items {
        Ok(Ok((items, shared))) => {
            Json(json!({
                "worker": name, "enabled": on, "key": ENABLE_KEY, "keep": keep_n,
                "repo": root, "shared_with": shared,
                "n_considered": items.len(), "measured": true, "items": items,
            }))
            .into_response()
        }
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string(), "measured": false}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string(), "measured": false}))).into_response(),
    }
}

/// `POST /api/workers/{name}/checkpoints/{n}/restore`: a person only.
pub async fn restore_handler(
    State(_s): State<super::AppState>,
    AxPath((name, n)): AxPath<(String, u64)>,
    headers: HeaderMap,
) -> Response {
    let home = super::session_verbs::home();
    let caller = super::session_verbs::hdr_worker(&headers);
    let acting = super::capabilities::acting_worker(&home, &headers);
    // A person: the owner or a member. An automated policy is not one.
    let person = !matches!(
        super::human_proof::check(&headers, "checkpoint_restore"),
        super::human_proof::Verdict::Proven(super::human_proof::Proven::Policy(_)) | super::human_proof::Verdict::Refused
    );
    if !caller.is_empty() || acting.is_some() || !person {
        let who = acting.unwrap_or_else(|| if caller.is_empty() { "an unproven caller".into() } else { caller });
        counters::bump("restore_refused");
        tracing::warn!(session = %name, origin = %who, verdict = "checkpoint_restore_refused", measured = true, n_considered = 1,
            "a checkpoint restore was refused: only the owner restores files");
        return (StatusCode::FORBIDDEN, Json(json!({
            "ok": false, "code": "checkpoint_restore_owner_only",
            "error": format!("{who} may not restore {name}'s files: only the owner restores a checkpoint"),
        })))
        .into_response();
    }
    let root = match worker_root(&name) {
        Ok(r) => r,
        Err(v) => return (StatusCode::NOT_FOUND, Json(v)).into_response(),
    };
    let keep_n = keep(&name);
    let w = name.clone();
    let res = tokio::task::spawn_blocking(move || {
        let lock = repo_lock(&root);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        restore(&root, &home, &w, n, keep_n)
    })
    .await;
    match res {
        Ok(Ok(r)) => {
            counters::bump("restored");
            tracing::info!(session = %name, turn = n, undo = r.undo.n, written = r.written, deleted = r.deleted,
                verdict = "checkpoint_restored", measured = true, n_considered = r.written + r.deleted,
                "the owner restored a turn checkpoint");
            Json(json!({"ok": true, "restored": n, "undo": r.undo.n, "written": r.written, "deleted": r.deleted})).into_response()
        }
        Ok(Err(e)) => {
            counters::bump("restore_failed");
            tracing::warn!(session = %name, turn = n, error = %e, verdict = "checkpoint_restore_failed", measured = true,
                n_considered = 1, "a checkpoint restore failed");
            (StatusCode::CONFLICT, Json(json!({"ok": false, "error": e.to_string()}))).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": e.to_string()}))).into_response(),
    }
}

/// Served in `GET /api/contract/counters` as `turn_checkpoints`.
pub fn report() -> Value {
    let c = counters::snapshot();
    json!({"measured": true, "n_considered": c.values().sum::<u64>(), "counts": c})
}

pub mod counters {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    static C: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
    pub fn bump(key: &str) {
        if let Ok(mut c) = C.lock() {
            *c.entry(key.to_string()).or_default() += 1;
        }
    }
    pub fn snapshot() -> BTreeMap<String, u64> {
        C.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        git(dir, None, args).unwrap()
    }

    fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        let home = t.path().join("amux");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        sh(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.log\n").unwrap();
        sh(&root, &["add", "-A"]);
        sh(&root, &["commit", "-q", "--no-verify", "-m", "base"]);
        (t, root, home)
    }

    fn index_bytes(root: &Path) -> Vec<u8> {
        std::fs::read(root.join(".git/index")).unwrap()
    }

    #[test]
    fn a_dirty_turn_is_recorded_without_touching_the_index_or_head_and_a_clean_one_is_skipped() {
        let (_t, root, home) = repo();
        assert_eq!(take(&root, &home, "w1", "turn", false, 20).unwrap(), Taken::SkippedClean);
        let head = sh(&root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("a.txt"), "two\n").unwrap();
        std::fs::write(root.join("new.txt"), "untracked\n").unwrap();
        let before = index_bytes(&root);
        let Taken::Recorded(c) = take(&root, &home, "w1", "turn", false, 20).unwrap() else { panic!() };
        assert_eq!(c.n, 1);
        assert_eq!(index_bytes(&root), before, "the worker's index is untouched");
        assert_eq!(sh(&root, &["rev-parse", "HEAD"]), head, "HEAD is untouched");
        assert_eq!(sh(&root, &["show", &format!("{}:new.txt", c.sha)]), "untracked");
        assert_eq!(sh(&root, &["status", "--porcelain"]).lines().count(), 2, "the worker still sees its own changes");
        // Same tree again: nothing new.
        assert_eq!(take(&root, &home, "w1", "turn", false, 20).unwrap(), Taken::SkippedUnchanged);
        assert!(!scratch_index(&home, "w1", "turn").exists(), "the scratch index is removed");
    }

    #[test]
    fn retention_keeps_the_newest_n() {
        let (_t, root, home) = repo();
        for i in 0..5 {
            std::fs::write(root.join("a.txt"), format!("v{i}\n")).unwrap();
            take(&root, &home, "w1", "turn", false, 3).unwrap();
        }
        let ns: Vec<u64> = list(&root, "w1").unwrap().iter().map(|c| c.n).collect();
        assert_eq!(ns, vec![3, 4, 5]);
        assert!(list(&root, "w2").unwrap().is_empty(), "per worker");
    }

    #[test]
    fn restore_puts_files_back_removes_later_ones_and_can_be_undone() {
        let (_t, root, home) = repo();
        std::fs::write(root.join("a.txt"), "turn1\n").unwrap();
        std::fs::write(root.join("ignored.log"), "keep me\n").unwrap();
        let Taken::Recorded(t1) = take(&root, &home, "w1", "turn", false, 20).unwrap() else { panic!() };
        std::fs::write(root.join("a.txt"), "turn2\n").unwrap();
        std::fs::write(root.join("later.txt"), "x\n").unwrap();
        take(&root, &home, "w1", "turn", false, 20).unwrap();
        let idx = index_bytes(&root);
        let r = restore(&root, &home, "w1", t1.n, 20).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "turn1\n");
        assert!(!root.join("later.txt").exists());
        assert_eq!(std::fs::read_to_string(root.join("ignored.log")).unwrap(), "keep me\n", "ignored files are not touched");
        assert_eq!(index_bytes(&root), idx, "restore leaves the index alone");
        assert_eq!((r.written, r.deleted), (1, 1));
        // Undo: restore the point the restore took first.
        restore(&root, &home, "w1", r.undo.n, 20).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "turn2\n");
        assert!(root.join("later.txt").exists());
    }

    /// What a SIGKILL at each step leaves on disk: a scratch index and its
    /// lock (killed in `add`), an unreferenced commit (killed between
    /// commit-tree and update-ref), and a ref lock (killed inside update-ref).
    /// None of them may become a ref, and none may block the next checkpoint.
    #[test]
    fn leftovers_of_a_killed_checkpoint_never_show_as_a_ref_and_do_not_block_the_next() {
        let (_t, root, home) = repo();
        std::fs::write(root.join("a.txt"), "dirty\n").unwrap();
        let idx = scratch_index(&home, "w1", "turn");
        std::fs::create_dir_all(idx.parent().unwrap()).unwrap();
        std::fs::write(&idx, b"garbage").unwrap();
        std::fs::write(format!("{}.lock", idx.display()), b"").unwrap();
        let tree = sh(&root, &["write-tree"]);
        sh(&root, &["commit-tree", &tree, "-m", "orphan"]);
        let refdir = root.join(".git").join(REF_ROOT).join("w1");
        std::fs::create_dir_all(&refdir).unwrap();
        std::fs::write(refdir.join("1.lock"), b"0000").unwrap();
        assert!(list(&root, "w1").unwrap().is_empty(), "a lock is not a ref");
        let Taken::Recorded(c) = take(&root, &home, "w1", "turn", false, 20).unwrap() else { panic!() };
        assert_eq!(c.n, 1);
        assert!(!refdir.join("1.lock").exists());
        assert_eq!(list(&root, "w1").unwrap().len(), 1);
    }

    #[test]
    fn a_worker_name_that_cannot_be_a_ref_is_refused() {
        let (_t, root, home) = repo();
        for bad in ["", "../x", "a/b", ".hidden", "w.lock", "a b"] {
            assert!(take(&root, &home, bad, "turn", true, 20).is_err(), "{bad}");
        }
    }
}
