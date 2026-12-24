//! Optional tools: the server installs and updates the outside apps itself
//! (docs/design/external-tools.md, owner request MSG-161459).
//!
//! `AMUX_TOOLS=1` (server.env, or the global scope in the Scope tab) turns it
//! on. Off by default: a machine that never asked for the Craft apps downloads
//! nothing. When on, this job runs `scripts/tools/sync.py` about two minutes
//! after the server starts and then every six hours, one run at a time, and
//! publishes the last run in `/health` under `tools`.
//!
//! The job ticks every ten minutes and decides whether a run is due, so turning
//! the switch on takes effect within ten minutes, with no restart.
//!
//! Log signal: every run ends in one line with `verdict` = `tools_sync_ok`,
//! `tools_sync_failed`, `tools_sync_timeout`, `tools_sync_spawn_failed` or
//! `tools_sync_no_script`; a run skipped because one is still going logs
//! `tools_sync_already_running`.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use std::time::Duration;

pub const JOB: &str = crate::runtime_jobs::registry::ids::TOOLS_SYNC;
pub const SWITCH: &str = "AMUX_TOOLS";
pub const APPS: &str = "AMUX_TOOLS_APPS";

/// How often the job looks at the switch.
const TICK_SECS: u64 = 600;
/// How often a run is due while the switch is on.
const EVERY_SECS: f64 = 6.0 * 3600.0;
/// A run that takes longer is stopped (a sync of every app on a slow link
/// takes minutes, not most of an hour).
const RUN_TIMEOUT: Duration = Duration::from_secs(45 * 60);

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LastRun {
    /// Unix seconds the run finished.
    pub at: f64,
    pub verdict: &'static str,
    /// The installer's exit code, when it ran to an exit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub took_s: f64,
    /// From `~/.amux/tools/state.json` after the run: apps considered, apps
    /// fully current, and apps carrying an install error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n_considered: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The `tools` field of `/health`. Off reads exactly `{"enabled": false}`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ToolsHealth {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<LastRun>,
}

static RUNNING: AtomicBool = AtomicBool::new(false);
static LAST: RwLock<Option<LastRun>> = RwLock::new(None);

/// Held for the length of one run. `None` when a run is already going.
pub struct RunGuard(&'static AtomicBool);

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn try_begin_on(flag: &'static AtomicBool) -> Option<RunGuard> {
    flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| RunGuard(flag))
}

pub fn try_begin() -> Option<RunGuard> {
    try_begin_on(&RUNNING)
}

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// The switch: server.env or the process env first, then the global scope
/// file (`amux.env`, what the Scope tab writes at global scope).
pub fn enabled_in(home: &Path, process_value: Option<&str>) -> bool {
    use crate::environment::{resolve_in, Scope};
    if let Some(r) = resolve_in(home, Scope::Global, SWITCH, process_value) {
        return truthy(&r.value);
    }
    // Present but empty in server.env means the operator cleared it there.
    if crate::config::parse_env_file(&home.join("server.env")).contains_key(SWITCH) {
        return false;
    }
    crate::api::session_verbs::EnvFile::load(&home.join("amux.env"))
        .get(SWITCH)
        .map(truthy)
        .unwrap_or(false)
}

/// The apps a machine keeps (`AMUX_TOOLS_APPS`, comma-separated ids): server.env
/// or the process env first, then the global scope file, the same order as the
/// switch. Passed to the installer so a Scope tab setting needs no restart.
pub fn apps_in(home: &Path, process_value: Option<&str>) -> Option<String> {
    use crate::environment::{resolve_in, Scope};
    let v = match resolve_in(home, Scope::Global, APPS, process_value) {
        Some(r) => r.value,
        // Present but empty in server.env means the operator cleared it: every app.
        None if crate::config::parse_env_file(&home.join("server.env")).contains_key(APPS) => {
            return None
        }
        None => crate::api::session_verbs::EnvFile::load(&home.join("amux.env")).get(APPS)?.to_string(),
    };
    let v = v.trim().to_string();
    (!v.is_empty()).then_some(v)
}

pub fn enabled() -> bool {
    enabled_in(
        &crate::config::amux_home(),
        crate::environment::process(SWITCH).as_deref(),
    )
}

/// Where the installer is, first found wins: the source checkout the server
/// was configured with, the checkout a box's bootstrap makes, the copy in the
/// container image, the builder's checkout, then the copy the last sync left in
/// `~/.amux/tools/lib`. [`pick_script`] passes over one older than this server.
pub fn script_candidates(
    home: &Path,
    repo_dir: Option<&str>,
    user_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(r) = repo_dir.filter(|r| !r.trim().is_empty()) {
        out.push(Path::new(r.trim()).join("scripts/tools/sync.py"));
    }
    if let Some(h) = user_home {
        out.push(h.join("Dev/amux/scripts/tools/sync.py"));
    }
    out.push(PathBuf::from("/usr/local/share/amux/scripts/tools/sync.py"));
    // The deploy builder's checkout, kept on main (scripts/rust-auto-build-authority.sh).
    out.push(home.join("activation-source/scripts/tools/sync.py"));
    out.push(home.join("tools/lib/sync.py"));
    out
}

pub fn find_script() -> Option<PathBuf> {
    let repo = std::env::var("AMUX_REPO_DIR")
        .or_else(|_| std::env::var("AMUX_REPO"))
        .ok();
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    let found = script_candidates(
        &crate::config::amux_home(),
        repo.as_deref(),
        user_home.as_deref(),
    )
    .into_iter()
    .filter(|p| p.is_file())
    .collect::<Vec<_>>();
    pick_script(&found, &crate::api::tools::shipped_ids())
}

/// The app list an installer reads: its checkout's `tools/registry.json`, or the
/// one beside it in `~/.amux/tools/lib`.
pub fn registry_of(script: &Path) -> Option<PathBuf> {
    let root = script.ancestors().nth(3).map(|r| r.join("tools/registry.json"));
    let lib = script.parent().map(|d| d.join("registry.json"));
    [root, lib].into_iter().flatten().find(|p| p.is_file())
}

/// Whether the installer's app list has every app this server was built with.
pub fn knows_all(script: &Path, shipped: &[String]) -> bool {
    let list = registry_of(script)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    list.is_some_and(|v| shipped.iter().all(|id| v["tools"].get(id).is_some()))
}

/// The first installer that knows every app this server offers, else the first
/// one there is. On 2026-12-24 the owner's Mac took it from a shared checkout 312
/// commits behind: Blender was not listed, and that installer could not fetch it.
pub fn pick_script(found: &[PathBuf], shipped: &[String]) -> Option<PathBuf> {
    found.iter().find(|p| knows_all(p, shipped)).or_else(|| found.first()).cloned()
}

/// The counts the installer wrote, read after a run.
pub fn state_counts(state: &serde_json::Value) -> (Option<u64>, Option<u64>, Option<u64>) {
    let n = state.get("n_considered").and_then(|v| v.as_u64());
    let Some(tools) = state.get("tools").and_then(|t| t.as_object()) else {
        return (n, None, None);
    };
    let current = tools
        .values()
        .filter(|t| t.get("verdict").and_then(|v| v.as_str()) == Some("tool_current"))
        .count() as u64;
    let failed = tools
        .values()
        .filter(|t| {
            t.as_object()
                .is_some_and(|o| o.keys().any(|k| k.ends_with("_error")))
        })
        .count() as u64;
    (n, Some(current), Some(failed))
}

/// `/health`'s view. Reads the switch from its files on each call (two small
/// files, no subprocess), so it agrees with what the next tick will do.
pub fn health() -> ToolsHealth {
    health_from(
        enabled(),
        RUNNING.load(Ordering::Acquire),
        find_script(),
        LAST.read().ok().and_then(|g| g.clone()),
    )
}

pub fn health_from(
    enabled: bool,
    running: bool,
    script: Option<PathBuf>,
    last: Option<LastRun>,
) -> ToolsHealth {
    if !enabled {
        return ToolsHealth {
            enabled: false,
            running: None,
            script: None,
            last: None,
        };
    }
    ToolsHealth {
        enabled: true,
        running: Some(running),
        script: script.map(|p| p.display().to_string()),
        last,
    }
}

/// Whether a run is due: never run since start, or the last one is six hours old.
pub fn due(last: Option<&LastRun>, now: f64) -> bool {
    last.is_none_or(|l| now - l.at >= EVERY_SECS)
}

pub(crate) fn child_path(user_home: Option<&Path>) -> String {
    // The installer calls `amux url`, which lives in ~/.local/bin on every box.
    let mut parts = Vec::new();
    if let Some(h) = user_home {
        parts.push(h.join(".local/bin").display().to_string());
    }
    parts.push("/usr/local/bin".to_string());
    if let Ok(p) = std::env::var("PATH") {
        parts.push(p);
    }
    parts.join(":")
}

async fn run_once() {
    let Some(_guard) = try_begin() else {
        tracing::info!(
            job = JOB,
            verdict = "tools_sync_already_running",
            measured = true,
            "tools: a sync is still running; this tick skips"
        );
        return;
    };
    let started = std::time::Instant::now();
    let finish = |verdict: &'static str, exit_code: Option<i32>, detail: Option<String>| {
        let state = std::fs::read_to_string(crate::config::amux_home().join("tools/state.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
        let (n, current, failed) = state
            .as_ref()
            .map(state_counts)
            .unwrap_or((None, None, None));
        let last = LastRun {
            at: crate::runtime_jobs::registry::unix_now(),
            verdict,
            exit_code,
            took_s: (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            n_considered: n,
            current,
            failed,
            detail,
        };
        if verdict == "tools_sync_ok" {
            tracing::info!(job = JOB, verdict, n_considered = ?n, current = ?current, failed = ?failed, measured = true, took_s = last.took_s, "tools: sync finished");
        } else {
            tracing::warn!(job = JOB, verdict, exit_code = ?exit_code, detail = ?last.detail, n_considered = ?n, failed = ?failed, measured = true, "tools: sync did not finish cleanly; ~/.amux/logs/tools-sync.log has each app's line");
        }
        if let Ok(mut g) = LAST.write() {
            *g = Some(last);
        }
    };
    let Some(script) = find_script() else {
        finish("tools_sync_no_script", None, Some("scripts/tools/sync.py was found in no known place (AMUX_REPO_DIR, ~/Dev/amux, /usr/local/share/amux, ~/.amux/tools/lib)".into()));
        return;
    };
    if !knows_all(&script, &crate::api::tools::shipped_ids()) {
        tracing::warn!(job = JOB, script = %script.display(), measured = true, n_considered = 1, verdict = "tools_installer_outdated",
            "tools: the installer on this machine does not know every app this server offers; update its checkout");
    }
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    let mut cmd = tokio::process::Command::new("python3");
    cmd.arg(&script)
        .env("PATH", child_path(user_home.as_deref()))
        .env("AMUX_SESSION", "tools-sync")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(apps) = apps_in(&crate::config::amux_home(), crate::environment::process(APPS).as_deref()) {
        tracing::info!(job = JOB, apps = %apps, measured = true, n_considered = apps.split(',').count(), verdict = "tools_sync_apps_subset",
            "tools: this machine keeps only the apps AMUX_TOOLS_APPS names");
        cmd.env(APPS, apps);
    }
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            finish(
                "tools_sync_spawn_failed",
                None,
                Some(format!("python3 {}: {e}", script.display())),
            );
            return;
        }
    };
    match tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output()).await {
        Err(_) => finish(
            "tools_sync_timeout",
            None,
            Some(format!("stopped after {}s", RUN_TIMEOUT.as_secs())),
        ),
        Ok(Err(e)) => finish("tools_sync_failed", None, Some(e.to_string())),
        Ok(Ok(out)) => {
            let tail = String::from_utf8_lossy(&out.stderr)
                .lines()
                .last()
                .map(|l| l.chars().take(300).collect());
            if out.status.success() {
                finish("tools_sync_ok", out.status.code(), None)
            } else {
                finish("tools_sync_failed", out.status.code(), tail)
            }
        }
    }
}

async fn tick() {
    if !enabled() {
        return;
    }
    let due_now = due(
        LAST.read().ok().and_then(|g| g.clone()).as_ref(),
        crate::runtime_jobs::registry::unix_now(),
    );
    if due_now {
        run_once().await;
    }
}

pub fn spawn() -> super::PeriodicTask {
    super::spawn_periodic(JOB, TICK_SECS, tick)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_off_is_only_enabled_false() {
        let h = health_from(false, true, Some(PathBuf::from("/x/sync.py")), None);
        assert_eq!(
            serde_json::to_value(&h).unwrap(),
            serde_json::json!({"enabled": false})
        );
    }

    #[test]
    fn health_on_names_the_script_and_the_last_run() {
        let last = LastRun {
            at: 100.0,
            verdict: "tools_sync_ok",
            exit_code: Some(0),
            took_s: 12.5,
            n_considered: Some(5),
            current: Some(4),
            failed: Some(1),
            detail: None,
        };
        let v = serde_json::to_value(health_from(
            true,
            false,
            Some(PathBuf::from("/r/scripts/tools/sync.py")),
            Some(last),
        ))
        .unwrap();
        assert_eq!(v["enabled"], true);
        assert_eq!(v["running"], false);
        assert_eq!(v["script"], "/r/scripts/tools/sync.py");
        assert_eq!(v["last"]["verdict"], "tools_sync_ok");
        assert_eq!(v["last"]["current"], 4);
        assert_eq!(v["last"]["failed"], 1);
        // On with no run yet: running and script, and no `last` key.
        let v = serde_json::to_value(health_from(true, false, None, None)).unwrap();
        assert_eq!(v, serde_json::json!({"enabled": true, "running": false}));
    }

    #[test]
    fn one_run_at_a_time() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let first = try_begin_on(&FLAG).expect("the first run starts");
        assert!(
            try_begin_on(&FLAG).is_none(),
            "a second run while the first holds the flag must not start"
        );
        drop(first);
        assert!(
            try_begin_on(&FLAG).is_some(),
            "after the first ends, the next run starts"
        );
    }

    #[test]
    fn switch_is_off_by_default_and_reads_server_env_then_global_scope() {
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path();
        assert!(!enabled_in(h, None), "nothing set: off");
        std::fs::write(h.join("amux.env"), "AMUX_TOOLS=1\n").unwrap();
        assert!(enabled_in(h, None), "global scope on");
        assert!(enabled_in(h, Some("1")));
        std::fs::write(h.join("server.env"), "AMUX_TOOLS=0\n").unwrap();
        assert!(
            !enabled_in(h, Some("1")),
            "server.env wins over the process and the scope file"
        );
        std::fs::write(h.join("server.env"), "AMUX_TOOLS=\n").unwrap();
        assert!(!enabled_in(h, None), "server.env cleared it");
    }

    #[test]
    fn the_app_list_reads_server_env_then_global_scope() {
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path();
        assert_eq!(apps_in(h, None), None, "nothing set: every app");
        std::fs::write(h.join("amux.env"), "AMUX_TOOLS_APPS=vectorcraft,pdfcraft\n").unwrap();
        assert_eq!(apps_in(h, None).as_deref(), Some("vectorcraft,pdfcraft"), "global scope");
        std::fs::write(h.join("server.env"), "AMUX_TOOLS_APPS=filmcraft\n").unwrap();
        assert_eq!(apps_in(h, Some("x")).as_deref(), Some("filmcraft"), "server.env wins");
        std::fs::write(h.join("server.env"), "AMUX_TOOLS_APPS=\n").unwrap();
        assert_eq!(apps_in(h, None), None, "an empty server.env entry clears the global subset");
    }

    #[test]
    fn due_at_start_and_every_six_hours() {
        assert!(due(None, 1000.0));
        let l = LastRun {
            at: 1000.0,
            verdict: "tools_sync_ok",
            exit_code: Some(0),
            took_s: 1.0,
            n_considered: None,
            current: None,
            failed: None,
            detail: None,
        };
        assert!(!due(Some(&l), 1000.0 + 3600.0));
        assert!(due(Some(&l), 1000.0 + 6.0 * 3600.0));
    }

    #[test]
    fn counts_come_from_the_installers_state() {
        let st = serde_json::json!({"n_considered": 3, "tools": {
            "a": {"verdict": "tool_current"},
            "b": {"verdict": "tool_partial", "cli_error": "boom"},
            "c": {"verdict": "tool_current"}}});
        assert_eq!(state_counts(&st), (Some(3), Some(2), Some(1)));
    }

    #[test]
    fn script_is_looked_for_in_the_checkout_first() {
        let c = script_candidates(
            Path::new("/h/.amux"),
            Some("/src/amux"),
            Some(Path::new("/home/u")),
        );
        assert_eq!(c[0], PathBuf::from("/src/amux/scripts/tools/sync.py"));
        assert_eq!(
            c[1],
            PathBuf::from("/home/u/Dev/amux/scripts/tools/sync.py")
        );
        assert_eq!(
            c.last().unwrap(),
            &PathBuf::from("/h/.amux/tools/lib/sync.py")
        );
    }

    #[test]
    fn an_installer_older_than_the_server_is_passed_over() {
        let t = tempfile::tempdir().unwrap();
        let checkout = |name: &str, apps: serde_json::Value| {
            let r = t.path().join(name);
            std::fs::create_dir_all(r.join("scripts/tools")).unwrap();
            std::fs::create_dir_all(r.join("tools")).unwrap();
            std::fs::write(r.join("scripts/tools/sync.py"), "").unwrap();
            std::fs::write(r.join("tools/registry.json"), serde_json::json!({"tools": apps}).to_string()).unwrap();
            r.join("scripts/tools/sync.py")
        };
        let old = checkout("old", serde_json::json!({"figcraft": {}}));
        let new = checkout("new", serde_json::json!({"figcraft": {}, "blender": {}}));
        let ids = ["figcraft".to_string(), "blender".to_string()];
        assert_eq!(pick_script(&[old.clone(), new.clone()], &ids), Some(new.clone()), "the one that knows Blender");
        assert_eq!(pick_script(std::slice::from_ref(&old), &ids), Some(old.clone()), "an old one is better than none");
        assert_eq!(pick_script(&[old.clone(), new], &ids[..1]), Some(old), "order holds when both know every app");
        assert_eq!(pick_script(&[], &ids), None);
        // ~/.amux/tools/lib keeps the list beside the script.
        let lib = t.path().join("home/tools/lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("sync.py"), "").unwrap();
        std::fs::write(lib.join("registry.json"), r#"{"tools":{"figcraft":{},"blender":{}}}"#).unwrap();
        assert!(knows_all(&lib.join("sync.py"), &ids));
    }
}
