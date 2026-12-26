//! Which branch a repository's work starts from and lands on.
//!
//! amux assumed `origin/main` everywhere, so a repository whose shared branch is
//! `staging` got no cleanup, no landed state and worktrees cut from a stale HEAD
//! (a team's trial, 2026-12-26). Asked in this order, first answer wins:
//!
//!   1. `git config amux.base`: the person's own setting for this clone
//!   2. `[repo] base` in the repository's committed `.amux/repo.conf`
//!   3. `origin/HEAD`, which `git clone` records from the server
//!   4. `origin/main`, when it exists
//!
//! `_task_base` in the `amux` CLI and `base_ref` in scripts/worktree-reaper.py ask
//! the same way.
//!
//! How work lands is asked here too. Direct pushes are what amux has always done to
//! `main`. A base with another name is a shared branch that amux used to be unable
//! to reach, so nothing pushes there unless the repository says `land = push`.
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const BUDGET: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Base {
    /// `staging`
    pub branch: String,
    /// The repository lands through pull requests, so nothing may push to `branch`.
    pub by_pr: bool,
}

impl Base {
    /// `origin/staging`
    pub fn remote(&self) -> String {
        format!("origin/{}", self.branch)
    }
}

/// A branch name safe to hand to `git fetch` and `git push`, where a leading `-`
/// is an option and `:` or `+` makes a refspec.
fn plain(name: &str) -> Option<String> {
    let n = name.trim();
    let ok = !n.is_empty() && !n.starts_with(['-', '/', '.']) && !n.contains("..") && !n.ends_with(['/', '.'])
        && n.chars().all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c));
    ok.then(|| n.to_string())
}

fn ask(repo: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args).env("GIT_OPTIONAL_LOCKS", "0").stdin(Stdio::null())
        .stdout(Stdio::piped()).stderr(Stdio::null());
    let out = crate::api::sessions_legacy::run_bounded_output(cmd, BUDGET, "base-ref")?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// The person's git config, else the repository's committed file.
fn setting(repo: &Path, key: &str) -> Option<String> {
    ask(repo, &["config", "--get", &format!("amux.{key}")]).or_else(|| {
        let top = ask(repo, &["rev-parse", "--show-toplevel"])?;
        let file = Path::new(&top).join(".amux/repo.conf");
        file.is_file().then(|| ask(repo, &["config", "-f", &file.to_string_lossy(), "--get", &format!("repo.{key}")])).flatten()
    })
}

/// None when the repository has no branch on origin to compare with.
pub(crate) fn of(repo: &Path) -> Option<Base> {
    let exists = |b: &String| ask(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{b}^{{commit}}")]).is_some();
    let branch = setting(repo, "base").and_then(|b| plain(&b)).filter(exists)
        .or_else(|| {
            let head = ask(repo, &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])?;
            head.strip_prefix("refs/remotes/origin/").and_then(plain).filter(exists)
        })
        .or_else(|| Some("main".to_string()).filter(exists))?;
    let by_pr = match setting(repo, "land").as_deref().map(str::trim) {
        Some("pr") => true,
        Some("push") => false,
        Some(other) => {
            // A mistyped setting must not become permission to push.
            tracing::warn!(repo = %repo.display(), value = other, measured = true, n_considered = 1, verdict = "land_mode_unknown",
                "repo.land is pr or push; reading it as pr");
            true
        }
        None => branch != "main",
    };
    Some(Base { branch, by_pr })
}

/// `origin/<base>`, and `origin/main` for a repository with no base, where the
/// caller's own git command then says that there is none.
pub(crate) fn remote_of(repo: &Path) -> String {
    of(repo).map_or_else(|| "origin/main".to_string(), |b| b.remote())
}

/// `of` for async callers.
pub(crate) async fn of_async(repo: &str) -> Option<Base> {
    let repo = repo.to_string();
    tokio::task::spawn_blocking(move || of(Path::new(&repo))).await.ok().flatten()
}

pub(crate) async fn remote_of_async(repo: &str) -> String {
    of_async(repo).await.map_or_else(|| "origin/main".to_string(), |b| b.remote())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A clone of a repository whose default branch is `name`.
    fn clone_of(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let (seed, clone) = (t.path().join("seed"), t.path().join("clone"));
        git(t.path(), &["init", "-q", "-b", name, &seed.to_string_lossy()]);
        git(&seed, &["commit", "-q", "--allow-empty", "-m", "start"]);
        git(t.path(), &["clone", "-q", &seed.to_string_lossy(), &clone.to_string_lossy()]);
        (t, clone)
    }

    fn base(branch: &str, by_pr: bool) -> Option<Base> {
        Some(Base { branch: branch.into(), by_pr })
    }

    #[test]
    fn main_still_takes_direct_pushes_and_any_other_default_does_not() {
        let (_t, main) = clone_of("main");
        assert_eq!(of(&main), base("main", false));
        let (_t, staging) = clone_of("staging");
        assert_eq!(of(&staging), base("staging", true));
        assert_eq!(remote_of(&staging), "origin/staging");
    }

    #[test]
    fn the_committed_file_is_read_and_the_persons_setting_wins() {
        let (_t, repo) = clone_of("main");
        git(&repo, &["update-ref", "refs/remotes/origin/develop", "HEAD"]);
        git(&repo, &["update-ref", "refs/remotes/origin/next", "HEAD"]);
        std::fs::create_dir(repo.join(".amux")).unwrap();
        std::fs::write(repo.join(".amux/repo.conf"), "[repo]\n\tbase = develop\n\tland = push\n").unwrap();
        assert_eq!(of(&repo), base("develop", false));
        git(&repo, &["config", "amux.base", "next"]);
        git(&repo, &["config", "amux.land", "pr"]);
        assert_eq!(of(&repo), base("next", true));
    }

    #[test]
    fn a_name_that_is_not_a_branch_there_is_passed_over() {
        let (_t, repo) = clone_of("staging");
        for bad in ["gone", "--upload-pack=x", "a:b", "+staging", "../staging"] {
            git(&repo, &["config", "amux.base", bad]);
            assert_eq!(of(&repo), base("staging", true), "{bad}");
        }
        // A typo never becomes permission to push.
        git(&repo, &["config", "amux.land", "psuh"]);
        assert!(of(&repo).unwrap().by_pr);
    }

    #[test]
    fn a_repository_with_no_remote_has_no_base() {
        let t = tempfile::tempdir().unwrap();
        git(t.path(), &["init", "-q"]);
        assert_eq!(of(t.path()), None);
        assert_eq!(remote_of(t.path()), "origin/main");
    }
}
