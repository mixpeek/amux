//! A worker's git state for its Chat context, without the owner waiting on git.
//!
//! `git status` walks the whole checkout: 3.8 s in amux and 25 to 32 s in
//! mixpeek (2026-12-25), so every Chat tab message there sat through the 5 s
//! timeout and was then told "0 changed files". The read now runs on its own,
//! once per folder at a time; a turn waits [`WAIT`] for it and otherwise uses
//! the last answer with its age, or says the count is not known.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How long a chat turn waits for a fresh read.
const WAIT: Duration = Duration::from_millis(400);
/// A read younger than this is not repeated.
const FRESH: Duration = Duration::from_secs(20);
/// An older answer is not used at all.
const USABLE: Duration = Duration::from_secs(900);

#[derive(Clone, Default, Debug)]
pub(super) struct GitFacts {
    pub branch: Option<String>,
    pub dirty: Option<usize>,
    pub last_commit: Option<String>,
    pub behind: Option<u64>,
}

#[derive(Default)]
struct Entry {
    last: Option<(Instant, GitFacts)>,
    took: Duration,
    running: bool,
}

static READS: LazyLock<Mutex<HashMap<String, Entry>>> = LazyLock::new(Default::default);
static DONE: LazyLock<Arc<tokio::sync::Notify>> = LazyLock::new(Default::default);

async fn git(dir: &str, args: &[&str], limit: u64) -> Option<String> {
    // No optional locks: a read here must never hold the index another lane commits with.
    let out = tokio::process::Command::new("git").args(["--no-optional-locks", "-C", dir]).args(args)
        .stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    let o = tokio::time::timeout(Duration::from_secs(limit), out).await.ok()?.ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Start a read unless one is running or the last is recent. A slow checkout
/// is read less often: never more than a tenth of the time.
pub(super) fn refresh(dir: &str) {
    if dir.trim().is_empty() {
        return;
    }
    {
        let mut g = READS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let e = g.entry(dir.to_string()).or_default();
        if e.running || e.last.as_ref().is_some_and(|(at, _)| at.elapsed() < FRESH.max(e.took * 10)) {
            return;
        }
        e.running = true;
    }
    let dir = dir.to_string();
    tokio::spawn(async move {
        let t0 = Instant::now();
        let quick = async {
            tokio::join!(
                git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"], 5),
                git(&dir, &["log", "-1", "--format=%h %s (%cr)"], 5),
                git(&dir, &["rev-list", "--count", "HEAD..origin/main"], 5),
            )
        };
        let (status, (branch, last_commit, behind)) =
            tokio::join!(git(&dir, &["status", "--porcelain", "--untracked-files=no"], 90), quick);
        let facts = GitFacts { branch, dirty: status.map(|s| s.lines().count()), last_commit, behind: behind.and_then(|s| s.parse().ok()) };
        let took = t0.elapsed();
        if took > Duration::from_secs(5) {
            tracing::info!(dir = %dir, took_ms = took.as_millis() as u64, counted = facts.dirty.is_some(), measured = true, n_considered = 1,
                verdict = "chat_git_read_slow", "git took long to read a checkout; chats use the last answer meanwhile");
        }
        if let Some(e) = READS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_mut(&dir) {
            *e = Entry { last: Some((Instant::now(), facts)), took, running: false };
        }
        DONE.notify_waiters();
    });
}

fn known(dir: &str) -> Option<(Duration, GitFacts, bool)> {
    let g = READS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let e = g.get(dir)?;
    let (at, facts) = e.last.as_ref()?;
    Some((at.elapsed(), facts.clone(), e.running))
}

/// The folder's git state and how old it is. None when it is not known yet.
pub(super) async fn read(dir: &str) -> Option<(Duration, GitFacts)> {
    refresh(dir);
    let until = tokio::time::Instant::now() + WAIT;
    loop {
        let done = DONE.notified();
        if let Some((age, facts, false)) = known(dir) {
            return Some((age, facts));
        }
        if tokio::time::timeout_at(until, done).await.is_err() {
            return known(dir).filter(|(age, _, _)| *age < USABLE).map(|(age, f, _)| (age, f));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_checkout_is_read_once_and_the_answer_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().to_str().unwrap().to_string();
        for a in [vec!["init", "-q", "-b", "main"], vec!["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "first"]] {
            assert!(std::process::Command::new("git").arg("-C").arg(&d).args(&a).status().unwrap().success());
        }
        let mut got = None;
        for _ in 0..100 {
            got = read(&d).await;
            if got.is_some() { break; }
        }
        let (_, f) = got.expect("read");
        assert_eq!((f.branch.as_deref(), f.dirty, f.behind), (Some("main"), Some(0), None));
        // Answered from the last read, without waiting.
        let t = Instant::now();
        assert!(read(&d).await.is_some());
        assert!(t.elapsed() < WAIT, "{:?}", t.elapsed());
        assert!(read("").await.is_none());
    }
}
