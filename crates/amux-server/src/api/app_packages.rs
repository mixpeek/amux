//! Packages for an App's checks and build, with no network in the sandbox
//! (docs/design/apps-cicd.md, "Packages"). Off unless the link asks for it.
//!
//! The lockfile is a list of files and their hashes, so amux can fetch them
//! without running anything: it reads `package-lock.json` from the commit,
//! downloads each tarball from an allowed registry, checks its sha512, and
//! hands the sandbox a folder of them. `npm ci` then runs inside, offline. The
//! repository's code never holds a connection, and a lockfile can only name
//! files that are public on an allowed registry.
//!
//! Tarballs are kept in `~/.amux/app-packages/<sha512>.tgz`, shared by every
//! App: the name is the content's hash, checked on every use, and the sandbox
//! gets copies.
//!
//! Log signal: `verdict=app_packages_ready` with how many were fetched and how
//! many were already kept; `app_packages_refused` with the reason.

use super::app_release::{self as release, RUN_LIMIT};
use super::app_sandbox::Room;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha512};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Registries a lockfile may name, comma separated, in place of npm's own.
pub const REGISTRIES_ENV: &str = "AMUX_APPS_REGISTRIES";
const NPM: &str = "https://registry.npmjs.org";
const MAX_PACKAGES: usize = 3000;
/// Downloads at once.
const AT_ONCE: usize = 8;
const MAX_TARBALL: usize = 100 * 1024 * 1024;
const MAX_TOTAL: u64 = 1024 * 1024 * 1024;
const MAX_LOCK: u64 = 20 * 1024 * 1024;
const CACHE_MAX: u64 = 2 * 1024 * 1024 * 1024;
const FETCH_LIMIT: Duration = Duration::from_secs(300);

pub fn valid(install: &str) -> bool {
    matches!(install, "" | "npm")
}

#[derive(Debug, Clone, PartialEq)]
struct Package {
    /// Its key in the lockfile's `packages`.
    key: String,
    url: String,
    sha512: String,
}

fn registries() -> Vec<String> {
    let named: Vec<String> = std::env::var(REGISTRIES_ENV).unwrap_or_default().split(',')
        .map(|s| s.trim().trim_end_matches('/').to_string()).filter(|s| !s.is_empty()).collect();
    if named.is_empty() { vec![NPM.into()] } else { named }
}

/// npm's own rule for `os` and `cpu`: a list of names, or of `!name`s.
fn fits(p: &Value, field: &str, here: &str) -> bool {
    let Some(list) = p[field].as_array().filter(|l| !l.is_empty()) else { return true };
    let list: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
    if list.iter().any(|l| l.strip_prefix('!') == Some(here)) {
        return false;
    }
    list.contains(&here) || list.iter().all(|l| l.starts_with('!'))
}

/// The files a lockfile needs on this machine, or why it cannot be used.
fn plan(lock: &Value, os: &str, cpu: &str, allowed: &[String]) -> Result<Vec<Package>, String> {
    let Some(all) = lock["packages"].as_object() else {
        return Err("package-lock.json has no package list; make it with npm 7 or later (lockfileVersion 2 or 3)".into());
    };
    let mut out = Vec::new();
    for (key, p) in all {
        // The project and its workspaces, links to them, and what travels inside another tarball.
        if !key.contains("node_modules/") || p["link"] == true || p["inBundle"] == true {
            continue;
        }
        if p["optional"] == true && !(fits(p, "os", os) && fits(p, "cpu", cpu)) {
            continue;
        }
        let name = key.rsplit("node_modules/").next().unwrap_or(key);
        let Some(url) = p["resolved"].as_str() else { return Err(format!("{name} has no address in package-lock.json")) };
        let parsed = reqwest::Url::parse(url).map_err(|_| format!("{name} has no web address in package-lock.json"))?;
        let from = parsed.origin().ascii_serialization();
        if !allowed.contains(&from) || !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(format!("{name} comes from {}, which is not an allowed registry ({})", if from == "null" { url } else { &from }, allowed.join(", ")));
        }
        let sha512 = p["integrity"].as_str().unwrap_or("").split_whitespace().find_map(|i| i.strip_prefix("sha512-"))
            .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok()).filter(|b| b.len() == 64).map(hex::encode);
        let Some(sha512) = sha512 else { return Err(format!("{name} has no sha512 in package-lock.json, so what arrives could not be checked")) };
        out.push(Package { key: key.clone(), url: url.into(), sha512 });
    }
    if out.len() > MAX_PACKAGES {
        return Err(format!("package-lock.json names {} packages; at most {MAX_PACKAGES}", out.len()));
    }
    Ok(out)
}

fn hash(b: &[u8]) -> String {
    hex::encode(Sha512::digest(b))
}

/// The tarball, from the cache when it is there and intact, else the registry.
/// Answers its bytes and whether it was fetched.
async fn tarball(http: &reqwest::Client, cache: &Path, p: &Package) -> Result<(Vec<u8>, bool), String> {
    let kept = cache.join(format!("{}.tgz", p.sha512));
    if let Ok(b) = tokio::fs::read(&kept).await {
        if hash(&b) == p.sha512 {
            // Its age decides what the cache drops first; an unmarked one only goes sooner.
            if let Err(e) = std::fs::File::options().append(true).open(&kept).and_then(|f| f.set_modified(std::time::SystemTime::now())) {
                tracing::warn!(target: "amux::apps", path = %kept.display(), error = %e, measured = true, n_considered = 1,
                    verdict = "app_package_unmarked", "a kept package was used and its time could not be updated");
            }
            return Ok((b, false));
        }
        tracing::warn!(target: "amux::apps", path = %kept.display(), measured = true, n_considered = 1, verdict = "app_package_damaged",
            "a kept package no longer matched its hash and is fetched again");
    }
    let mut r = http.get(&p.url).send().await.map_err(|e| format!("{} could not be fetched: {}", p.url, e.without_url()))?;
    if !r.status().is_success() {
        return Err(format!("{} answered HTTP {}", p.url, r.status().as_u16()));
    }
    let mut bytes = Vec::new();
    while let Some(part) = r.chunk().await.map_err(|e| format!("{} stopped arriving: {}", p.url, e.without_url()))? {
        bytes.extend_from_slice(&part);
        if bytes.len() > MAX_TARBALL {
            return Err(format!("{} is over {} MB", p.url, MAX_TARBALL / 1024 / 1024));
        }
    }
    if hash(&bytes) != p.sha512 {
        return Err(format!("{} is not the file package-lock.json names: its sha512 differs", p.url));
    }
    let tmp = cache.join(format!(".{}", ulid::Ulid::new()));
    let saved = std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, &kept));
    if let Err(e) = saved {
        release::discard(&tmp);
        tracing::warn!(target: "amux::apps", error = %e, measured = true, n_considered = 1, verdict = "app_package_not_kept", "a package was fetched and could not be kept");
    }
    Ok((bytes, true))
}

/// Drop the longest unused tarballs past the cache's size.
fn trim(cache: &Path) {
    let mut all: Vec<(std::time::SystemTime, u64, PathBuf)> = std::fs::read_dir(cache).map(|rd| {
        rd.flatten().filter_map(|e| e.metadata().ok().and_then(|m| Some((m.modified().ok()?, m.len(), e.path())))).collect()
    }).unwrap_or_default();
    all.sort();
    let mut total: u64 = all.iter().map(|a| a.1).sum();
    for (_, len, path) in all {
        if total <= CACHE_MAX {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

/// Install the commit's packages in `room`, before any of its commands run.
/// Answers how it ended and what to add to the record's log.
pub async fn install(home: &Path, room: &Room, how: &str) -> (Result<(), String>, String) {
    if how.is_empty() {
        return (Ok(()), String::new());
    }
    let said = match fetch(home, room).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(target: "amux::apps", reason = %e, measured = true, n_considered = 1, verdict = "app_packages_refused", "an App's packages were not installed");
            return (Err(format!("packages: {e}")), String::new());
        }
    };
    // The lockfile goes back as committed, copied inside the sandbox.
    let npm = "npm ci --offline --no-audit --no-fund && cp ../package-lock.json package-lock.json";
    let env = [("npm_config_cache", room.root.join("tmp/npm").to_string_lossy().into_owned()), ("npm_config_update_notifier", "false".into())];
    let (r, log) = release::command(room, "packages", npm, &env, RUN_LIMIT).await;
    (r, format!("{said}\n{log}"))
}

async fn fetch(home: &Path, room: &Room) -> Result<String, String> {
    let lock_path = room.src().join("package-lock.json");
    // A plain file: a link here would have amux read, then write, somewhere else.
    let meta = std::fs::symlink_metadata(&lock_path).map_err(|_| "the commit has no package-lock.json at its top".to_string())?;
    if !meta.file_type().is_file() || meta.len() > MAX_LOCK {
        return Err("package-lock.json is not a plain file of a usable size".into());
    }
    let text = std::fs::read(&lock_path).map_err(|e| e.to_string())?;
    let mut lock: Value = serde_json::from_slice(&text).map_err(|e| format!("package-lock.json is not JSON (line {})", e.line()))?;
    let os = if cfg!(target_os = "macos") { "darwin" } else { std::env::consts::OS };
    let cpu = match std::env::consts::ARCH { "aarch64" => "arm64", "x86_64" => "x64", other => other };
    let wanted = plan(&lock, os, cpu, &registries())?;

    let cache = home.join("app-packages");
    std::fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
    let dir = room.root.join("packages");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // No redirects: a registry cannot send amux to another host.
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(120)).user_agent("amux").build().map_err(|e| e.to_string())?;
    let (mut fetched, mut total) = (0, 0u64);
    let all = async {
        let mut left = wanted.iter().cloned();
        let mut busy = tokio::task::JoinSet::new();
        loop {
            while busy.len() < AT_ONCE {
                let Some(p) = left.next() else { break };
                let (http, cache) = (http.clone(), cache.clone());
                busy.spawn(async move {
                    let got = tarball(&http, &cache, &p).await;
                    (p, got)
                });
            }
            let Some(done) = busy.join_next().await else { return Ok::<(), String>(()) };
            let (p, got) = done.map_err(|e| e.to_string())?;
            let (bytes, new) = got?;
            fetched += usize::from(new);
            total += bytes.len() as u64;
            if total > MAX_TOTAL {
                return Err(format!("its packages are over {} MB together", MAX_TOTAL / 1024 / 1024));
            }
            tokio::fs::write(dir.join(format!("{}.tgz", p.sha512)), bytes).await.map_err(|e| e.to_string())?;
        }
    };
    tokio::time::timeout(FETCH_LIMIT, all).await.map_err(|_| format!("fetching them took over {} s", FETCH_LIMIT.as_secs()))??;
    trim(&cache);
    for p in &wanted {
        lock["packages"][&p.key]["resolved"] = json!(format!("file:{}", dir.join(format!("{}.tgz", p.sha512)).display()));
    }
    std::fs::write(room.root.join("package-lock.json"), &text).map_err(|e| e.to_string())?;
    std::fs::remove_file(&lock_path).and_then(|_| std::fs::write(&lock_path, lock.to_string())).map_err(|e| e.to_string())?;
    let kept = wanted.len() - fetched;
    tracing::info!(target: "amux::apps", fetched, kept, bytes = total, measured = true, n_considered = wanted.len(), verdict = "app_packages_ready", "an App's packages were fetched and checked");
    Ok(format!("packages: {} in package-lock.json for this machine, {fetched} fetched, {kept} already here", wanted.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock(p: Value) -> Value {
        json!({"lockfileVersion": 3, "packages": {"": {"name": "x"}, "node_modules/a": p}})
    }

    fn ok() -> Value {
        json!({"version": "1.0.0", "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
            "integrity": format!("sha512-{}", base64::engine::general_purpose::STANDARD.encode([7u8; 64]))})
    }

    fn with(k: &str, v: Value) -> Value {
        let mut p = ok();
        p[k] = v;
        lock(p)
    }

    #[test]
    fn a_lockfile_names_only_checked_files_on_an_allowed_registry() {
        let allowed = vec![NPM.to_string()];
        let go = |l: &Value| plan(l, "linux", "x64", &allowed);
        assert_eq!(go(&lock(ok())).unwrap(), [Package { key: "node_modules/a".into(), url: "https://registry.npmjs.org/a/-/a-1.0.0.tgz".into(), sha512: "07".repeat(64) }]);
        for (bad, why) in [
            (with("resolved", json!("https://127.0.0.1:8824/api/health")), "not an allowed registry"),
            (with("resolved", json!("https://registry.npmjs.org.evil.example/a.tgz")), "not an allowed registry"),
            (with("resolved", json!("https://registry.npmjs.org@evil.example/a.tgz")), "not an allowed registry"),
            (with("resolved", json!("https://u:p@registry.npmjs.org/a.tgz")), "not an allowed registry"),
            (with("resolved", json!("http://registry.npmjs.org/a.tgz")), "not an allowed registry"),
            (with("resolved", json!("git+ssh://git@github.com/a/b.git#1")), "not an allowed registry"),
            (with("resolved", json!("file:///etc/passwd")), "not an allowed registry"),
            (with("resolved", Value::Null), "no address"),
            (with("integrity", json!("sha1-abc")), "no sha512"),
            (json!({"lockfileVersion": 1, "dependencies": {}}), "npm 7"),
        ] {
            let e = go(&bad).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn another_machines_optional_packages_are_left_out() {
        let allowed = vec![NPM.to_string()];
        let mut l = with("optional", json!(true));
        l["packages"]["node_modules/a"]["os"] = json!(["darwin"]);
        assert_eq!((plan(&l, "linux", "x64", &allowed).unwrap().len(), plan(&l, "darwin", "arm64", &allowed).unwrap().len()), (0, 1));
        l["packages"]["node_modules/a"]["os"] = json!(["!win32"]);
        assert_eq!(plan(&l, "linux", "x64", &allowed).unwrap().len(), 1);
    }
}
