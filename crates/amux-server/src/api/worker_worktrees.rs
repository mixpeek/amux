//! `GET /api/worker-worktrees?name=<worker>` (GitHub #549, AF-1743): the git
//! worktrees a worker is working in.
//!
//! A worker lands from detached worktrees, and its session header showed only
//! the folder it was launched in: the owner read a stale HEAD there and opened
//! file links that existed only in a worktree. Claude returns the shell to the
//! launch folder after every command, so the cwd never names the worktree. The
//! worker's tool calls do: each names the paths it touches. This reads those
//! from the transcript tail and keeps the paths that sit in a LINKED worktree
//! (its `.git` is a file pointing into `<repo>/.git/worktrees/`).

use crate::api::session_verbs as sv;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const TAIL_BYTES: u64 = 4_000_000;
const MAX_TREES: usize = 6;
/// A path named once is a listing or a peer's folder; work names it again.
const MIN_CALLS: usize = 3;
const GIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Absolute paths in a tool call's input, as written (no shell expansion).
fn paths_in(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.extend(
            s.split(|c: char| c.is_whitespace() || "\"'`;|&()<>=:,".contains(c))
                .filter(|t| t.starts_with('/') && t.len() > 1 && t.len() < 1024)
                .map(str::to_string),
        ),
        Value::Array(a) => a.iter().for_each(|x| paths_in(x, out)),
        Value::Object(o) => o.values().for_each(|x| paths_in(x, out)),
        _ => {}
    }
}

/// The linked worktree holding `p`, if any: the nearest ancestor with a `.git`
/// decides. A `.git` folder is a main checkout, and a `.git` file that does not
/// point into `worktrees/` is a submodule.
fn worktree_root(p: &Path) -> Option<PathBuf> {
    for a in p.ancestors() {
        let g = a.join(".git");
        if g.is_dir() {
            return None;
        }
        if g.is_file() {
            let linked = std::fs::read_to_string(&g).is_ok_and(|t| t.trim_start_matches("gitdir:").contains("/worktrees/"));
            return linked.then(|| a.to_path_buf());
        }
    }
    None
}

/// (worktree, tool calls that named it), most recently used first.
fn used_worktrees(records: &[Value]) -> (Vec<(PathBuf, usize)>, usize) {
    let mut seen: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut uses: HashMap<PathBuf, (usize, usize)> = HashMap::new();
    let mut calls = 0usize;
    for r in records {
        for b in r["message"]["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use") {
            calls += 1;
            let mut ps = Vec::new();
            paths_in(&b["input"], &mut ps);
            let mut here: Vec<PathBuf> = Vec::new();
            for p in ps {
                let p = PathBuf::from(p);
                let root = seen.entry(p.clone()).or_insert_with(|| worktree_root(&p)).clone();
                if let Some(root) = root.filter(|x| !here.contains(x)) {
                    here.push(root);
                }
            }
            for root in here {
                let u = uses.entry(root).or_insert((0, 0));
                *u = (u.0 + 1, calls);
            }
        }
    }
    let mut v: Vec<(PathBuf, (usize, usize))> = uses.into_iter().filter(|(_, u)| u.0 >= MIN_CALLS).collect();
    v.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(&b.0)));
    (v.into_iter().map(|(p, u)| (p, u.0)).take(MAX_TREES).collect(), calls)
}

async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = tokio::time::timeout(GIT_TIMEOUT, tokio::process::Command::new("git").arg("-C").arg(dir).args(args)
        .kill_on_drop(true).output()).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A field git did not answer in time is null, never 0 or clean.
async fn describe(path: PathBuf, calls: usize) -> Value {
    let (head, branch, counts, dirty) = tokio::join!(
        git(&path, &["rev-parse", "--short=9", "HEAD"]),
        git(&path, &["symbolic-ref", "--short", "-q", "HEAD"]),
        git(&path, &["rev-list", "--left-right", "--count", "origin/main...HEAD"]),
        git(&path, &["--no-optional-locks", "status", "--porcelain", "--untracked-files=no"])
    );
    let n = |i: usize| counts.as_deref().and_then(|c| c.split_whitespace().nth(i)).and_then(|x| x.parse::<u64>().ok());
    json!({"path": path.to_string_lossy(), "head": head, "branch": branch, "behind": n(0), "ahead": n(1),
        "changed_files": dirty.map(|d| d.lines().count()), "tool_calls": calls})
}

pub async fn worker_worktrees(Query(q): Query<HashMap<String, String>>) -> Response {
    let name = q.get("name").map(|s| s.trim().to_string()).unwrap_or_default();
    if name.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "name is required"}))).into_response();
    }
    let n2 = name.clone();
    let read = tokio::task::spawn_blocking(move || {
        sv::session_jsonl_path(&n2).map(|p| used_worktrees(&sv::iter_jsonl_tail(&p, TAIL_BYTES)))
    })
    .await
    .ok()
    .flatten();
    let Some((trees, calls)) = read else {
        return Json(json!({"ok": true, "measured": false, "n_considered": 0, "worktrees": [],
            "why_unmeasured": "this worker has no transcript to read its folders from"})).into_response();
    };
    let worktrees = futures::future::join_all(trees.into_iter().map(|(p, c)| describe(p, c))).await;
    let slow = worktrees.iter().filter(|w| w["head"].is_null()).count();
    if slow > 0 {
        tracing::warn!(session = %name, slow, measured = true, n_considered = worktrees.len(), verdict = "worker_worktrees_git_unread",
            "git did not answer for some of this worker's worktrees");
    }
    Json(json!({"ok": true, "measured": true, "n_considered": calls, "worktrees": worktrees})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(cmd: &str) -> Value {
        json!({"message": {"content": [{"type": "text", "text": "/ignored"}, {"type": "tool_use", "input": {"command": cmd}}]}})
    }

    #[test]
    fn only_linked_worktrees_a_worker_keeps_using_are_listed_newest_first() {
        let t = tempfile::tempdir().unwrap();
        let mk = |n: &str, git: &str| {
            let d = t.path().join(n);
            std::fs::create_dir_all(d.join("src")).unwrap();
            std::fs::write(d.join(".git"), git).unwrap();
            d.to_string_lossy().to_string()
        };
        let (a, b) = (mk("wt-a", "gitdir: /r/.git/worktrees/wt-a"), mk("wt-b", "gitdir: /r/.git/worktrees/wt-b"));
        let (once, sub) = (mk("wt-once", "gitdir: /r/.git/worktrees/x"), mk("sub", "gitdir: /r/.git/modules/sub"));
        let main = t.path().join("main");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        let mut rs = vec![call(&format!("ls {once}"))];
        for _ in 0..3 {
            rs.push(call(&format!("git -C {b} status && cat '{b}/src/new.rs'")));
        }
        for _ in 0..3 {
            rs.push(call(&format!("cd {a}/src; ls {sub} {}", main.display())));
        }
        let (got, calls) = used_worktrees(&rs);
        assert_eq!(calls, 7);
        assert_eq!(got, vec![(PathBuf::from(&a), 3), (PathBuf::from(&b), 3)], "a path named twice in one call counts once");
    }
}
