//! `/api/mac-permissions`: what macOS has granted amux's workers on this Mac,
//! measured, and a way to ask for each from Settings (owner, 2026-12-26:
//! "consolidate macOS permissions into amux Settings", "I dont want to add shit
//! manually in Mac").
//!
//! Workers run from `~/.amux/bin/Amux.app` (`mac_app.rs`), so macOS shows
//! every grant as "Amux". `GET` starts that app through LaunchServices with
//! `mac-permissions check`, which reads Amux's own grants and never prompts.
//! `POST /request` either starts it with `mac-permissions request <id>`, whose
//! prompt is macOS's own and names Amux, or, for Full Disk Access (macOS has no
//! prompt for it), opens System Settings at that list with Amux.app shown in
//! Finder beside it, to drag in.
//!
//! The server process itself is still the bare `amux-server-rs` that launchd
//! starts; `server` in the reply says so, since its own reads (Chrome's Local
//! State, for one) still show that name.

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

use super::AppState;
use crate::mac_app::{self, PERMISSIONS};

pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(status)).route("/request", post(request))
}

fn unsupported(why: &str) -> Value {
    json!({"supported": false, "measured": false, "n_considered": 0, "why": why, "permissions": []})
}

/// The bundle's state, built if it is missing (the same call a worker's start makes).
#[cfg(unix)]
fn app_state(home: &Path) -> Value {
    let runner_res = crate::tool_host::install_program(home);
    let bare = home.join("bin").join(crate::tool_host::RUNNER);
    let in_use = runner_res.as_ref().is_ok_and(|p| mac_app::in_bundle(p));
    let signed = mac_app::current(home, &bare);
    let survives = signed.as_deref().is_some_and(|s| s != "adhoc");
    let why = match (&runner_res, in_use) {
        (Err(e), _) => format!("the runner could not be installed: {e}"),
        (Ok(_), true) => "workers started from now on run as Amux".to_string(),
        (Ok(_), false) if std::env::var(mac_app::MAC_APP_KEY).is_ok_and(|v| v.trim() == "0") =>
            format!("{} is 0, so workers run as amux-tool-runner", mac_app::MAC_APP_KEY),
        (Ok(_), false) => "Amux.app could not be built (see verdict=mac_app_bundle_failed in the server log), so workers run as amux-tool-runner".to_string(),
    };
    json!({
        "name": if in_use { mac_app::NAME } else { crate::tool_host::RUNNER },
        "bundle_id": mac_app::BUNDLE_ID,
        "path": mac_app::bundle_dir(home).display().to_string(),
        "in_use": in_use,
        "signed": signed,
        "grants_survive_rebuilds": survives,
        "why": why,
    })
}

#[cfg(not(unix))]
fn app_state(_: &Path) -> Value {
    json!({"in_use": false, "why": "not a Mac"})
}

/// Run Amux.app's check through LaunchServices, so it measures Amux's grants.
fn check(home: &Path) -> Result<Value, String> {
    let dir = tempfile::Builder::new().prefix("mac-permissions").tempdir_in(home.join("bin")).map_err(|e| e.to_string())?;
    let out = dir.path().join("check.json");
    let mut child = std::process::Command::new("/usr/bin/open")
        .args(["-n", "-g", "-W", "-a"]).arg(mac_app::bundle_dir(home))
        .args(["--args", "mac-permissions", "check", "--out"]).arg(&out)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped())
        .spawn().map_err(|e| format!("open: {e}"))?;
    let t = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => break,
            Ok(Some(s)) => {
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    if let Err(read) = std::io::Read::read_to_string(&mut e, &mut err) { err = format!("(its error output could not be read: {read})"); }
                }
                return Err(format!("open exited {}: {}", s.code().unwrap_or(-1), err.trim()));
            }
            Ok(None) if t.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let killed = child.kill().map_or_else(|e| format!("; stopping it failed: {e}"), |()| String::new());
                return Err(format!("Amux.app did not answer in 20 s{killed}"));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let text = std::fs::read_to_string(&out).map_err(|e| format!("Amux.app wrote no answer: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("Amux.app's answer is not JSON: {e}"))
}

fn rows(measured: Option<&Value>, failure: Option<&str>) -> Vec<Value> {
    PERMISSIONS.iter().map(|p| {
        let m = measured.and_then(|v| v.get("permissions")).and_then(|v| v.get(p.id));
        let state = m.and_then(|v| v.get("state")).and_then(Value::as_str).unwrap_or("unknown");
        let why = m.and_then(|v| v.get("why")).and_then(Value::as_str).map(str::to_string)
            .unwrap_or_else(|| failure.unwrap_or("not measured").to_string());
        if state == "unknown" {
            tracing::warn!(verdict = "mac_permission_unknown", measured = measured.is_some(), n_considered = 1, id = p.id, %why,
                "a macOS permission could not be measured");
        }
        json!({"id": p.id, "name": p.name, "for": p.used_for, "state": state, "why": why,
               "how": if p.prompts { "prompt" } else { "settings" }, "pane": mac_app::pane_url(p)})
    }).collect()
}

async fn status() -> Response {
    if !cfg!(target_os = "macos") {
        return Json(unsupported("this server is not on a Mac")).into_response();
    }
    let home = crate::config::amux_home();
    let out = tokio::task::spawn_blocking(move || {
        let app = app_state(&home);
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let server = json!({"name": Path::new(&exe).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            "path": exe, "in_bundle": mac_app::in_bundle(Path::new(&exe)),
            "why": "launchd starts the server itself as a bare program, so its own reads still show this name"});
        if !mac_app::bundle_exe(&home).is_file() {
            let why = "Amux.app is not built, so there is nothing to measure";
            tracing::warn!(verdict = "mac_permission_check_failed", measured = false, n_considered = 0, why, "macOS permissions were not measured");
            return json!({"supported": true, "measured": false, "n_considered": 0, "why": why, "app": app, "server": server,
                          "permissions": rows(None, Some(why))});
        }
        match check(&home) {
            Ok(v) => {
                let list = rows(Some(&v), None);
                let granted = list.iter().filter(|r| r["state"] == "granted").count();
                tracing::info!(verdict = "mac_permission_check", measured = true, n_considered = list.len(), granted,
                    "measured macOS permissions for Amux");
                json!({"supported": true, "measured": true, "n_considered": list.len(), "granted": granted,
                       "checked_by_pid": v.get("pid"), "app": app, "server": server, "permissions": list})
            }
            Err(error) => {
                tracing::warn!(verdict = "mac_permission_check_failed", measured = false, n_considered = 0, %error,
                    "macOS permissions were not measured");
                json!({"supported": true, "measured": false, "n_considered": 0, "why": error, "app": app, "server": server,
                       "permissions": rows(None, Some(error.as_str()))})
            }
        }
    }).await;
    match out {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string(), "measured": false, "n_considered": 0}))).into_response(),
    }
}

/// `{"id": "...", "settings": true}`: `settings` opens the System Settings
/// list instead (how a permission is turned off).
async fn request(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let refuse = |code: StatusCode, error: &str, msg: String| (code, Json(json!({"ok": false, "error": error, "message": msg}))).into_response();
    if !cfg!(target_os = "macos") {
        return refuse(StatusCode::NOT_IMPLEMENTED, "not_a_mac", "this server is not on a Mac".into());
    }
    if !super::standing_approvals::is_owner_request(&headers) {
        return refuse(StatusCode::FORBIDDEN, "mac_permission_owner_only", "asking macOS for a permission is the owner's".into());
    }
    let id = body.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let Some(p) = mac_app::permission(&id) else {
        return refuse(StatusCode::BAD_REQUEST, "unknown_permission", format!("no permission called {id:?}"));
    };
    let settings = body.get("settings").and_then(Value::as_bool).unwrap_or(false) || !p.prompts;
    let home = crate::config::amux_home();
    let out = tokio::task::spawn_blocking(move || -> Result<&'static str, String> {
        #[cfg(unix)]
        crate::tool_host::install_program(&home).map_err(|e| e.to_string())?;
        let app = mac_app::bundle_dir(&home).display().to_string();
        let pane = mac_app::pane_url(p);
        if !mac_app::bundle_exe(&home).is_file() {
            return Err("Amux.app is not built (verdict=mac_app_bundle_failed in the server log)".into());
        }
        let open = |args: &[&str]| std::process::Command::new("/usr/bin/open").args(args).status().map_err(|e| e.to_string())
            .and_then(|s| if s.success() { Ok(()) } else { Err(format!("open exited {}", s.code().unwrap_or(-1))) });
        if settings {
            open(&[pane.as_str()])?;
            if !p.prompts {
                // Full Disk Access: Amux.app beside the list, to drag in.
                open(&["-R", app.as_str()])?;
            }
            Ok("settings")
        } else {
            open(&["-n", "-g", "-a", app.as_str(), "--args", "mac-permissions", "request", p.id])?;
            Ok("prompt")
        }
    }).await;
    match out {
        Ok(Ok(how)) => {
            tracing::info!(verdict = "mac_permission_request", measured = true, n_considered = 1, id = %id, how,
                "asked macOS for a permission for Amux");
            Json(json!({"ok": true, "id": id, "how": how})).into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!(verdict = "mac_permission_request_failed", measured = true, n_considered = 1, id = %id, error = %e,
                "could not ask macOS for a permission");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "mac_permission_request_failed", e)
        }
        Err(e) => refuse(StatusCode::INTERNAL_SERVER_ERROR, "mac_permission_request_failed", e.to_string()),
    }
}
