//! The call bridge amux runs itself (docs/design/phone-calls.md).
//!
//! `calls_bridge.py` holds the conversation between Twilio and the
//! voice model. When `AMUX_CALL_BRIDGE_URL` names one, amux uses it. Otherwise
//! amux starts its own copy on this machine when a call is about to be dialed,
//! made public by Tailscale Funnel only while it runs, and it exits after
//! [`IDLE_EXIT_S`] without a call.
//!
//! It runs in its own process group and is found again through
//! `<AMUX_HOME>/calls/bridge.json`, so a call survives an amux restart, which
//! every deploy is. That file carries the bridge's secret path: mode 0600.
//!
//! Verdicts: call_bridge_started, call_bridge_reused, call_bridge_failed.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const BRIDGE_PY: &str = include_str!("calls_bridge.py");
const IDLE_EXIT_S: u64 = 1800;
/// Tailscale needs about 20 s to publish the name the first time.
const START_WAIT: Duration = Duration::from_secs(100);
/// What a call needs when no bridge is named, in the order the connector asks.
pub const KEYS: &[&str] = &["TWILIO_ACCOUNT_SID", "TWILIO_AUTH_TOKEN", "TWILIO_FROM", "XAI_API_KEY"];

fn env(home: &Path, key: &str) -> Option<String> {
    crate::api::settings::effective_env(home, key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

pub fn configured(home: &Path) -> Option<String> {
    env(home, "AMUX_CALL_BRIDGE_URL").map(|u| u.trim_end_matches('/').to_string())
}

/// The settings still missing before a call can be placed; empty means ready.
pub fn missing(home: &Path) -> Vec<&'static str> {
    if configured(home).is_some() {
        return vec![];
    }
    KEYS.iter().copied().filter(|k| env(home, k).is_none()).collect()
}

fn record_path(home: &Path) -> PathBuf {
    home.join("calls").join("bridge.json")
}

/// Which keys and which bridge code a running copy was started with, so a new
/// key or a new version is never served by the old process.
fn fingerprint(home: &Path) -> String {
    let mut h = Sha256::new();
    h.update(BRIDGE_PY);
    for k in KEYS {
        h.update(env(home, k).unwrap_or_default());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

fn recorded(home: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(record_path(home)).ok()?).ok()
}

/// The bridge a call already placed is on: the named one, or our own.
pub fn current(home: &Path) -> Option<String> {
    configured(home).or_else(|| recorded(home)?["url"].as_str().map(str::to_string))
}

async fn health(port: u64) -> Option<Value> {
    let c = reqwest::Client::builder().timeout(Duration::from_secs(3)).build().ok()?;
    c.get(format!("http://127.0.0.1:{port}/health")).send().await.ok()?.json().await.ok()
}

fn is_public(h: &Value) -> bool {
    h["public_url"].as_str().is_some_and(|u| u.starts_with("https://"))
}

/// A bridge that can take a call now, started if there is none.
pub async fn ensure(home: &Path) -> Result<String, String> {
    if let Some(u) = configured(home) {
        return Ok(u);
    }
    let missing = missing(home);
    if !missing.is_empty() {
        return Err(format!("calls are not set up: {} missing (Connectors, Phone calls)", missing.join(", ")));
    }
    static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = STARTING.lock().await;
    let fp = fingerprint(home);
    if let Some(r) = recorded(home).filter(|r| r["fingerprint"] == json!(fp)) {
        if let (Some(port), Some(url)) = (r["port"].as_u64(), r["url"].as_str()) {
            if health(port).await.is_some_and(|h| is_public(&h)) {
                tracing::info!(target: "amux::calls", port, verdict = "call_bridge_reused", measured = true, n_considered = 1,
                    "the call bridge is already up");
                return Ok(url.to_string());
            }
        }
    }
    let r = start(home, &fp).await;
    if let Err(e) = &r {
        tracing::warn!(target: "amux::calls", error = %e, verdict = "call_bridge_failed", measured = true, n_considered = 1,
            "the call bridge did not start");
    }
    r
}

fn search_path() -> std::ffi::OsString {
    // launchd starts the server with a short PATH.
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    if let Some(h) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(h).join(".local/bin"));
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

/// The command that runs a Python script with aiohttp: the system's python3 when
/// it has it, else uv, which fetches it.
async fn python(path: &std::ffi::OsStr) -> Result<Vec<&'static str>, String> {
    let ok = |argv: &'static [&'static str]| {
        let mut c = tokio::process::Command::new(argv[0]);
        c.args(&argv[1..]).env("PATH", path).stdin(std::process::Stdio::null());
        c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
        async move { matches!(tokio::time::timeout(Duration::from_secs(20), c.status()).await, Ok(Ok(s)) if s.success()) }
    };
    if ok(&["python3", "-c", "import aiohttp"]).await {
        return Ok(vec!["python3"]);
    }
    if ok(&["uv", "--version"]).await {
        return Ok(vec!["uv", "run", "--no-project", "--with", "aiohttp", "python"]);
    }
    Err("the call bridge needs Python with aiohttp: run `pip3 install aiohttp`, or install uv".into())
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(&tmp)?.write_all(bytes)?;
    std::fs::rename(&tmp, path)
}

/// Why the bridge gave up, from its own last words.
fn last_words(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.lines()
        .rev()
        .find_map(|l| l.strip_prefix("call-bridge: "))
        .or_else(|| text.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("it left no log")
        .chars()
        .take(400)
        .collect()
}

async fn start(home: &Path, fp: &str) -> Result<String, String> {
    let dir = home.join("calls");
    let io = |e: std::io::Error| format!("the call bridge could not be started: {e}");
    std::fs::create_dir_all(&dir).map_err(io)?;
    let script = dir.join("bridge.py");
    write_private(&script, BRIDGE_PY.as_bytes()).map_err(io)?;
    let log = dir.join("bridge.log");
    let out = std::fs::File::create(&log).map_err(io)?;
    let port = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map_err(io)?.port();
    let mut b = [0u8; 24];
    getrandom::fill(&mut b).map_err(|e| format!("no OS random source for the bridge's secret: {e}"))?;
    let secret = hex::encode(b);
    let path = search_path();
    let argv = python(&path).await?;
    let mut cmd = tokio::process::Command::new(argv[0]);
    cmd.args(&argv[1..]).arg(&script).arg("--tunnel").current_dir(&dir);
    cmd.env("PATH", &path)
        .env("BRIDGE_PORT", port.to_string())
        .env("BRIDGE_SECRET", &secret)
        .env("BRIDGE_IDLE_EXIT_S", IDLE_EXIT_S.to_string());
    for k in KEYS.iter().copied().chain(["XAI_REASONING", "XAI_REALTIME_MODEL"]) {
        if let Some(v) = env(home, k) {
            cmd.env(k, v);
        }
    }
    cmd.stdin(std::process::Stdio::null()).stdout(out.try_clone().map_err(io)?).stderr(out);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(io)?;
    let t = Instant::now();
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            return Err(format!("the call bridge did not start: {}", last_words(&log)));
        }
        if health(port.into()).await.is_some_and(|h| is_public(&h)) {
            break;
        }
        if t.elapsed() > START_WAIT {
            if let Err(e) = child.start_kill() {
                tracing::warn!(target: "amux::calls", error = %e, verdict = "call_bridge_kill_failed", measured = true, n_considered = 1, "a call bridge that never came up could not be stopped");
            }
            return Err(format!("the call bridge was not reachable from the internet within {} seconds", START_WAIT.as_secs()));
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    let url = format!("http://127.0.0.1:{port}/{secret}");
    let rec = json!({"url": url, "port": port, "pid": child.id(), "fingerprint": fp});
    write_private(&record_path(home), rec.to_string().as_bytes()).map_err(io)?;
    // Reaped when it exits; never killed with this process.
    tokio::spawn(async move { drop(child.wait().await) });
    tracing::info!(target: "amux::calls", port, waited_ms = t.elapsed().as_millis() as u64, verdict = "call_bridge_started",
        measured = true, n_considered = 1, "the call bridge is up");
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_bridge_needs_no_keys_and_none_needs_them_all() {
        if KEYS.iter().chain(&["AMUX_CALL_BRIDGE_URL"]).any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty())) {
            eprintln!("SKIP: this process env already sets a calling key");
            return;
        }
        let h = tempfile::tempdir().unwrap();
        assert_eq!(missing(h.path()), KEYS);
        std::fs::write(h.path().join("server.env"), "TWILIO_ACCOUNT_SID=AC1\nTWILIO_FROM=+15550001111\n").unwrap();
        assert_eq!(missing(h.path()), ["TWILIO_AUTH_TOKEN", "XAI_API_KEY"]);
        let before = fingerprint(h.path());
        std::fs::write(h.path().join("server.env"), "AMUX_CALL_BRIDGE_URL=https://b.example/s/\nXAI_API_KEY=k\n").unwrap();
        assert!(missing(h.path()).is_empty());
        assert_eq!(configured(h.path()).as_deref(), Some("https://b.example/s"));
        assert_ne!(before, fingerprint(h.path()), "a new key is not served by the old process");
    }

    #[test]
    fn a_failed_start_says_why() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("l");
        std::fs::write(&p, "2026 call-bridge verdict=x\ncall-bridge: Tailscale is not signed in: NeedsLogin\n").unwrap();
        assert_eq!(last_words(&p), "Tailscale is not signed in: NeedsLogin");
    }
}
