//! A repo's sparse-worktree profiles, read as data.
//!
//! `scripts/worktree.sh profiles` prints the same list, and amux used to run it.
//! The directory comes from a request, so that ran code from any folder a caller
//! could name. This reads the committed `.worktree-profiles` (`name: folder
//! folder ...` per line) and the tree's sizes instead. The rules below follow
//! the script's `expand`.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

const PROFILES_FILE: &str = ".worktree-profiles";
/// `ls-tree -l` over Mixpeek takes seconds.
const TREE_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounds on a file the caller chose. Mixpeek's is 2 KB with 12 profiles.
const MAX_FILE: usize = 64 * 1024;
const MAX_PROFILES: usize = 64;

/// Plumbing only: `git show` runs a textconv filter the repo's config may name,
/// and a partial clone's missing object is fetched by whatever its config says.
async fn git(repo: &str, args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(repo).args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => Some(out.stdout),
        _ => None,
    }
}

/// The body both profile routes answer with. Cached per (repo, commit): sizing
/// the tree is the slow part, and it changes only when the base branch moves.
pub(crate) async fn listing(repo: &str) -> Value {
    let unsupported = |why: &str| json!({"measured": true, "n_considered": 0, "supported": false, "profiles": [], "why": why});
    let base = crate::base_ref::remote_of_async(repo).await;
    let Some(sha) = git(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/{base}^{{commit}}")], READ_TIMEOUT)
        .await
        .map(|o| String::from_utf8_lossy(&o).trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return unsupported("no base branch on origin");
    };
    static CACHE: std::sync::Mutex<Option<(String, String, Value)>> = std::sync::Mutex::new(None);
    if let Some((r, s, mut v)) = CACHE.lock().ok().and_then(|g| g.clone()) {
        if r == repo && s == sha {
            v["cached"] = json!(true);
            return v;
        }
    }
    let script = format!("{sha}:{}", super::session_verbs::WORKTREE_SCRIPT);
    if git(repo, &["cat-file", "-e", &script], READ_TIMEOUT).await.is_none() {
        return unsupported(&format!("no scripts/worktree.sh at {base}"));
    }
    let text = git(repo, &["cat-file", "blob", &format!("{sha}:{PROFILES_FILE}")], READ_TIMEOUT).await;
    let defs = parse(&String::from_utf8_lossy(&text.unwrap_or_default()));
    let tree = if defs.is_empty() { Some(vec![]) } else { git(repo, &["ls-tree", "-r", "-l", "-z", &sha], TREE_TIMEOUT).await };
    let Some(tree) = tree else {
        return json!({"measured": false, "n_considered": 0, "supported": true, "profiles": [], "repo": repo,
            "at": sha, "why_unmeasured": "git could not size the tree in time"});
    };
    let tree = String::from_utf8_lossy(&tree);
    let files = files_of(&tree);
    let profiles = sized(&defs, &files);
    let body = json!({"measured": true, "n_considered": profiles.len(), "supported": true, "profiles": profiles,
        "repo": repo, "at": sha, "why_unmeasured": Value::Null});
    if let Ok(mut g) = CACHE.lock() {
        *g = Some((repo.to_string(), sha, body.clone()));
    }
    body
}

/// `name: word word ...`, in file order.
fn parse(text: &str) -> Vec<(String, Vec<String>)> {
    if text.len() > MAX_FILE {
        return vec![];
    }
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#') && l.contains(':'))
        .filter_map(|l| {
            let mut words = l.split_whitespace().map(str::to_string);
            let name = words.next()?;
            let name = name.strip_suffix(':').unwrap_or(&name).to_string();
            super::session_verbs::valid_worktree_profile(&name).then(|| (name, words.collect()))
        })
        .take(MAX_PROFILES)
        .collect()
}

/// The folders `want` checks out, `base` included; None for everything. A word
/// naming another profile stands for that profile's folders, and a profile's
/// own name inside its line is the folder of that name.
fn expand(defs: &BTreeMap<&str, &[String]>, want: &str) -> Option<BTreeSet<String>> {
    let (mut out, mut seen) = (BTreeSet::new(), BTreeSet::from([want, "base"]));
    let mut todo = vec![want, "base"];
    while let Some(name) = todo.pop() {
        for word in defs.get(name).copied().unwrap_or_default() {
            if word == "*" {
                return None;
            } else if word != name && defs.contains_key(word.as_str()) {
                if seen.insert(word.as_str()) {
                    todo.push(word);
                }
            } else {
                out.insert(word.clone());
            }
        }
    }
    Some(out)
}

/// `(path, bytes)` from `ls-tree -r -l -z`: `mode type sha size\tpath`.
fn files_of(tree: &str) -> Vec<(&str, u64)> {
    tree.split('\0')
        .filter_map(|e| {
            let (meta, path) = e.split_once('\t')?;
            Some((path, meta.split_whitespace().nth(3)?.parse().unwrap_or(0)))
        })
        .collect()
}

fn sized(defs: &[(String, Vec<String>)], files: &[(&str, u64)]) -> Vec<Value> {
    let by_name: BTreeMap<&str, &[String]> = defs.iter().map(|(n, w)| (n.as_str(), w.as_slice())).collect();
    defs.iter()
        .filter(|(n, _)| n != "base")
        .map(|(name, _)| {
            let folders = expand(&by_name, name);
            // Files at the repo root come with every profile.
            let held = |path: &str| match &folders {
                None => true,
                Some(f) => !path.contains('/')
                    || path.match_indices('/').any(|(i, _)| f.contains(&path[..i])),
            };
            let bytes: u64 = files.iter().filter(|(p, _)| held(p)).map(|(_, n)| *n).fold(0, u64::saturating_add);
            json!({
                "name": name,
                "tracked_gb": (bytes as f64 / 1_073_741_824.0 * 100.0).round() / 100.0,
                "full": folders.is_none(),
                "folders": folders.unwrap_or_default(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "# comment: not a profile\n\nbase: .github scripts\nserver: server docs/api\n\
        docs: docs\nplatform: server docs cicd\ncicd: ci\nloop: pool\npool: loop x\nfull: *\n--bad: x\n";

    fn names(folders: &Value) -> Vec<&str> {
        folders.as_array().unwrap().iter().map(|f| f.as_str().unwrap()).collect()
    }

    #[test]
    fn profiles_expand_and_size_as_the_script_does() {
        let gb = 1_073_741_824;
        let files = [("README", gb), ("server/a", gb), ("docs/api/b", gb), ("docs/c", gb), ("ci/d", gb), ("gtm/e", gb), ("serverless/f", gb)];
        let defs = parse(FILE);
        let got = sized(&defs, &files);
        let one = |n: &str| got.iter().find(|p| p["name"] == n).unwrap_or_else(|| panic!("{n} in {got:?}"));
        assert_eq!(names(&one("server")["folders"]), [".github", "docs/api", "scripts", "server"]);
        assert_eq!(one("server")["tracked_gb"], 3.0, "the root file, server/a and docs/api/b");
        // `docs` here is the profile, whose one folder is docs.
        assert_eq!(names(&one("platform")["folders"]), [".github", "ci", "docs", "docs/api", "scripts", "server"]);
        assert_eq!(one("platform")["tracked_gb"], 5.0, "docs/api/b is counted once");
        assert_eq!(one("full")["full"], true);
        assert_eq!(one("full")["tracked_gb"], 7.0);
        assert!(names(&one("full")["folders"]).is_empty());
        assert_eq!(names(&one("loop")["folders"]), [".github", "scripts", "x"], "a cycle ends");
        assert!(!got.iter().any(|p| p["name"] == "base" || p["name"] == "--bad"));
    }

    #[test]
    fn an_oversized_file_names_no_profiles() {
        assert!(parse(&"a: b\n".repeat(MAX_FILE)).is_empty());
        assert_eq!(parse(&(0..500).map(|i| format!("p{i}: x\n")).collect::<String>()).len(), MAX_PROFILES);
    }
}
