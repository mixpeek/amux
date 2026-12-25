//! Reads a commit for the review record (reviews.rs): which version it is, who
//! wrote it and when. The server runs git itself, so a caller cannot say one
//! commit is another.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One commit, as git describes it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Commit {
    pub sha: String,
    /// `git patch-id --stable`, as scripts/land_gate.py `commit_patch_ids`
    /// computes it; `empty:<tree>` where the commit changes nothing.
    pub patch_id: String,
    /// `git patch-id --verbatim`: `--stable` ignores whitespace, so a
    /// re-indented Python change keeps its patch-id and changes this.
    pub exact_id: String,
    pub subject: String,
    pub email: String,
    /// Every `Amux-Session` trailer.
    pub workers: Vec<String>,
    pub at: f64,
}

fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE").stdin(Stdio::null());
    c
}

fn out(dir: &Path, args: &[&str]) -> Result<String, String> {
    let o = crate::spawn_guard::off_worker(|| git(dir).args(args).output()).map_err(|e| format!("git did not start: {e}"))?;
    if !o.status.success() {
        let e = String::from_utf8_lossy(&o.stderr).trim().chars().take(300).collect::<String>();
        return Err(if e.is_empty() { format!("git {} failed", args.first().unwrap_or(&"")) } else { e });
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The full sha a name stands for in `dir`.
pub(crate) fn resolve(dir: &Path, rev: &str) -> Result<String, String> {
    if rev.is_empty() || rev.starts_with('-') || rev.contains("..") || rev.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{rev:?} does not name one commit"));
    }
    out(dir, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")])
        .map(|s| s.trim().to_string())
        .map_err(|_| format!("no commit {rev:?} in {}", dir.display()))
}

/// The commits in `shas` (full shas), in that order.
pub(crate) fn commits(dir: &Path, shas: &[String]) -> Result<Vec<Commit>, String> {
    if shas.is_empty() {
        return Ok(vec![]);
    }
    let mut args = vec!["log", "--no-walk=unsorted",
        "--format=%H%x1f%ct%x1f%ae%x1f%T%x1f%s%x1f%(trailers:key=Amux-Session,valueonly,separator=%x2c)"];
    args.extend(shas.iter().map(String::as_str));
    let meta = out(dir, &args)?;
    let (ids, exact) = (patch_ids(dir, shas, "--stable")?, patch_ids(dir, shas, "--verbatim")?);
    Ok(meta.lines().filter_map(|l| {
        let f: Vec<&str> = l.split('\u{1f}').collect();
        if f.len() < 6 {
            return None;
        }
        Some(Commit {
            sha: f[0].into(),
            patch_id: ids.get(f[0]).cloned().unwrap_or_else(|| format!("empty:{}", f[3])),
            exact_id: exact.get(f[0]).cloned().unwrap_or_else(|| format!("empty:{}", f[3])),
            subject: f[4].chars().take(300).collect(),
            email: f[2].trim().to_lowercase(),
            workers: f[5].split(',').map(str::trim).filter(|w| !w.is_empty()).map(str::to_string).collect(),
            at: f[1].parse().unwrap_or(0.0),
        })
    }).collect())
}

/// `git log -p <shas> | git patch-id <how>`: sha to id.
fn patch_ids(dir: &Path, shas: &[String], how: &str) -> Result<std::collections::HashMap<String, String>, String> {
    crate::spawn_guard::off_worker(|| {
        let fail = |e: std::io::Error| format!("git patch-id did not run: {e}");
        let mut log = git(dir).args(["log", "--no-walk=unsorted", "--no-ext-diff", "-p", "--format=commit %H"]).args(shas)
            .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(fail)?;
        let diff = log.stdout.take().ok_or("git log has no output")?;
        let ids = git(dir).args(["patch-id", how]).stdin(Stdio::from(diff)).output();
        let logged = log.wait().map_err(fail)?;
        let ids = ids.map_err(fail)?;
        if !logged.success() || !ids.status.success() {
            return Err("git could not compute the patch-id".to_string());
        }
        Ok(String::from_utf8_lossy(&ids.stdout).lines()
            .filter_map(|l| l.split_once(' ').map(|(p, c)| (c.trim().to_string(), p.to_string()))).collect())
    })
}

/// The commits of `base..head`, oldest first, without merges.
pub(crate) fn between(dir: &Path, base: &str, head: &str, most: usize) -> Result<Vec<String>, String> {
    let (b, h) = (resolve(dir, base)?, resolve(dir, head)?);
    let all = out(dir, &["rev-list", "--reverse", "--no-merges", &format!("--max-count={most}"), &format!("{b}..{h}")])?;
    Ok(all.lines().map(str::to_string).collect())
}

/// Whether `old` is in the history of `new`: then they are two changes, not
/// two versions of one.
pub(crate) fn is_ancestor(dir: &Path, old: &str, new: &str) -> bool {
    crate::spawn_guard::off_worker(|| git(dir).args(["merge-base", "--is-ancestor", old, new]).stderr(Stdio::null()).status())
        .is_ok_and(|s| s.success())
}

/// `owner/name` from the origin remote, else the name of the folder that holds
/// the repository (the same for every worktree of it).
pub(crate) fn repo_name(dir: &Path) -> Result<String, String> {
    if let Some(s) = out(dir, &["config", "--get", "remote.origin.url"]).ok().and_then(|u| slug(u.trim())) {
        return Ok(s);
    }
    let common = PathBuf::from(out(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?.trim());
    let top = if common.file_name().is_some_and(|n| n == ".git") { common.parent().unwrap_or(&common) } else { &common };
    top.file_name().map(|n| n.to_string_lossy().trim_end_matches(".git").to_string()).filter(|n| !n.is_empty())
        .ok_or_else(|| format!("{} is not a repository", dir.display()))
}

/// `git@github.com:a/b.git` and `https://github.com/a/b` are both `a/b`.
fn slug(url: &str) -> Option<String> {
    let path = if let Some((_, rest)) = url.split_once("://") { rest.split_once('/')?.1 } else if url.starts_with('/') { return None } else { url.split_once(':')?.1 };
    let parts: Vec<&str> = path.trim_matches('/').trim_end_matches(".git").split('/').collect();
    let ok = parts.len() == 2 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)));
    ok.then(|| parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_is_named_the_same_however_it_is_written() {
        for u in ["git@github.com:mixpeek/amux.git", "https://github.com/mixpeek/amux", "ssh://git@github.com/mixpeek/amux.git", "https://x:y@github.com/mixpeek/amux/"] {
            assert_eq!(slug(u).as_deref(), Some("mixpeek/amux"), "{u}");
        }
        assert_eq!(slug("/srv/git/amux.git"), None);
    }

    #[test]
    fn a_name_that_is_an_option_or_a_range_is_not_a_commit() {
        for r in ["", "--output=/tmp/x", "a..b", "a b", "a\nb"] {
            assert!(resolve(Path::new("/"), r).is_err(), "{r:?}");
        }
    }
}
