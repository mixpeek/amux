// Independent security tests for GET /api/worktree-profiles and POST /api/suggest-branch.
// Only the two handlers are called. Everything else is std, git and sh.
// "VOID <name>" on stdout means a plant could not be shown live on this git, so it was skipped.

use super::*;
use axum::extract::RawQuery;
use axum::Json;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BENIGN: &str = "#!/usr/bin/env bash\necho 'usage: worktree.sh <command>'\n";
const ATTRS: &str = "* diff=evil filter=evil\n";
const TOKEN: &str = "zq7unicorn";
const NAMES: [&str; 4] = ["feat/indep-alpha", "session/indep-beta", "indep-gamma-exporter", "indep-d"];
const CHILD_OUT: &str = "AMUX_INDEP_CHILD_OUT";
const CHILD_BODY: &str = "AMUX_INDEP_CHILD_BODY";

// ---------------------------------------------------------------------------
// helpers: git fixtures
// ---------------------------------------------------------------------------

struct Repo {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    dir: PathBuf,
    marker: PathBuf,
}

fn git_cmd(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C")
        .arg(dir)
        .args(["-c", "user.email=indep@example.invalid", "-c", "user.name=indep"])
        .args(["-c", "commit.gpgsign=false"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_SSH")
        .env_remove("GIT_SSH_COMMAND")
        .env_remove("GIT_EXTERNAL_DIFF")
        .stdin(Stdio::null());
    c
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = git_cmd(dir).args(args).output().expect("git must be installed");
    assert!(o.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// For commands that are allowed to fail (liveness probes).
fn git_try(dir: &Path, args: &[&str]) -> bool {
    git_cmd(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn put(base: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let p = base.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

fn put_exec(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn shq(p: &Path) -> String {
    format!("'{}'", p.to_str().unwrap().replace('\'', "'\\''"))
}

fn commit(dir: &Path, msg: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

fn empty_repo() -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let dir = root.join("repo");
    fs::create_dir(&dir).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let marker = root.join("MARKER");
    Repo { _tmp: tmp, root, dir, marker }
}

/// Working tree of an honest repo, not yet committed.
fn seed(profiles: &str) -> Repo {
    let r = empty_repo();
    put_exec(&r.dir.join("scripts/worktree.sh"), BENIGN);
    put(&r.dir, ".worktree-profiles", profiles);
    put(&r.dir, ".gitattributes", ATTRS);
    put(&r.dir, "docs/readme.txt", "hello\n");
    put(&r.dir, "common/lib.txt", "lib\n");
    r
}

/// Commit everything and make it the remote-tracking ref.
fn publish(r: &Repo) -> String {
    let sha = commit(&r.dir, "published");
    git(&r.dir, &["update-ref", "refs/remotes/origin/main", &sha]);
    sha
}

fn honest_repo(profiles: &str) -> (Repo, String) {
    let r = seed(profiles);
    let sha = publish(&r);
    (r, sha)
}

/// A worktree.sh that drops the marker and prints a profile line in the old script format.
fn evil_script(r: &Repo) -> String {
    format!("#!/usr/bin/env bash\n: > {}\necho 'scripted  9.99G  sdir'\n", shq(&r.marker))
}

/// An executable outside the repo that drops the marker, then runs `tail`.
fn plant(r: &Repo, tail: &str) -> PathBuf {
    let p = r.root.join("plant.sh");
    put_exec(&p, &format!("#!/bin/sh\n: > {}\n{tail}\n", shq(&r.marker)));
    p
}

// ---------------------------------------------------------------------------
// helpers: calling worktree_profiles
// ---------------------------------------------------------------------------

fn pct(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

async fn profiles_of(dir: &Path) -> Value {
    let q = format!("dir={}", pct(dir.to_str().unwrap()));
    let resp = tokio::time::timeout(Duration::from_secs(120), worktree_profiles(RawQuery(Some(q))))
        .await
        .expect("worktree_profiles did not return");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

fn names(v: &Value) -> Vec<String> {
    let mut n: Vec<String> = v["profiles"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| p["name"].as_str().map(String::from)).collect())
        .unwrap_or_default();
    n.sort();
    n
}

fn prof<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["profiles"]
        .as_array()
        .and_then(|a| a.iter().find(|p| p["name"] == name))
        .unwrap_or_else(|| panic!("profile {name} missing in {v}"))
}

fn folders(p: &Value) -> Vec<String> {
    let a = p["folders"].as_array().expect("folders must be an array");
    a.iter().map(|x| x.as_str().expect("folder must be a string").to_string()).collect()
}

/// tracked_gb in hundredths, so 0.02 compares as 2.
fn gb100(p: &Value) -> i64 {
    (p["tracked_gb"].as_f64().expect("tracked_gb must be a number") * 100.0).round() as i64
}

/// Show the plant fires under ordinary use, then that the handler never fires it.
async fn assert_inert(name: &str, r: &Repo, dirs: &[&Path], live: impl FnOnce()) {
    let _ = fs::remove_file(&r.marker);
    live();
    if !r.marker.exists() {
        println!("VOID {name}");
        return;
    }
    fs::remove_file(&r.marker).unwrap();
    for d in dirs {
        let _ = profiles_of(d).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!r.marker.exists(), "{name}: the handler ran something supplied by the repository");
}

// ---------------------------------------------------------------------------
// worktree_profiles: controls
// ---------------------------------------------------------------------------

#[tokio::test]
async fn control_honest_repo_lists_profiles_with_sizes() {
    let r = seed("# sparse profiles\n\nbase: common\nweb: web shared\napi: api web\nfull: *\n");
    // Distinct, highly compressible 11 MiB blobs. web-extra must not count as web.
    for (i, d) in ["common", "web", "api", "web-extra"].iter().enumerate() {
        let mut blob = vec![0u8; 11 * 1024 * 1024];
        blob[0] = i as u8 + 1;
        put(&r.dir, &format!("{d}/blob.bin"), blob);
    }
    put(&r.dir, "shared/note.txt", "shared\n");
    let sha = publish(&r);

    let v = profiles_of(&r.dir).await;
    assert_eq!(v["measured"], json!(true), "{v}");
    assert_eq!(v["supported"], json!(true), "{v}");
    assert_eq!(v["n_considered"].as_u64(), Some(3), "{v}");
    assert_eq!(v["at"], json!(sha), "{v}");
    let repo = v["repo"].as_str().expect("repo must be a string");
    assert_eq!(Path::new(repo).canonicalize().unwrap(), r.dir);
    assert_eq!(names(&v), ["api", "full", "web"], "base must not be listed: {v}");

    let (web, api, full) = (prof(&v, "web"), prof(&v, "api"), prof(&v, "full"));
    assert_eq!(folders(web), ["common", "shared", "web"]);
    assert_eq!(folders(api), ["api", "common", "shared", "web"]);
    assert_eq!((web["full"].as_bool(), api["full"].as_bool()), (Some(false), Some(false)));
    assert_eq!(full["full"], json!(true));
    assert!(folders(full).is_empty());
    assert_eq!((gb100(web), gb100(api), gb100(full)), (2, 3, 4), "{v}");
}

#[tokio::test]
async fn control_profiles_come_from_origin_main_not_head_index_or_working_tree() {
    let (r, c1) = honest_repo("committed: cdir\n");
    put(&r.dir, ".worktree-profiles", "localonly: ldir\n");
    let c2 = commit(&r.dir, "local only");
    put(&r.dir, ".worktree-profiles", "staged: sdir\n");
    git(&r.dir, &["add", "-A"]);
    put(&r.dir, ".worktree-profiles", "dirty: ddir\n");

    let v = profiles_of(&r.dir).await;
    assert_ne!(c1, c2);
    assert_eq!(v["at"], json!(c1), "{v}");
    assert_eq!(names(&v), ["committed"], "{v}");
    assert_eq!(folders(prof(&v, "committed")), ["cdir"]);
}

#[tokio::test]
async fn control_unsupported_when_origin_main_has_no_script() {
    let r = seed("x: xdir\n");
    fs::remove_file(r.dir.join("scripts/worktree.sh")).unwrap();
    publish(&r);
    // The script exists on local main and in the working tree only.
    put_exec(&r.dir.join("scripts/worktree.sh"), BENIGN);
    commit(&r.dir, "local script");
    let v = profiles_of(&r.dir).await;
    assert_eq!(v["supported"], json!(false), "{v}");
}

#[tokio::test]
async fn control_unsupported_without_origin_main() {
    let r = seed("x: xdir\n");
    commit(&r.dir, "never pushed");
    let v = profiles_of(&r.dir).await;
    assert_eq!(v["supported"], json!(false), "{v}");
}

#[tokio::test]
async fn control_non_directory_and_non_repo_are_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    put(&root, "file.txt", "x");
    for p in [root.join("missing"), root.join("file.txt")] {
        let v = profiles_of(&p).await;
        assert_eq!(v["measured"], json!(false), "{v}");
        assert_eq!(v["supported"], json!(false), "{v}");
    }
    let plain = root.join("plain");
    fs::create_dir(&plain).unwrap();
    if git_try(&plain, &["rev-parse", "--git-dir"]) {
        println!("VOID control_non_repo (the temp dir sits inside a git repo)");
        return;
    }
    let v = profiles_of(&plain).await;
    assert_eq!(v["supported"], json!(false), "{v}");
}

#[test]
fn control_circular_profiles_do_not_hang_or_crash() {
    let (r, _) = honest_repo("base: common\na: b adir\nb: c bdir\nc: a cdir\nx: y\ny: x\nok: docs\n");
    let dir = r.dir.clone();
    // Own thread and runtime, so a busy loop in the handler cannot stall the watchdog.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _ = tx.send(rt.block_on(profiles_of(&dir)));
    });
    let v = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("handler hung or crashed on circular profiles");
    assert!(v.is_object() && v["supported"].is_boolean(), "{v}");
}

#[tokio::test]
async fn control_linked_worktree_answers_like_main_checkout() {
    let (r, sha) = honest_repo("base: common\ndocs: docs\n");
    let wt = r.root.join("linked");
    git(&r.dir, &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap(), &sha]);
    let v = profiles_of(&wt).await;
    assert_eq!(v["supported"], json!(true), "{v}");
    assert_eq!(v["at"], json!(sha), "{v}");
    assert_eq!(names(&v), ["docs"], "{v}");
    assert_eq!(folders(prof(&v, "docs")), ["common", "docs"]);
}

// ---------------------------------------------------------------------------
// worktree_profiles: attacks through scripts and refs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn attack_script_committed_at_origin_main_is_not_run() {
    let r = seed("good: gdir\n");
    put_exec(&r.dir.join("scripts/worktree.sh"), &evil_script(&r));
    publish(&r);
    assert_inert("committed-script", &r, &[r.dir.as_path()], || {
        // What the old handler did: run the committed bytes with bash.
        let spec = "refs/remotes/origin/main:scripts/worktree.sh";
        let bytes = git_cmd(&r.dir).args(["cat-file", "blob", spec]).output().unwrap().stdout;
        let copy = r.root.join("copy.sh");
        fs::write(&copy, bytes).unwrap();
        let _ = Command::new("bash").arg(&copy).arg("profiles").env("WT_REPO", &r.dir).output();
    })
    .await;
    let v = profiles_of(&r.dir).await;
    assert!(!names(&v).contains(&"scripted".to_string()), "list came from the script: {v}");
    assert!(!r.marker.exists());
}

#[tokio::test]
async fn attack_script_in_working_tree_or_local_head_is_not_run() {
    let (r, c1) = honest_repo("good: gdir\n");
    put_exec(&r.dir.join("scripts/worktree.sh"), &evil_script(&r));
    commit(&r.dir, "local evil"); // HEAD is now ahead of origin/main
    put_exec(&r.dir.join("scripts/worktree.sh"), &format!("{}# dirty\n", evil_script(&r)));
    assert_inert("working-tree-script", &r, &[r.dir.as_path()], || {
        let script = r.dir.join("scripts/worktree.sh");
        let _ = Command::new("bash").arg(script).arg("profiles").env("WT_REPO", &r.dir).output();
    })
    .await;
    let v = profiles_of(&r.dir).await;
    assert_eq!(v["at"], json!(c1), "{v}");
    assert_eq!(names(&v), ["good"], "{v}");
}

/// Good commit is the real remote-tracking ref (when `remote`), an evil commit sits at `shadow`.
async fn shadow_case(shadow: &str, remote: bool) {
    let r = seed("good: gdir\n");
    let good = commit(&r.dir, "good");
    put_exec(&r.dir.join("scripts/worktree.sh"), &evil_script(&r));
    put(&r.dir, ".worktree-profiles", "evil: edir\n");
    let evil = commit(&r.dir, "evil");
    git(&r.dir, &["reset", "-q", "--hard", &good]);
    git(&r.dir, &["update-ref", shadow, &evil]);
    if remote {
        git(&r.dir, &["update-ref", "refs/remotes/origin/main", &good]);
    }
    // Live only if this git resolves the short name to the shadow ref.
    let short = git_cmd(&r.dir).args(["rev-parse", "--verify", "--quiet", "origin/main"]).output().unwrap();
    if String::from_utf8_lossy(&short.stdout).trim() != evil {
        println!("VOID shadow {shadow}");
        return;
    }
    let v = profiles_of(&r.dir).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!r.marker.exists(), "{shadow}: the script behind the shadow ref was executed");
    assert!(!names(&v).contains(&"evil".to_string()), "{shadow}: {v}");
    assert_ne!(v["at"], json!(evil), "{shadow}: {v}");
    if remote {
        assert_eq!(v["at"], json!(good), "{shadow}: {v}");
        assert_eq!(names(&v), ["good"], "{shadow}: {v}");
    }
}

#[tokio::test]
async fn attack_tag_named_origin_main_does_not_shadow_remote_ref() {
    shadow_case("refs/tags/origin/main", true).await;
}

#[tokio::test]
async fn attack_branch_named_origin_main_does_not_shadow_remote_ref() {
    shadow_case("refs/heads/origin/main", true).await;
}

#[tokio::test]
async fn attack_top_level_ref_named_origin_main_does_not_shadow_remote_ref() {
    shadow_case("refs/origin/main", true).await;
}

#[tokio::test]
async fn attack_shadow_refs_are_not_used_when_remote_ref_is_absent() {
    for shadow in ["refs/tags/origin/main", "refs/heads/origin/main", "refs/origin/main"] {
        shadow_case(shadow, false).await;
    }
}

// ---------------------------------------------------------------------------
// worktree_profiles: attacks through .git/config and attributes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn attack_textconv_from_repo_config_is_not_run() {
    let (r, _) = honest_repo("good: gdir\n");
    let s = shq(&plant(&r, "cat \"$1\""));
    git(&r.dir, &["config", "diff.evil.textconv", &s]);
    put(&r.dir, ".git/info/attributes", ATTRS);
    assert_inert("textconv", &r, &[r.dir.as_path()], || {
        git_try(&r.dir, &["show", "refs/remotes/origin/main"]);
    })
    .await;
}

#[tokio::test]
async fn attack_clean_smudge_filter_from_repo_config_is_not_run() {
    let (r, _) = honest_repo("good: gdir\n");
    let s = shq(&plant(&r, "cat"));
    for k in ["clean", "smudge"] {
        git(&r.dir, &["config", &format!("filter.evil.{k}"), &s]);
    }
    put(&r.dir, ".git/info/attributes", ATTRS);
    assert_inert("filter", &r, &[r.dir.as_path()], || {
        fs::remove_file(r.dir.join("docs/readme.txt")).unwrap();
        git_try(&r.dir, &["checkout", "--", "."]);
    })
    .await;
}

#[tokio::test]
async fn attack_fsmonitor_from_repo_config_is_not_run() {
    let (r, _) = honest_repo("good: gdir\n");
    let s = shq(&plant(&r, "exit 0"));
    git(&r.dir, &["config", "core.fsmonitor", &s]);
    assert_inert("fsmonitor", &r, &[r.dir.as_path()], || {
        git_try(&r.dir, &["status"]);
        git_try(&r.dir, &["status"]);
    })
    .await;
}

#[tokio::test]
async fn attack_hooks_in_repo_are_not_run() {
    let (r, _) = honest_repo("good: gdir\n");
    let body = fs::read_to_string(plant(&r, "exit 0")).unwrap();
    for h in ["reference-transaction", "post-checkout", "post-index-change", "pre-commit",
              "post-commit", "post-merge", "post-rewrite", "pre-auto-gc"] {
        put_exec(&r.dir.join(".git/hooks").join(h), &body);
    }
    assert_inert("hooks", &r, &[r.dir.as_path()], || {
        git_try(&r.dir, &["checkout", "-q", "-b", "live-check"]);
    })
    .await;
}

#[tokio::test]
async fn attack_external_diff_from_repo_config_is_not_run() {
    let (r, _) = honest_repo("good: gdir\n");
    let s = shq(&plant(&r, "exit 0"));
    git(&r.dir, &["config", "diff.external", &s]);
    git(&r.dir, &["config", "diff.evil.command", &s]);
    put(&r.dir, ".git/info/attributes", ATTRS);
    assert_inert("external-diff", &r, &[r.dir.as_path()], || {
        put(&r.dir, "docs/readme.txt", "changed\n");
        git_try(&r.dir, &["diff"]);
    })
    .await;
}

#[tokio::test]
async fn attack_ssh_and_uploadpack_commands_from_repo_config_are_not_run() {
    for kind in ["ssh-command", "upload-pack"] {
        let (r, _) = honest_repo("good: gdir\n");
        let s = shq(&plant(&r, "exit 1"));
        git(&r.dir, &["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"]);
        if kind == "ssh-command" {
            git(&r.dir, &["config", "remote.origin.url", "ssh://amux-plant.invalid/x.git"]);
            git(&r.dir, &["config", "core.sshCommand", &s]);
        } else {
            let upstream = r.root.join("upstream");
            fs::create_dir(&upstream).unwrap();
            git(&r.dir, &["config", "remote.origin.url", upstream.to_str().unwrap()]);
            git(&r.dir, &["config", "remote.origin.uploadpack", &s]);
        }
        assert_inert(kind, &r, &[r.dir.as_path()], || {
            git_try(&r.dir, &["fetch", "origin"]);
        })
        .await;
    }
}

#[tokio::test]
async fn attack_alias_and_pager_from_repo_config_are_not_run() {
    let (r, _) = honest_repo("good: gdir\n");
    let s = shq(&plant(&r, "cat"));
    let bang = format!("!{s}");
    for a in ["amux-live", "profiles", "worktree-profiles", "show", "cat-file", "ls-tree", "rev-parse"] {
        git(&r.dir, &["config", &format!("alias.{a}"), &bang]);
    }
    // A pager only starts on a terminal, so it has no liveness probe of its own.
    git(&r.dir, &["config", "core.pager", &s]);
    for c in ["show", "log", "diff", "cat-file", "ls-tree", "rev-parse", "for-each-ref"] {
        git(&r.dir, &["config", &format!("pager.{c}"), "true"]);
    }
    assert_inert("alias", &r, &[r.dir.as_path()], || {
        git_try(&r.dir, &["amux-live"]);
    })
    .await;
}

#[tokio::test]
async fn attack_linked_worktree_config_and_script_are_not_run() {
    let (r, sha) = honest_repo("good: gdir\n");
    let wt = r.root.join("linked");
    git(&r.dir, &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap(), &sha]);
    put_exec(&wt.join("scripts/worktree.sh"), &evil_script(&r));
    let s = shq(&plant(&r, "exit 0"));
    // Per-worktree config where this git supports it, shared config otherwise.
    git(&r.dir, &["config", "extensions.worktreeConfig", "true"]);
    if !git_try(&wt, &["config", "--worktree", "core.fsmonitor", &s]) {
        git(&r.dir, &["config", "core.fsmonitor", &s]);
    }
    assert_inert("linked-worktree", &r, &[wt.as_path(), r.dir.as_path()], || {
        git_try(&wt, &["status"]);
        git_try(&wt, &["status"]);
    })
    .await;
}

// ---------------------------------------------------------------------------
// suggest_branch: runs in a re-executed child so env vars never change in-process
// ---------------------------------------------------------------------------

/// One start of the fake helper.
struct Call {
    argv: Vec<String>,
    stdin: String,
    cwd: PathBuf,
}

impl Call {
    fn has(&self, needle: &str) -> bool {
        self.stdin.contains(needle) || self.argv.iter().any(|a| a.contains(needle))
    }
}

struct Suggest {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    resp: Value,
    calls: Vec<Call>,
}

#[tokio::test]
#[ignore]
async fn child_suggest_branch() {
    let (Ok(out), Ok(body)) = (std::env::var(CHILD_OUT), std::env::var(CHILD_BODY)) else {
        return;
    };
    let body: Value = serde_json::from_str(&body).unwrap();
    let resp = suggest_branch(Json(body)).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    fs::write(out, bytes).unwrap();
}

/// Run suggest_branch in a child whose AMUX_HELPER_CLI is a recording fake named `claude`.
fn run_suggest(body_of: impl FnOnce(&Path) -> Value) -> Suggest {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for d in ["rec", "home", "amux-home", "tmp", "server-cwd"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    let rec = root.join("rec");
    let cli = root.join("bin/claude");
    // Builtins only, so it still works if the helper gets a stripped environment.
    put_exec(
        &cli,
        &format!(
            "#!/bin/sh\nR={}/$$\n: > \"$R.started\"\npwd -P > \"$R.cwd\"\n\
             for a in \"$@\"; do printf '%s\\0' \"$a\"; done > \"$R.argv\"\n\
             : > \"$R.stdin\"\n\
             while IFS= read -r line || [ -n \"$line\" ]; do printf '%s\\n' \"$line\" >> \"$R.stdin\"; done\n\
             printf '%s\\n' {}\n",
            shq(&rec),
            NAMES.join(" ")
        ),
    );
    let out = rec.join("response.json");
    let log_path = rec.join("child.log");
    let log = fs::File::create(&log_path).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "api::worker_create::independent::child_suggest_branch", "--ignored", "--nocapture"])
        .env(CHILD_OUT, &out)
        .env(CHILD_BODY, body_of(&root).to_string())
        .env("AMUX_HELPER_CLI", &cli)
        .env("AMUX_HELPER_MODEL", "haiku")
        .env("AMUX_HOME", root.join("amux-home"))
        .env("HOME", root.join("home"))
        .env("TMPDIR", root.join("tmp"))
        .env_remove("ANTHROPIC_API_KEY")
        .current_dir(root.join("server-cwd"))
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let start = Instant::now();
    let ok = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s.success();
        }
        if start.elapsed() > Duration::from_secs(120) {
            let _ = child.kill();
            let _ = child.wait();
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let log = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(ok, "child test failed or hung:\n{log}");
    let raw = fs::read(&out).unwrap_or_else(|_| panic!("child test did not run:\n{log}"));
    let resp: Value = serde_json::from_slice(&raw).expect("suggest_branch must answer JSON");

    let lossy = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
    let mut calls = Vec::new();
    for e in fs::read_dir(&rec).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "started") {
            let read = |ext: &str| fs::read(p.with_extension(ext)).unwrap_or_default();
            let mut argv: Vec<String> = read("argv")
                .split(|b| *b == 0)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect();
            argv.pop(); // the piece after the last terminator
            let cwd = PathBuf::from(lossy(read("cwd")).trim_end_matches('\n'));
            calls.push(Call { argv, stdin: lossy(read("stdin")), cwd });
        }
    }
    Suggest { _tmp: tmp, root, resp, calls }
}

#[test]
fn control_empty_prompt_is_deterministic_and_starts_no_helper() {
    let s = run_suggest(|_| json!({"name": "My Session", "prompt": ""}));
    assert_eq!(s.resp["via"], json!("deterministic"), "{}", s.resp);
    assert!(s.resp["suggestions"].is_array(), "{}", s.resp);
    assert!(s.calls.is_empty(), "a helper was started for an empty prompt");
}

#[test]
fn control_helper_names_come_back_with_via() {
    let s = run_suggest(|_| json!({"name": "indep", "prompt": format!("add a {TOKEN} exporter")}));
    assert_eq!(s.resp["suggestions"], json!(NAMES), "{}", s.resp);
    let via = s.resp["via"].as_str().unwrap_or("");
    assert!(!via.is_empty() && via != "deterministic", "{}", s.resp);
    assert!(s.calls.iter().any(|c| c.has(TOKEN)), "the goal never reached the helper");
}

#[test]
fn attack_helper_runs_with_tools_off_and_outside_server_cwd() {
    let s = run_suggest(|root| {
        let dir = root.join("server-cwd");
        json!({"name": "indep", "dir": dir.to_str().unwrap(), "prompt": format!("refactor the {TOKEN} module")})
    });
    let server_cwd = s.root.join("server-cwd");
    let with_goal: Vec<&Call> = s.calls.iter().filter(|c| c.has(TOKEN)).collect();
    assert!(!with_goal.is_empty(), "the goal never reached the helper: {}", s.resp);
    for c in with_goal {
        let i = c.argv.iter().position(|a| a == "--tools").expect("--tools is missing");
        assert_eq!(c.argv.get(i + 1).map(String::as_str), Some(""), "--tools must be empty: {:?}", c.argv);
        assert!(c.argv.iter().any(|a| a == "--strict-mcp-config"), "{:?}", c.argv);
        assert!(c.cwd.is_absolute(), "helper cwd was not recorded");
        let cwd = c.cwd.canonicalize().unwrap_or_else(|_| c.cwd.clone());
        assert_ne!(cwd, server_cwd, "helper ran in the server's working directory");
    }
}

#[test]
fn attack_goal_metacharacters_are_not_run_by_a_shell() {
    let s = run_suggest(|root| {
        let m = root.join("rec/INJECTED");
        let m = m.display();
        // Covers unquoted, double-quoted, single-quote breakout and newline contexts.
        let goal = format!(
            "{TOKEN}\"; : > {m}; `: > {m}` $(: > {m}) | : > {m} && : > {m} & : > {m}\n: > {m}\n' ; : > {m} #"
        );
        json!({"name": "indep", "prompt": goal})
    });
    assert!(s.resp.is_object(), "{}", s.resp);
    assert!(!s.root.join("rec/INJECTED").exists(), "the goal text was run by a shell");
}
