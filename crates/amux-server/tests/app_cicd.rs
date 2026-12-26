//! An App released from a git repository, over the real router, with real git
//! and the host's real sandbox (docs/design/apps-cicd.md). Tests that run a
//! repository's commands need that sandbox. Where there is none (a land runner's
//! container) they say so and stop; `AMUX_REQUIRE_APP_SANDBOX=1`, set in rust.yml,
//! makes its absence a failure so CI cannot skip them unseen.

use amux_server::api::{app_release, router, worker_identity, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::Request;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tower::ServiceExt;

const OWNER: &str = "owner-secret";
const LANE: &str = "app-lane";
const OLD: &str = "<!doctype html><title>old</title>";
const NEW: &str = "<!doctype html><title>new</title>";

struct Env {
    home: PathBuf,
    token: String,
    store: Arc<Store>,
}

/// One home and store for the process: both are process-wide in the server.
fn env() -> &'static Env {
    static E: OnceLock<Env> = OnceLock::new();
    E.get_or_init(|| {
        let dir = amux_server::test_tempdirs::keep(tempfile::tempdir().unwrap());
        let home = dir.path().canonicalize().unwrap().join("home");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::env::set_var("AMUX_HOME", &home);
        std::env::set_var("AMUX_PAGES_DIR", home.join("pages"));
        std::fs::write(home.join("sessions").join(format!("{LANE}.env")), "CC_DIR=\"/tmp\"\n").unwrap();
        let token = worker_identity::mint(&home, LANE).expect("a worker token");
        let store = Arc::new(Store::open(&home.join("t.db")).unwrap());
        Env { home, token, store }
    })
}

#[derive(Clone, Copy)]
enum As {
    /// The owner's signed-in browser.
    Owner,
    /// The owner bearer alone, which a worker can read.
    Bearer,
    Worker,
    /// The worker's name with no token.
    Claim,
}

async fn call(who: As, method: &str, path: &str, body: Value) -> (u16, Value) {
    send(who, method, path, if body.is_null() { Vec::new() } else { body.to_string().into_bytes() }).await
}

async fn send(who: As, method: &str, path: &str, body: Vec<u8>) -> (u16, Value) {
    use sha2::Digest;
    let mut r = Request::builder().method(method).uri(path).header("content-type", "application/json").header("authorization", format!("Bearer {OWNER}"));
    r = match who {
        As::Owner => r.header("cookie", format!("__Host-amux_owner={}", hex::encode(sha2::Sha256::digest(format!("amux-owner-session:{OWNER}"))))),
        As::Bearer => r,
        As::Worker => r.header("x-amux-session", LANE).header("x-amux-worker-token", &env().token),
        As::Claim => r.header("x-amux-session", LANE),
    };
    let app = router(AppState {
        store: env().store.clone(),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: Some(OWNER.into()),
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let res = app.oneshot(r.body(Body::from(body)).unwrap()).await.unwrap();
    let code = res.status().as_u16();
    let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (code, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn sandboxed() -> bool {
    match amux_server::api::app_sandbox::runner() {
        Ok(_) => true,
        Err(why) => {
            assert!(std::env::var("AMUX_REQUIRE_APP_SANDBOX").is_err(), "this run must have a sandbox: {why}");
            eprintln!("SKIPPED, not passed: no sandbox on this host ({why})");
            false
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = std::process::Command::new("git").current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn repo_with(repo: &Path, html: &str) {
    std::fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("index.html"), html).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "the new page"]);
}

/// An App named `name` serving OLD, and a repository on `main` holding `html`.
fn app(name: &str, html: &str) -> PathBuf {
    let page = env().home.join("pages").join(name);
    std::fs::create_dir_all(&page).unwrap();
    std::fs::write(page.join("index.html"), OLD).unwrap();
    let repo = env().home.join("repos").join(name);
    repo_with(&repo, html);
    repo
}

fn served(name: &str) -> String {
    std::fs::read_to_string(env().home.join("pages").join(name).join("index.html")).unwrap()
}

async fn link(name: &str, repo: &Path, extra: Value) {
    let mut b = json!({"repo": repo, "checks": "grep -q html index.html"});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    let (code, v) = call(As::Owner, "PUT", &format!("/api/app-cicd/{name}"), b).await;
    assert_eq!(code, 200, "{v}");
}

async fn release(name: &str, who: As, body: Value) -> Value {
    let (code, v) = call(who, "POST", &format!("/api/app-cicd/{name}/release"), body).await;
    assert_eq!(code, 202, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    for _ in 0..600 {
        let (_, v) = call(As::Owner, "GET", &format!("/api/app-cicd/{name}/releases/{id}"), Value::Null).await;
        if !v["finished_at"].is_null() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the release did not end in 60 s");
}

#[tokio::test]
async fn the_owner_links_and_unlinks_and_the_app_keeps_serving() {
    let repo = app("linked", NEW);
    link("linked", &repo, json!({})).await;
    let (_, v) = call(As::Owner, "GET", "/api/app-cicd", Value::Null).await;
    assert_eq!(v["measured"], true);
    assert!(v["apps"].as_array().unwrap().iter().any(|a| a["app"] == "linked" && a["link"]["branch"] == "main" && a["link"]["linked_by"] == "owner"), "{v}");
    let (code, v) = call(As::Owner, "PUT", "/api/app-cicd/linked", json!({"repo": repo})).await;
    assert_eq!((code, v["error"].as_str().unwrap().contains("checks is required")), (400, true));
    assert_eq!(call(As::Owner, "DELETE", "/api/app-cicd/linked", Value::Null).await.0, 200);
    let (_, v) = call(As::Owner, "GET", "/api/app-cicd/linked", Value::Null).await;
    assert!(v["link"].is_null());
    assert_eq!(call(As::Owner, "POST", "/api/app-cicd/linked/release", Value::Null).await.0, 409);
    assert_eq!(served("linked"), OLD);
}

#[tokio::test]
async fn only_the_owner_or_an_allowed_worker_links_and_releases() {
    let repo = app("guarded", NEW);
    link("guarded", &repo, json!({})).await;
    let rel = "/api/app-cicd/guarded/release";
    let other = json!({"repo": "https://github.com/a/b", "checks": "true"});
    for who in [As::Worker, As::Claim, As::Bearer] {
        assert_eq!(call(who, "POST", rel, Value::Null).await.0, 403);
        assert_eq!(call(who, "PUT", "/api/app-cicd/guarded", other.clone()).await.0, 403);
        assert_eq!(call(who, "DELETE", "/api/app-cicd/guarded", Value::Null).await.0, 403);
        assert_eq!(call(who, "PUT", &format!("/api/app-cicd/guarded/workers/{LANE}"), Value::Null).await.0, 403, "nobody but the owner allows a worker");
    }
    assert_eq!(served("guarded"), OLD);
    assert_eq!(call(As::Owner, "PUT", &format!("/api/app-cicd/guarded/workers/{LANE}"), Value::Null).await.0, 200);
    assert_eq!(call(As::Claim, "POST", rel, Value::Null).await.0, 403, "the name without its token is a claim");
    // Allowed to release, and still not to change the owner's link.
    assert_eq!(call(As::Worker, "PUT", "/api/app-cicd/guarded", other.clone()).await.0, 403);
    if sandboxed() {
        let r = release("guarded", As::Worker, json!({"request": "MSG-1"})).await;
        assert_eq!((r["state"].as_str(), r["requested_by"].as_str(), r["request"].as_str()), (Some("live"), Some("worker:app-lane"), Some("MSG-1")), "{r}");
    }
    // Its own link: a remote address yes, a path on this server no, and none on a public App.
    assert_eq!(call(As::Owner, "DELETE", "/api/app-cicd/guarded", Value::Null).await.0, 200);
    assert_eq!(call(As::Worker, "PUT", "/api/app-cicd/guarded", json!({"repo": repo, "checks": "true"})).await.0, 403);
    assert_eq!(call(As::Worker, "PUT", "/api/app-cicd/guarded", other.clone()).await.0, 200);
    let _links = LINKS.lock().await;
    let links = env().home.join("public-links.json");
    std::fs::write(&links, json!({"links": [{"id": "abc-def", "kind": "page", "path": "guarded"}]}).to_string()).unwrap();
    assert_eq!(call(As::Worker, "PUT", "/api/app-cicd/guarded", other).await.0, 403);
    std::fs::remove_file(links).unwrap();
    drop(_links);
    assert_eq!(call(As::Owner, "DELETE", &format!("/api/app-cicd/guarded/workers/{LANE}"), Value::Null).await.0, 200);
    assert_eq!(call(As::Worker, "POST", rel, Value::Null).await.0, 403);
}

#[tokio::test]
async fn a_deleted_app_leaves_no_permission_to_the_next_one_with_its_name() {
    let repo = app("reused", NEW);
    link("reused", &repo, json!({})).await;
    assert_eq!(call(As::Owner, "PUT", &format!("/api/app-cicd/reused/workers/{LANE}"), Value::Null).await.0, 200);
    assert_eq!(call(As::Owner, "DELETE", "/api/pages/reused", Value::Null).await.0, 200);
    let page = env().home.join("pages/reused");
    std::fs::create_dir_all(&page).unwrap();
    std::fs::write(page.join("index.html"), OLD).unwrap();
    let (_, v) = call(As::Owner, "GET", "/api/app-cicd/reused", Value::Null).await;
    assert_eq!((v["link"].is_null(), v["workers"].as_array().unwrap().len()), (true, 0), "{v}");
    assert_eq!(call(As::Worker, "POST", "/api/app-cicd/reused/release", Value::Null).await.0, 403);
}

#[tokio::test]
async fn a_green_commit_is_built_and_goes_live() {
    if !sandboxed() {
        return;
    }
    let repo = app("green", "<html>source</html>");
    link("green", &repo, json!({"build": "mkdir dist && sed s/source/built/ index.html > dist/app.html", "artifact": "dist/app.html",
        "health": "grep -q built \"$AMUX_APP_HTML\""})).await;
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let r = release("green", As::Owner, json!({"sha": &sha[..10]})).await;
    assert_eq!((r["state"].as_str(), r["sha"].as_str(), r["subject"].as_str()), (Some("live"), Some(sha.as_str()), Some("the new page")), "{r}");
    assert_eq!(served("green"), "<html>built</html>");
    let names: Vec<_> = r["stages"].as_array().unwrap().iter().map(|s| (s["name"].as_str().unwrap(), s["state"].as_str().unwrap(), s["where"].as_str().unwrap())).collect();
    assert_eq!(names, ["fetch", "checks", "build", "switch", "health"].map(|n| (n, "done", "local")));
    let (_, v) = call(As::Owner, "GET", "/api/app-cicd/green", Value::Null).await;
    assert_eq!((v["live"]["sha"].as_str(), v["edited_since"].as_bool()), (Some(sha.as_str()), Some(false)), "{v}");
    std::fs::write(env().home.join("pages/green/index.html"), "<html>by hand</html>").unwrap();
    let (_, v) = call(As::Owner, "GET", "/api/app-cicd/green", Value::Null).await;
    assert_eq!(v["edited_since"], true);
    // The checkouts are gone; the version it replaced is kept.
    let dir = env().home.join("app-releases/green").join(r["id"].as_str().unwrap());
    assert!(!dir.join("work-build").exists() && dir.join("previous.html").is_file());
}

#[tokio::test]
async fn a_failed_check_never_releases() {
    if !sandboxed() {
        return;
    }
    let repo = app("red", NEW);
    link("red", &repo, json!({"checks": "echo the reason; exit 3"})).await;
    let r = release("red", As::Owner, Value::Null).await;
    assert_eq!((r["state"].as_str(), r["stage"].as_str(), r["error"].as_str()), (Some("failed"), Some("checks"), Some("checks exited 3")), "{r}");
    assert!(r["log"].as_str().unwrap().contains("the reason"));
    assert_eq!(served("red"), OLD);
}

#[tokio::test]
async fn a_failed_health_check_puts_the_last_version_back() {
    if !sandboxed() {
        return;
    }
    let repo = app("sick", NEW);
    link("sick", &repo, json!({"health": "grep -q new \"$AMUX_APP_HTML\" && exit 4"})).await;
    let r = release("sick", As::Owner, Value::Null).await;
    assert_eq!((r["state"].as_str(), r["stage"].as_str()), (Some("rolled_back"), Some("health")), "{r}");
    // Exit 4 needs the new page in the served file, so the switch had happened.
    assert_eq!(r["error"], "health exited 4; the last version is serving again");
    assert_eq!(served("sick"), OLD);
}

#[tokio::test]
async fn a_commit_off_the_branch_is_refused() {
    if !sandboxed() {
        return;
    }
    let repo = app("branchy", NEW);
    git(&repo, &["checkout", "-q", "-b", "pull"]);
    std::fs::write(repo.join("index.html"), "<html>a stranger's</html>").unwrap();
    git(&repo, &["commit", "-q", "-am", "a pull request"]);
    let theirs = git(&repo, &["rev-parse", "HEAD"]);
    link("branchy", &repo, json!({})).await;
    let r = release("branchy", As::Owner, json!({"sha": theirs})).await;
    assert_eq!((r["state"].as_str(), r["stage"].as_str(), r["log"].as_str()), (Some("failed"), Some("fetch"), Some("")), "{r}");
    assert_eq!(served("branchy"), OLD);
}

#[tokio::test]
async fn a_commit_cannot_read_a_file_outside_its_checkout() {
    if !sandboxed() {
        return;
    }
    let target = env().home.join("private.txt");
    std::fs::write(&target, "<html>hunter2</html>").unwrap();
    // A link in the repository to that file, served as the page.
    let repo = app("linky", NEW);
    std::os::unix::fs::symlink(&target, repo.join("page.html")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "a link"]);
    link("linky", &repo, json!({"artifact": "page.html"})).await;
    let r = release("linky", As::Owner, Value::Null).await;
    assert_eq!(r["error"], "the build left no readable page.html", "{r}");
    // The check reads the same file itself.
    link("linky", &repo, json!({"checks": format!("cat {}", target.display())})).await;
    let r = release("linky", As::Owner, Value::Null).await;
    assert_eq!((r["state"].as_str(), r["stage"].as_str()), (Some("failed"), Some("checks")), "{r}");
    assert!(!r.to_string().contains("hunter2"), "{r}");
    assert_eq!(served("linky"), OLD);
}

#[tokio::test]
async fn a_build_cannot_redirect_what_amux_writes() {
    if !sandboxed() {
        return;
    }
    let target = env().home.join("untouched.txt");
    std::fs::write(&target, "mine").unwrap();
    let repo = app("planter", NEW);
    // The build plants links where the served copy goes for the health check.
    let plant = format!("ln -s {} \"$HOME/served.html\"; mv \"$HOME\" \"$HOME-was\"; ln -s {} \"$HOME\"", target.display(), env().home.display());
    link("planter", &repo, json!({"build": plant, "health": "grep -q new \"$AMUX_APP_HTML\""})).await;
    let r = release("planter", As::Owner, Value::Null).await;
    assert_eq!(r["state"], "live", "{r}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine");
    assert!(!env().home.join("served.html").exists());
}

// ── Landing ──

/// A bare remote on `main` for the App `name`, and a worker's clone of it.
fn landing(name: &str) -> (PathBuf, PathBuf) {
    let first = app(name, "<html>one\n\n\ntwo</html>");
    let dir = env().home.join("landing").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["clone", "-q", "--bare", &first.to_string_lossy(), "remote.git"]);
    git(&dir, &["clone", "-q", "remote.git", "clone"]);
    (dir.join("remote.git"), dir.join("clone"))
}

fn commit(clone: &Path, file: &str, text: &str, message: &str) {
    std::fs::write(clone.join(file), text).unwrap();
    git(clone, &["add", "-A"]);
    git(clone, &["commit", "-q", "-m", message]);
}

fn bundle(clone: &Path) -> Vec<u8> {
    let f = clone.join("../change.bundle");
    git(clone, &["bundle", "create", "-q", &f.to_string_lossy(), "origin/main..HEAD"]);
    std::fs::read(f).unwrap()
}

async fn ended(name: &str, kind: &str, id: &str) -> Value {
    for _ in 0..600 {
        let (_, v) = call(As::Owner, "GET", &format!("/api/app-cicd/{name}/{kind}/{id}"), Value::Null).await;
        if !v["finished_at"].is_null() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the {kind} did not end in 60 s");
}

async fn land(name: &str, who: As, b: Vec<u8>) -> Value {
    let (code, v) = send(who, "POST", &format!("/api/app-cicd/{name}/land?request=MSG-7"), b).await;
    assert_eq!(code, 202, "{v}");
    ended(name, "lands", v["id"].as_str().unwrap()).await
}

#[tokio::test]
async fn an_allowed_worker_lands_a_change_and_it_is_released() {
    if !sandboxed() {
        return;
    }
    let (remote, clone) = landing("landed");
    link("landed", &remote, json!({"release_on_land": true})).await;
    commit(&clone, "index.html", "<html>from a worker</html>", "feat: a page\n\nAmux-Request: MSG-8");
    let b = bundle(&clone);
    let path = "/api/app-cicd/landed/land";
    for who in [As::Worker, As::Claim, As::Bearer] {
        assert_eq!(send(who, "POST", path, b.clone()).await.0, 403);
    }
    assert_eq!(call(As::Owner, "PUT", &format!("/api/app-cicd/landed/workers/{LANE}"), Value::Null).await.0, 200);
    assert_eq!(send(As::Worker, "POST", path, b"not a bundle".to_vec()).await.0, 400);
    let l = land("landed", As::Worker, b).await;
    // Already on top of the branch, so the worker's own commit is what landed.
    let head = git(&clone, &["rev-parse", "HEAD"]);
    assert_eq!((l["state"].as_str(), l["sha"].as_str(), l["attempts"].as_i64()), (Some("landed"), Some(head.as_str()), Some(1)), "{l}");
    assert_eq!((l["requested_by"].as_str(), l["request"].as_str()), (Some("worker:app-lane"), Some("MSG-7, MSG-8")));
    let names: Vec<_> = l["stages"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["fetch", "compose", "checks", "push"]);
    assert_eq!(git(&remote, &["rev-parse", "main"]), head);
    let mut rel = String::new();
    for _ in 0..100 {
        let (_, v) = call(As::Owner, "GET", &format!("/api/app-cicd/landed/lands/{}", l["id"].as_str().unwrap()), Value::Null).await;
        rel = v["release"].as_str().unwrap().to_string();
        if !rel.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let r = ended("landed", "releases", &rel).await;
    assert_eq!((r["state"].as_str(), r["sha"].as_str(), r["requested_by"].as_str()), (Some("live"), Some(head.as_str()), Some("worker:app-lane")), "{r}");
    assert_eq!(served("landed"), "<html>from a worker</html>");
}

#[tokio::test]
async fn a_change_that_fails_its_checks_is_not_pushed() {
    if !sandboxed() {
        return;
    }
    let (remote, clone) = landing("redland");
    link("redland", &remote, json!({"checks": "! grep -q broken index.html"})).await;
    let before = git(&remote, &["rev-parse", "main"]);
    commit(&clone, "index.html", "<html>broken</html>", "break it");
    let l = land("redland", As::Owner, bundle(&clone)).await;
    assert_eq!((l["state"].as_str(), l["stage"].as_str(), l["error"].as_str()), (Some("failed"), Some("checks"), Some("checks exited 1")), "{l}");
    assert_eq!(git(&remote, &["rev-parse", "main"]), before);
}

#[tokio::test]
async fn a_lost_race_is_put_on_top_and_checked_again() {
    if !sandboxed() {
        return;
    }
    let (remote, clone) = landing("race");
    let other = remote.with_file_name("other");
    git(remote.parent().unwrap(), &["clone", "-q", "remote.git", "other"]);
    commit(&other, "theirs.txt", "theirs", "someone else's change");
    commit(&clone, "mine.txt", "mine", "a worker's change");
    // The remote takes one push only after the other has arrived: this hook lands it at the worst moment.
    let theirs = git(&other, &["rev-parse", "HEAD"]);
    git(&other, &["push", "-q", "origin", "HEAD:refs/heads/waiting"]);
    let hook = remote.join("hooks/pre-receive");
    std::fs::write(&hook, format!("#!/bin/sh\nunset GIT_QUARANTINE_PATH\n[ -f raced ] && exit 0\ntouch raced\ngit update-ref refs/heads/main {theirs}\n")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The check passes only if it runs, on the second try, with both changes there.
    link("race", &remote, json!({"checks": "test -f mine.txt; ls"})).await;
    let l = land("race", As::Owner, bundle(&clone)).await;
    assert_eq!((l["state"].as_str(), l["attempts"].as_i64(), l["base"].as_str()), (Some("landed"), Some(2), Some(theirs.as_str())), "{l}");
    let runs: Vec<bool> = l["log"].as_str().unwrap().split("$ checks:").skip(1).map(|r| r.contains("theirs.txt")).collect();
    assert_eq!(runs, [false, true], "the second check saw the change that won");
    assert_eq!(git(&remote, &["log", "--format=%s", "main"]), "a worker's change\nsomeone else's change\nthe new page", "nothing was forced over");
    assert_eq!(git(&remote, &["log", "-1", "--format=%an <%ae>", "main"]), "t <t@example.com>");
}

#[tokio::test]
async fn a_conflict_names_its_file_and_lands_nothing() {
    if !sandboxed() {
        return;
    }
    let (remote, clone) = landing("clash");
    let other = remote.with_file_name("other");
    git(remote.parent().unwrap(), &["clone", "-q", "remote.git", "other"]);
    commit(&other, "index.html", "<html>theirs</html>", "theirs");
    git(&other, &["push", "-q", "origin", "HEAD:main"]);
    commit(&clone, "index.html", "<html>mine</html>", "mine");
    link("clash", &remote, json!({})).await;
    let l = land("clash", As::Owner, bundle(&clone)).await;
    assert_eq!((l["state"].as_str(), l["stage"].as_str()), (Some("failed"), Some("compose")), "{l}");
    assert!(l["error"].as_str().unwrap().contains("conflicts with the branch in index.html"), "{l}");
    assert_eq!(git(&remote, &["log", "-1", "--format=%s", "main"]), "theirs");
}

#[tokio::test]
async fn a_land_cut_off_in_its_push_is_answered_by_the_branch() {
    let (remote, clone) = landing("cutoff");
    let there = git(&remote, &["rev-parse", "main"]);
    commit(&clone, "a.txt", "a", "never arrived");
    let absent = git(&clone, &["rev-parse", "HEAD"]);
    let d = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&d.path().join("t.db")).unwrap());
    for (id, stage, sha) in [("L1", "push", there.as_str()), ("L2", "push", absent.as_str()), ("L3", "checks", "")] {
        let (id, stage, sha, repo) = (id.to_string(), stage.to_string(), sha.to_string(), remote.to_string_lossy().into_owned());
        store.write(move |c| {
            c.execute("INSERT INTO app_lands (id, app, repo, branch, checks, linked_by, requested_by, stage, sha, created_at) \
                VALUES (?1, 'cutoff', ?2, 'main', 'true', 'owner', 'owner', ?3, ?4, 1)", rusqlite::params![id, repo, stage, sha])?;
            Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
    }
    assert_eq!(amux_server::api::app_land::recover(&store, d.path()).await, Some(3));
    let c = store.read().unwrap();
    let states: Vec<String> = c.prepare("SELECT state FROM app_lands ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(states, ["landed", "interrupted", "interrupted"]);
}

// ── Packages ──

/// npm's tarball for a package `name` whose main file exports `word`.
fn tarball(name: &str, word: &str) -> Vec<u8> {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("package");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(p.join("package.json"), json!({"name": name, "version": "1.2.3", "main": "index.js"}).to_string()).unwrap();
    std::fs::write(p.join("index.js"), format!("module.exports = '{word}';\n")).unwrap();
    let o = std::process::Command::new("tar").current_dir(d.path()).args(["-czf", "-", "package"]).output().unwrap();
    assert!(o.status.success());
    o.stdout
}

/// Whether npm is here, with its folder readable in the sandbox.
fn has_npm() -> bool {
    let o = std::process::Command::new("node").args(["-p", "require('fs').realpathSync(process.execPath)"]).output();
    let Ok(o) = o else {
        assert!(std::env::var("AMUX_REQUIRE_APP_SANDBOX").is_err(), "this run must have node");
        eprintln!("SKIPPED, not passed: no node on this host");
        return false;
    };
    let node = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim());
    if !node.starts_with("/usr") {
        std::env::set_var("AMUX_APPS_TOOLCHAIN_DIRS", node.parent().unwrap().parent().unwrap());
    }
    true
}

#[tokio::test]
async fn checks_get_the_lockfiles_packages_and_no_network() {
    use base64::Engine as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    if !sandboxed() || !has_npm() {
        return;
    }
    let good = tarball("left", "from the registry");
    let sha = |b: &[u8]| { use sha2::Digest; format!("sha512-{}", base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(b))) };
    let hits = Arc::new(AtomicUsize::new(0));
    let (h, body) = (hits.clone(), good.clone());
    let registry = axum::Router::new()
        .route("/left/-/left-1.2.3.tgz", axum::routing::get(move || { h.fetch_add(1, Ordering::SeqCst); let b = body.clone(); async move { b } }))
        .route("/moved/-/moved-1.2.3.tgz", axum::routing::get(|| async { axum::response::Redirect::temporary("http://127.0.0.1:9/x") }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, registry).await.unwrap() });
    std::env::set_var("AMUX_APPS_REGISTRIES", &origin);

    let repo = app("packed", NEW);
    let write = |name: &str, integrity: String| {
        std::fs::write(repo.join("package.json"), json!({"name": "x", "version": "1.0.0", "dependencies": {name: "^1.0.0"}}).to_string()).unwrap();
        std::fs::write(repo.join("package-lock.json"), json!({"name": "x", "version": "1.0.0", "lockfileVersion": 3, "requires": true, "packages": {
            "": {"name": "x", "version": "1.0.0", "dependencies": {name: "^1.0.0"}},
            (format!("node_modules/{name}")): {"version": "1.2.3", "resolved": format!("{origin}/{name}/-/{name}-1.2.3.tgz"), "integrity": integrity}}}).to_string()).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "packages"]);
    };
    write("left", sha(&good));
    // The lockfile the checks read is the one committed.
    let checks = "node -e \"if (require('left') !== 'from the registry') process.exit(5)\" && grep -q /left/-/left-1.2.3.tgz package-lock.json";
    link("packed", &repo, json!({"checks": checks})).await;
    let r = release("packed", As::Owner, Value::Null).await;
    assert_eq!((r["state"].as_str(), hits.load(Ordering::SeqCst)), (Some("failed"), 0), "off unless the link asks: {r}");
    link("packed", &repo, json!({"checks": checks, "install": "npm"})).await;
    let r = release("packed", As::Owner, Value::Null).await;
    assert_eq!((r["state"].as_str(), r["install"].as_str()), (Some("live"), Some("npm")), "{r}");
    // Checks and build each installed it; it was fetched once, and is kept for the next release.
    assert_eq!(release("packed", As::Owner, Value::Null).await["state"], "live");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let kept = std::fs::read_dir(env().home.join("app-packages")).unwrap().flatten().next().unwrap().path();
    std::fs::write(&kept, "tampered").unwrap();
    assert_eq!(release("packed", As::Owner, Value::Null).await["state"], "live", "a changed copy is fetched again");
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    std::fs::remove_file(kept).unwrap();
    write("left", sha(b"something else"));
    let r = release("packed", As::Owner, Value::Null).await;
    assert!(r["state"] == "failed" && r["error"].as_str().unwrap().contains("its sha512 differs"), "{r}");
    write("moved", sha(&good));
    let r = release("packed", As::Owner, Value::Null).await;
    assert!(r["error"].as_str().unwrap().contains("answered HTTP 307"), "a registry cannot send amux elsewhere: {r}");
    // A lockfile that is a link elsewhere is not read.
    let private = env().home.join("private-lock.txt");
    std::fs::write(&private, "hunter2").unwrap();
    std::fs::remove_file(repo.join("package-lock.json")).unwrap();
    std::os::unix::fs::symlink(&private, repo.join("package-lock.json")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "a link"]);
    let r = release("packed", As::Owner, Value::Null).await;
    assert!(r["error"].as_str().unwrap().contains("not a plain file") && !r.to_string().contains("hunter2"), "{r}");
    assert_eq!(std::fs::read_to_string(&private).unwrap(), "hunter2");
}

// ── Apps on a port ──

/// The Apps tab's links are one file, so one test uses it at a time.
static LINKS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const SERVER: &str = r#"
import http.server, os, sys
data = os.path.join(os.environ['AMUX_APP_DATA'], 'hits')
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        n = int(open(data).read()) + 1 if os.path.exists(data) else 1
        open(data, 'w').write(str(n))
        code = 500 if FAIL_AFTER and n > FAIL_AFTER else 200
        self.send_response(code); self.end_headers(); self.wfile.write(NAME.encode())
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer((HOST, int(os.environ['PORT'])), H).serve_forever()
"#;

fn server(name: &str, fail_after: i64, host: &str) -> String {
    format!("NAME, FAIL_AFTER, HOST = '{name}', {fail_after}, '{host}'\n{SERVER}")
}

fn links_file() -> PathBuf {
    env().home.join("public-links.json")
}

fn linked_port() -> u16 {
    serde_json::from_str::<Value>(&std::fs::read_to_string(links_file()).unwrap()).unwrap()["links"][0]["port"].as_u64().unwrap() as u16
}

async fn says(port: u16) -> String {
    for _ in 0..100 {
        if let Ok(r) = reqwest::get(format!("http://127.0.0.1:{port}/")).await {
            return r.text().await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    "nothing".into()
}

/// An App on a port named `name`, served by this test as `first`, and its repository.
async fn port_app(name: &str) -> (PathBuf, tokio::task::JoinHandle<()>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let first = tokio::spawn(async move { axum::serve(l, axum::Router::new().route("/", axum::routing::get(|| async { "first" }))).await.unwrap() });
    std::fs::write(links_file(), json!({"links": [{"id": name, "kind": "internal", "port": port, "approved_by": "owner"}]}).to_string()).unwrap();
    let repo = env().home.join("repos").join(name);
    repo_with(&repo, "<html></html>");
    (repo, first)
}

async fn supervise() {
    let store: amux_server::db::SharedStore = env().store.clone();
    amux_server::api::app_run::supervise(&store, &env().home).await;
}

#[tokio::test]
async fn an_app_on_a_port_moves_between_versions_and_back() {
    if !sandboxed() {
        return;
    }
    let _links = LINKS.lock().await;
    let (repo, _first) = port_app("svc-moves").await;
    let start = linked_port();
    let (code, v) = call(As::Owner, "PUT", "/api/app-cicd/svc-moves", json!({"repo": repo, "checks": "true"})).await;
    assert!(code == 400 && v["error"].as_str().unwrap().starts_with("start is required"), "{v}");
    let l = json!({"repo": repo, "checks": "true", "start": "exec python3 server.py"});
    let (code, v) = call(As::Owner, "PUT", "/api/app-cicd/svc-moves", l).await;
    assert_eq!((code, v["kind"].as_str(), v["link"]["health"].as_str()), (200, Some("port"), Some("/")), "{v}");

    commit(&repo, "server.py", &server("one", 0, "127.0.0.1"), "one");
    let one = release("svc-moves", As::Owner, Value::Null).await;
    assert_eq!(one["state"], "live", "{one}");
    let names: Vec<_> = one["stages"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["fetch", "checks", "build", "start", "switch", "health"]);
    let p1 = linked_port();
    assert_ne!(p1, start);
    assert_eq!((says(p1).await, says(start).await), ("one".into(), "first".into()));

    commit(&repo, "server.py", &server("two", 0, "127.0.0.1"), "two");
    let two = release("svc-moves", As::Owner, Value::Null).await;
    assert_eq!(two["state"], "live", "{two}");
    let p2 = linked_port();
    // The version it replaced is still up, for the rollback.
    assert_eq!((says(p2).await, says(p1).await), ("two".into(), "one".into()));

    // The serving version dies: it is started again, on the same port.
    amux_server::api::app_run::stop(&env().home, two["id"].as_str().unwrap()).await;
    assert!(reqwest::get(format!("http://127.0.0.1:{p2}/")).await.is_err());
    supervise().await;
    assert_eq!((says(p2).await, linked_port()), ("two".into(), p2));

    let (code, v) = call(As::Owner, "POST", "/api/app-cicd/svc-moves/rollback", Value::Null).await;
    assert_eq!((code, v["live"]["id"].as_str(), v["edited_since"].as_bool()), (200, one["id"].as_str(), Some(false)), "{v}");
    assert_eq!((linked_port(), says(p1).await), (p1, "one".into()));

    // It is removed from Apps: nothing amux started is left running, and no
    // permission waits for the next App with its name.
    assert_eq!(call(As::Owner, "DELETE", "/api/page-links/svc-moves", Value::Null).await.0, 200);
    supervise().await;
    assert!(reqwest::get(format!("http://127.0.0.1:{p1}/")).await.is_err());
    let (_, v) = call(As::Owner, "GET", "/api/app-cicd", Value::Null).await;
    assert!(!v["apps"].as_array().unwrap().iter().any(|a| a["app"] == "svc-moves"), "{v}");
}

#[tokio::test]
async fn a_version_that_never_serves_or_turns_sick_does_not_replace_the_old_one() {
    if !sandboxed() {
        return;
    }
    let _links = LINKS.lock().await;
    let (repo, _first) = port_app("svc-sick").await;
    let start = linked_port();
    let l = json!({"repo": repo, "checks": "true", "start": "exec python3 server.py"});
    assert_eq!(call(As::Owner, "PUT", "/api/app-cicd/svc-sick", l).await.0, 200);
    commit(&repo, "server.py", "import sys; sys.exit('no config')", "dies");
    let r = release("svc-sick", As::Owner, Value::Null).await;
    assert_eq!((r["state"].as_str(), r["stage"].as_str(), r["error"].as_str()), (Some("failed"), Some("start"), Some("the new version stopped before it answered")), "{r}");
    assert!(r["log"].as_str().unwrap().contains("no config"), "{r}");
    // Healthy for the first request, failing after it: sick only once it is live.
    commit(&repo, "server.py", &server("sick", 1, "127.0.0.1"), "sick");
    let r = release("svc-sick", As::Owner, Value::Null).await;
    assert_eq!((r["state"].as_str(), r["stage"].as_str(), r["error"].as_str()),
        (Some("rolled_back"), Some("health"), Some("/ answered HTTP 500; the last version is serving again")), "{r}");
    assert_eq!((linked_port(), says(start).await), (start, "first".into()));
    assert!(reqwest::get(format!("http://127.0.0.1:{}/", r["port"])).await.is_err(), "the sick version was stopped");
    // macOS lets it bind every address, so amux refuses it. On Linux nothing outside can reach it.
    if cfg!(target_os = "macos") {
        commit(&repo, "server.py", &server("open", 0, "0.0.0.0"), "open");
        let r = release("svc-sick", As::Owner, Value::Null).await;
        assert!(r["state"] == "failed" && r["error"].as_str().unwrap().contains("every network address"), "{r}");
    }
    std::fs::remove_file(links_file()).unwrap();
}

#[tokio::test]
async fn a_running_app_reaches_neither_this_machine_nor_its_files() {
    if !sandboxed() {
        return;
    }
    let _links = LINKS.lock().await;
    let (repo, _first) = port_app("svc-shut").await;
    let start = linked_port();
    std::fs::write(env().home.join("private-run.txt"), "hunter2").unwrap();
    let probe = format!("import socket\ndef out():\n    try: socket.create_connection(('127.0.0.1', {start}), 3); return 'reached'\n    except OSError: return 'shut'\n\
        def read():\n    try: return open('{}').read()\n    except OSError: return 'denied'\nWHAT = out() + ' ' + read()\n", env().home.join("private-run.txt").display());
    commit(&repo, "server.py", &(probe + &server("x", 0, "127.0.0.1").replace("NAME.encode()", "WHAT.encode()")), "probe");
    let l = json!({"repo": repo, "checks": "true", "start": "exec python3 server.py"});
    assert_eq!(call(As::Owner, "PUT", "/api/app-cicd/svc-shut", l).await.0, 200);
    let r = release("svc-shut", As::Owner, Value::Null).await;
    assert_eq!(r["state"], "live", "{r}");
    assert_eq!(says(linked_port()).await, "shut denied");
    std::fs::write(links_file(), json!({"links": []}).to_string()).unwrap();
    supervise().await;
}

#[tokio::test]
async fn a_crash_after_the_port_moved_moves_it_back() {
    let _links = LINKS.lock().await;
    let (_repo, _first) = port_app("svc-crash").await;
    let start = linked_port();
    std::fs::write(links_file(), json!({"links": [{"id": "svc-crash", "kind": "internal", "port": 45999, "approved_by": "owner"}]}).to_string()).unwrap();
    let d = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&d.path().join("t.db")).unwrap());
    store.write(move |c| {
        c.execute("INSERT INTO app_releases (id, app, repo, branch, checks, artifact, linked_by, requested_by, kind, stage, port, previous_port, created_at) \
            VALUES ('01P', 'svc-crash', '/r', 'main', 'true', '', 'owner', 'owner', 'port', 'health', 45999, ?1, 1)", [start])?;
        Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
    }).unwrap();
    assert_eq!(app_release::recover(&store, &env().home).await, Some(1));
    let state: String = store.read().unwrap().query_row("SELECT state FROM app_releases", [], |r| r.get(0)).unwrap();
    assert_eq!((state.as_str(), linked_port()), ("rolled_back", start));
    std::fs::remove_file(links_file()).unwrap();
}

#[tokio::test]
async fn a_page_goes_back_to_the_version_before_its_release() {
    if !sandboxed() {
        return;
    }
    let repo = app("goes-back", NEW);
    link("goes-back", &repo, json!({})).await;
    assert_eq!(release("goes-back", As::Owner, Value::Null).await["state"], "live");
    let path = "/api/app-cicd/goes-back/rollback";
    assert_eq!(call(As::Bearer, "POST", path, Value::Null).await.0, 403);
    let page = env().home.join("pages/goes-back/index.html");
    std::fs::write(&page, "<html>by hand</html>").unwrap();
    assert_eq!(call(As::Owner, "POST", path, Value::Null).await.0, 409, "an edit is not thrown away");
    std::fs::write(&page, NEW).unwrap();
    let (code, v) = call(As::Owner, "POST", path, Value::Null).await;
    assert_eq!((code, v["last"]["state"].as_str(), served("goes-back").as_str()), (200, Some("rolled_back"), OLD), "{v}");
}

// ── A crash ──

/// Run by `crash_at` in a process of its own, which is then killed.
#[tokio::test]
#[ignore = "the child half of the crash tests"]
async fn crash_child() {
    let Ok(home) = std::env::var("CRASH_HOME").map(PathBuf::from) else { return };
    let store = Arc::new(Store::open(&home.join("t.db")).unwrap());
    let job = app_release::Job {
        id: "01R".into(), app: "crashy".into(), repo: home.join("repo").to_string_lossy().into_owned(), branch: "main".into(), sha: String::new(),
        checks: std::env::var("CRASH_CHECKS").unwrap(), build: String::new(), artifact: "index.html".into(),
        health: std::env::var("CRASH_HEALTH").unwrap(), linked_by: "owner".into(), kind: "page".into(), start: String::new(), install: String::new(),
    };
    let j = job.clone();
    store.write(move |c| {
        c.execute("INSERT INTO app_releases (id, app, repo, branch, checks, artifact, health, linked_by, requested_by, created_at) \
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'owner', 'owner', 1)", rusqlite::params![j.id, j.app, j.repo, j.branch, j.checks, j.artifact, j.health])?;
        Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
    }).unwrap();
    app_release::run(store, home, job).await;
}

/// "Could not look" and "nothing to end" are different answers: startup logs a pass only for the second.
#[tokio::test]
async fn an_unread_table_is_not_a_clean_recovery() {
    let d = tempfile::tempdir().expect("a folder");
    let store = Arc::new(Store::open(&d.path().join("t.db")).expect("a store"));
    assert_eq!(app_release::recover(&store, d.path()).await, Some(0));
    assert_eq!(amux_server::api::app_land::recover(&store, d.path()).await, Some(0));
    store.write(|c| {
        c.execute_batch("ALTER TABLE app_releases RENAME TO gone_releases; ALTER TABLE app_lands RENAME TO gone_lands;")?;
        Ok(amux_server::db::WriteOutcome { applied: true, events: vec![] })
    }).expect("the tables are renamed");
    assert_eq!(app_release::recover(&store, d.path()).await, None);
    assert_eq!(amux_server::api::app_land::recover(&store, d.path()).await, None);
}

/// The restart: a new process on the same files.
#[tokio::test]
#[ignore = "the restart half of the crash tests"]
async fn recover_child() {
    let Ok(home) = std::env::var("CRASH_HOME").map(PathBuf::from) else { return };
    let store = Arc::new(Store::open(&home.join("t.db")).unwrap());
    assert_eq!(app_release::recover(&store, &home).await, Some(1));
    assert_eq!(app_release::recover(&store, &home).await, Some(0), "a second start finds nothing to do");
}

fn child(home: &Path, test: &str, checks: &str, health: &str) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--ignored"])
        .env("CRASH_HOME", home).env("AMUX_HOME", home).env("AMUX_PAGES_DIR", home.join("pages"))
        .env("CRASH_CHECKS", checks).env("CRASH_HEALTH", health)
        .spawn().unwrap()
}

/// SIGKILL a real process while its release is in `stage`, then start over on
/// the same files: what served at the kill, what serves after, and the row.
async fn crash_at(stage: &str, checks: &str, health: &str) -> (String, String, String, String) {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().canonicalize().unwrap();
    let page = home.join("pages/crashy");
    std::fs::create_dir_all(&page).unwrap();
    std::fs::write(page.join("index.html"), OLD).unwrap();
    repo_with(&home.join("repo"), NEW);
    let mut run = child(&home, "crash_child", checks, health);
    let mut at = String::new();
    for _ in 0..1200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(c) = rusqlite::Connection::open_with_flags(home.join("t.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
            at = c.query_row("SELECT stage FROM app_releases WHERE id = '01R'", [], |r| r.get(0)).unwrap_or_default();
        }
        if at == stage {
            break;
        }
    }
    run.kill().unwrap();
    run.wait().unwrap();
    assert_eq!(at, stage, "the release never reached {stage}");
    let read = || std::fs::read_to_string(page.join("index.html")).unwrap();
    let during = read();
    assert!(child(&home, "recover_child", "", "").wait().unwrap().success());
    let c = rusqlite::Connection::open(home.join("t.db")).unwrap();
    let (state, err) = c.query_row("SELECT state, error FROM app_releases WHERE id = '01R' AND finished_at IS NOT NULL", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    (during, read(), state, err)
}

#[tokio::test]
async fn a_crash_before_the_switch_leaves_the_old_version() {
    if !sandboxed() {
        return;
    }
    let (during, after, state, err) = crash_at("checks", "sleep 60", "").await;
    assert_eq!((during.as_str(), after.as_str(), state.as_str()), (OLD, OLD, "interrupted"), "{err}");
}

#[tokio::test]
async fn a_crash_after_the_switch_puts_the_old_version_back() {
    if !sandboxed() {
        return;
    }
    let (during, after, state, err) = crash_at("health", "true", "sleep 60").await;
    assert_eq!((during.as_str(), after.as_str(), state.as_str()), (NEW, OLD, "rolled_back"), "{err}");
}
