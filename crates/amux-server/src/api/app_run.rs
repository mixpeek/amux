//! The versions of an App on a port that amux runs (docs/design/apps-cicd.md,
//! "Apps on a port").
//!
//! Each released version is one sandboxed process on its own loopback port. The
//! App's link names a port, so moving the App to another version is one write to
//! that link. amux keeps the serving version running, across its own restarts
//! and the machine's, and keeps the one before it for a rollback.
//!
//! The process list is the record of what runs: every version's command line
//! carries `amux-app-run-<home>-<release>`, so there is no pid file to go stale,
//! and a server on another home never touches this one's.
//!
//! Log signal: `app_instance_restarted`, `app_instance_restart_failed` and
//! `app_instance_stopped`, each with the App and release.

use super::app_release::{self as release, write};
use super::app_sandbox::{self as sandbox, Room};
use super::static_files::public_links as links;
use crate::db::SharedStore;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const START_LIMIT: Duration = Duration::from_secs(60);
/// A version's log is emptied past this.
const LOG_MAX: u64 = 20 * 1024 * 1024;
const RESTART_MAX: Duration = Duration::from_secs(300);

fn mark(home: &Path) -> String {
    format!("amux-app-run-{}-", &release::digest(home.to_string_lossy().as_bytes())[..8])
}

/// Every version running on this machine from `home`: release id and pid.
async fn running(home: &Path) -> Result<Vec<(String, i32)>, String> {
    let mut c = tokio::process::Command::new("ps");
    let run = c.args(["-axww", "-o", "pid=,command="]).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(20), run).await.map_err(|_| "ps took over 20 s".to_string())?.map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err("the process list could not be read".into());
    }
    let mark = mark(home);
    Ok(String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| {
        let (pid, cmd) = l.trim_start().split_once(' ')?;
        let id: String = cmd.split_once(&mark)?.1.chars().take_while(char::is_ascii_alphanumeric).collect();
        Some((id, pid.parse().ok()?)).filter(|(_, p)| super::super::runtime_jobs::shell_detached::pid_alive(*p))
    }).collect())
}

async fn alive(home: &Path, id: &str) -> bool {
    running(home).await.is_ok_and(|r| r.iter().any(|(i, _)| i == id))
}

/// End a version: asked first, then made to.
pub async fn stop(home: &Path, id: &str) {
    for (sig, wait) in [(libc::SIGTERM, 25), (libc::SIGKILL, 10)] {
        for (_, pid) in running(home).await.unwrap_or_default().into_iter().filter(|(i, _)| i == id) {
            // SAFETY: a process whose command line carries this release's mark, and its group when it leads one.
            unsafe {
                if libc::getpgid(pid) == pid {
                    libc::kill(-pid, sig);
                }
                libc::kill(pid, sig);
            }
        }
        for _ in 0..wait {
            if !alive(home, id).await {
                tracing::info!(target: "amux::apps", release = id, measured = true, n_considered = 1, verdict = "app_instance_stopped", "a version of an App was stopped");
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    tracing::error!(target: "amux::apps", release = id, measured = true, n_considered = 1, verdict = "app_instance_not_stopped", "a version of an App is still running after it was killed");
}

pub fn room_dir(home: &Path, app: &str, id: &str) -> PathBuf {
    release::release_dir(home, app, id).join("work-run")
}

/// Start version `id` from its room. `port` 0 picks a free one. Answers the port.
pub async fn start(home: &Path, app: &str, id: &str, sha: &str, command: &str, port: u16) -> Result<u16, String> {
    let room = Room::new(&room_dir(home, app, id)).map_err(|e| e.to_string())?;
    let data = home.join("app-data").join(app);
    std::fs::create_dir_all(&data).map_err(|e| format!("the App's data folder: {e}"))?;
    let data = data.canonicalize().map_err(|e| e.to_string())?;
    let (command, env) = (command.to_string(), vec![("AMUX_COMMIT", sha.to_string()), ("AMUX_APP_DATA", data.to_string_lossy().into_owned())]);
    let name = format!("{}{id}", mark(home));
    tokio::task::spawn_blocking(move || {
        let l = std::net::TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("port {port}: {e}"))?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        if links::refused_port(port).is_some() {
            return Err(format!("port {port} is reserved"));
        }
        let log = room.root.with_extension("log");
        sandbox::serve(&room, &command, l, &data, &name, &env, &log).map(|_| port)
    }).await.map_err(|e| e.to_string())?
}

fn http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().timeout(Duration::from_secs(5)).build().map_err(|e| format!("no HTTP client: {e}"))
}

/// One request to the App: any 2xx or 3xx is healthy.
async fn answers(port: u16, path: &str) -> Result<(), String> {
    match http()?.get(format!("http://127.0.0.1:{port}{path}")).send().await {
        Ok(r) if r.status().is_success() || r.status().is_redirection() => Ok(()),
        Ok(r) => Err(format!("{path} answered HTTP {}", r.status().as_u16())),
        Err(_) => Err(format!("{path} did not answer")),
    }
}

/// Wait for version `id` to answer, or to die trying.
pub async fn ready(home: &Path, id: &str, port: u16, path: &str) -> Result<(), String> {
    let end = Instant::now() + START_LIMIT;
    loop {
        match answers(port, path).await {
            Ok(()) => break,
            Err(_) if !alive(home, id).await => return Err("the new version stopped before it answered".into()),
            Err(e) if Instant::now() > end => return Err(format!("the new version was not healthy in {} s: {e}", START_LIMIT.as_secs())),
            Err(_) => tokio::time::sleep(Duration::from_millis(300)).await,
        }
    }
    match reachable_outside(port).await {
        true => Err(format!("the App listens on every network address; listen on 127.0.0.1 ($HOST) port $PORT, so only amux can reach port {port}")),
        false => Ok(()),
    }
}

/// Whether the port answers on this machine's network address. macOS's sandbox
/// lets a process allowed to listen on localhost bind every address.
async fn reachable_outside(port: u16) -> bool {
    let addr = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| {
        // Chooses a route; sends nothing.
        s.connect("192.0.2.1:9")?;
        s.local_addr()
    });
    let Ok(ip) = addr.map(|a| a.ip()) else { return false };
    if ip.is_loopback() || ip.is_unspecified() {
        return false;
    }
    matches!(tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect((ip, port))).await, Ok(Ok(_)))
}

/// Still healthy where the App's link now points, three times over.
pub async fn settled(home: &Path, app: &str, port: u16, path: &str) -> Result<(), String> {
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(700)).await;
        if link_port(home, app) != Some(port) {
            return Err("the App's address was changed during the release".into());
        }
        answers(port, path).await?;
    }
    Ok(())
}

/// The port the App's link points at now.
pub fn link_port(home: &Path, app: &str) -> Option<u16> {
    links::lookup(links::load(home), app).map(|l| l.port).filter(|p| *p > 0)
}

#[derive(Debug, Clone)]
pub struct Version {
    pub id: String,
    pub sha: String,
    pub start: String,
    pub health: String,
    pub port: u16,
    pub previous_port: u16,
}

/// The App's versions that went live, newest first: the serving one, then the
/// one a rollback returns to.
pub fn versions(c: &Connection, app: &str) -> rusqlite::Result<Vec<Version>> {
    let mut q = c.prepare("SELECT id, sha, start, health, port, previous_port FROM app_releases WHERE app = ?1 AND kind = 'port' AND state = 'live' ORDER BY id DESC LIMIT 2")?;
    let v = q.query_map([app], |r| Ok(Version { id: r.get(0)?, sha: r.get(1)?, start: r.get(2)?, health: r.get(3)?, port: r.get(4)?, previous_port: r.get(5)? }))?.collect();
    v
}

/// When a version that keeps dying may be started again.
fn backoff() -> &'static Mutex<HashMap<String, (u32, Instant)>> {
    static B: OnceLock<Mutex<HashMap<String, (u32, Instant)>>> = OnceLock::new();
    B.get_or_init(Default::default)
}

/// Keep every App's serving version running and end the ones nothing needs.
/// Reads the process list only when an App on a port has been released.
pub async fn supervise(store: &SharedStore, home: &Path) {
    let apps = store.read_async(|c| {
        let mut q = c.prepare("SELECT DISTINCT app FROM app_releases WHERE kind = 'port' AND port > 0")?;
        let names = q.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(names.into_iter().map(|n| versions(c, &n).map(|v| (n, v))).collect::<rusqlite::Result<Vec<_>>>()?)
    }).await;
    let apps = match apps {
        Ok(a) if a.is_empty() => return,
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(target: "amux::apps", error = %e, measured = false, verdict = "app_instances_unread", "released Apps could not be read, so none was checked");
            return;
        }
    };
    let up = match running(home).await {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(target: "amux::apps", error = %e, measured = false, verdict = "app_instances_unread", "the process list could not be read, so no App was checked");
            return;
        }
    };
    let mut wanted = Vec::new();
    for (app, versions) in &apps {
        // A link the owner removed takes its versions with it.
        let Some(at) = link_port(home, app) else { continue };
        wanted.extend(versions.iter().map(|v| v.id.clone()));
        let Some(live) = versions.first().filter(|v| v.port == at) else { continue };
        let log = room_dir(home, app, &live.id).with_extension("log");
        if std::fs::metadata(&log).is_ok_and(|m| m.len() > LOG_MAX) {
            if let Err(e) = std::fs::OpenOptions::new().write(true).open(&log).and_then(|f| f.set_len(0)) {
                tracing::warn!(target: "amux::apps", app = %app, path = %log.display(), error = %e, measured = true, n_considered = 1,
                    verdict = "app_instance_log_untrimmed", "an App's log is past its size and could not be emptied");
            }
        }
        if up.iter().any(|(i, _)| *i == live.id) || release::is_running(&live.id) {
            continue;
        }
        let tries = backoff().lock().unwrap_or_else(|e| e.into_inner()).get(&live.id).copied();
        if tries.is_some_and(|(n, at)| at.elapsed() < Duration::from_secs(5 << n.min(6)).min(RESTART_MAX)) {
            continue;
        }
        let n = tries.filter(|(_, at)| at.elapsed() < RESTART_MAX * 2).map_or(0, |(n, _)| n + 1);
        backoff().lock().unwrap_or_else(|e| e.into_inner()).insert(live.id.clone(), (n, Instant::now()));
        match start(home, app, &live.id, &live.sha, &live.start, live.port).await {
            Ok(port) => tracing::warn!(target: "amux::apps", app = %app, release = %live.id, port, restarts = n + 1, measured = true, n_considered = 1,
                verdict = "app_instance_restarted", "an App's serving version was not running and was started"),
            Err(e) => tracing::warn!(target: "amux::apps", app = %app, release = %live.id, error = %e, restarts = n + 1, measured = true, n_considered = 1,
                verdict = "app_instance_restart_failed", "an App's serving version is not running and could not be started"),
        }
    }
    let mut done = Vec::new();
    for (id, _) in up {
        if !wanted.contains(&id) && !release::is_running(&id) && !done.contains(&id) {
            stop(home, &id).await;
            done.push(id);
        }
    }
    // The checkouts of versions nothing can return to.
    for (app, _) in &apps {
        let Ok(rd) = std::fs::read_dir(home.join("app-releases").join(app)) else { continue };
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().into_owned();
            if !wanted.contains(&id) && !release::is_running(&id) {
                release::discard(&e.path().join("work-run"));
            }
        }
    }
}

/// Move the App back to the version before the live one, starting it if it has
/// stopped. The release it leaves is recorded as rolled back.
pub async fn roll_back(store: &SharedStore, home: &Path, app: &str, by: &str) -> Result<String, String> {
    let _turn = release::ONE.acquire().await.map_err(|e| e.to_string())?;
    let a = app.to_string();
    let v = store.read_async(move |c| Ok(versions(c, &a)?)).await.map_err(|e| format!("{e:#}"))?;
    let Some(live) = v.first() else { return Err("no release of this App is live".into()) };
    let to = match v.get(1) {
        Some(p) => {
            if !alive(home, &p.id).await {
                if !room_dir(home, app, &p.id).is_dir() {
                    return Err("the version before it is no longer kept".into());
                }
                start(home, app, &p.id, &p.sha, &p.start, p.port).await?;
            }
            ready(home, &p.id, p.port, &p.health).await?;
            p.port
        }
        // The first release replaced a process a worker runs; it may still be there.
        None => {
            answers(live.previous_port, "/").await.map_err(|_| format!("nothing answers on port {}, where the App was before its first release", live.previous_port))?;
            live.previous_port
        }
    };
    links::set_port(home, app, live.port, to)?;
    let (id, why) = (live.id.clone(), format!("rolled back by {by}"));
    write(store, move |c| c.execute("UPDATE app_releases SET state = 'rolled_back', error = ?2 WHERE id = ?1", params![id, why])).await?;
    tracing::warn!(target: "amux::apps", app, release = %live.id, by, port = to, measured = true, n_considered = 1, verdict = "app_release_rolled_back", "an App was moved back to its last version");
    stop(home, &live.id).await;
    Ok(live.id.clone())
}

/// The port of the App's newest live release.
pub fn live_port(c: &Connection, app: &str) -> rusqlite::Result<Option<u16>> {
    c.query_row("SELECT port FROM app_releases WHERE app = ?1 AND kind = 'port' AND state = 'live' ORDER BY id DESC LIMIT 1", [app], |r| r.get(0)).optional()
}

/// Check the Apps amux runs every 10 seconds.
pub fn spawn(store: SharedStore) {
    crate::runtime_jobs::spawn_periodic(crate::runtime_jobs::registry::ids::APP_INSTANCES, 10, move || {
        let store = store.clone();
        async move { supervise(&store, &crate::config::amux_home()).await }
    });
}
