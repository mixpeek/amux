//! Outside apps (docs/design/external-tools.md): what is installed, and each
//! app's browser build, served from this origin so the Files view can host it
//! in an iframe and pass it files over `craft-web-host` (same-origin only).
//!
//! The installer (scripts/tools/sync.py) owns `~/.amux/tools`: it writes
//! `state.json` and switches `<id>/web/current` by rename. This module only
//! reads them, so a half-installed build is never served.

use super::AppState;
use axum::extract::Path;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list))
        .route("/{id}/install", post(install).delete(uninstall))
}

// ---- Opt-in (owner, 2026-12-23: "these should all be opt-in installs") ------
//
// `tools/chosen.json` is the apps this machine opted into, written here when
// the owner presses Install or Remove in the Craft tab's Apps view, and read by
// the installer (scripts/tools/sync.py) and the worker proxy. Missing means the
// machine never chose: what is installed counts as chosen, and the installer's
// next run writes that down.

fn read_chosen() -> Option<BTreeSet<String>> {
    let text = std::fs::read_to_string(tools_root().join("chosen.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    Some(v.get("apps")?.as_array()?.iter().filter_map(Value::as_str).map(str::to_string).collect())
}

fn write_chosen(ids: &BTreeSet<String>) -> std::io::Result<()> {
    let root = tools_root();
    std::fs::create_dir_all(&root)?;
    let tmp = root.join(format!("chosen.json.{}", std::process::id()));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    std::fs::write(&tmp, serde_json::to_vec(&json!({"apps": ids, "updated": now}))?)?;
    std::fs::rename(tmp, root.join("chosen.json"))
}

/// Apps with an install running now, started from the Apps view.
static INSTALLING: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Default::default);
/// The last Apps-view install that failed, per app: its exit and last line.
static FAILED: LazyLock<Mutex<std::collections::BTreeMap<String, String>>> = LazyLock::new(Default::default);

fn installed_any(t: &Value) -> bool {
    ["cli", "web", "app"].iter().any(|k| t.get(*k).is_some_and(Value::is_object))
}

/// A worker cannot choose what this machine installs: only a person in the
/// dashboard opts in. Same test as the clipboard's (a worker's requests carry
/// its name).
fn person_only(headers: &HeaderMap) -> Option<Response> {
    let worker = ["x-amux-session", "x-amux-worker"]
        .iter()
        .find_map(|h| headers.get(*h).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()))?;
    tracing::warn!(worker = %worker, measured = true, n_considered = 1, verdict = "tool_install_worker_refused",
        "a worker asked to install or remove an outside app; apps are the owner's choice");
    Some((StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "tools_owner_choice",
        "error": "which apps this machine installs is the owner's choice, made in the Craft tab's Apps view"}))).into_response())
}

fn registry_has(id: &str) -> bool {
    read_registry().is_some_and(|r| r.get("tools").and_then(|t| t.get(id)).is_some())
}

fn sync_command(args: &[&str]) -> Option<tokio::process::Command> {
    let script = crate::runtime_jobs::tools_sync::find_script()?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut cmd = tokio::process::Command::new("python3");
    cmd.arg(&script).args(args)
        .env("PATH", crate::runtime_jobs::tools_sync::child_path(home.as_deref()))
        .env("AMUX_SESSION", "tools-install")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    Some(cmd)
}

/// `POST /api/tools/{id}/install`: opt this machine into one app and install
/// it now, in the background (a Blender download is ~360 MB). `GET /api/tools`
/// shows `installing` until it ends, then the app or its error.
async fn install(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = person_only(&headers) {
        return r;
    }
    if !valid_id(&id) || !registry_has(&id) {
        return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": format!("no app {id:?} in the registry")}))).into_response();
    }
    let mut chosen = read_chosen().unwrap_or_else(|| {
        read_state().and_then(|s| s.get("tools").and_then(Value::as_object).map(|m| {
            m.iter().filter(|(_, t)| installed_any(t)).map(|(k, _)| k.clone()).collect()
        })).unwrap_or_default()
    });
    chosen.insert(id.clone());
    if let Err(e) = write_chosen(&chosen) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": format!("the choice was not saved: {e}")}))).into_response();
    }
    if !INSTALLING.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone()) {
        return (StatusCode::ACCEPTED, Json(json!({"ok": true, "installing": true, "already": true}))).into_response();
    }
    let Some(mut cmd) = sync_command(&["--only", &id]) else {
        INSTALLING.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "chosen": true,
            "error": "the installer (scripts/tools/sync.py) is not on this machine; the app installs when it is"}))).into_response();
    };
    FAILED.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    tracing::info!(app = %id, measured = true, n_considered = 1, verdict = "tool_install_started", "the owner chose an app; installing it");
    let app = id.clone();
    tokio::spawn(async move {
        let out = match cmd.spawn() {
            Ok(child) => tokio::time::timeout(std::time::Duration::from_secs(45 * 60), child.wait_with_output()).await
                .map_err(|_| "stopped after 45 minutes".to_string())
                .and_then(|r| r.map_err(|e| e.to_string())),
            Err(e) => Err(format!("python3 could not start: {e}")),
        };
        let fail = match out {
            Ok(o) if o.status.success() => None,
            Ok(o) => Some(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("the installer failed").chars().take(300).collect()),
            Err(e) => Some(e),
        };
        match &fail {
            None => tracing::info!(app = %app, measured = true, n_considered = 1, verdict = "tool_install_done", "an app the owner chose finished installing"),
            Some(why) => tracing::warn!(app = %app, why = %why, measured = true, n_considered = 1, verdict = "tool_install_failed", "an app the owner chose did not install"),
        }
        if let Some(why) = fail {
            FAILED.lock().unwrap_or_else(|e| e.into_inner()).insert(app.clone(), why);
        }
        INSTALLING.lock().unwrap_or_else(|e| e.into_inner()).remove(&app);
    });
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "installing": true}))).into_response()
}

/// `DELETE /api/tools/{id}/install`: opt out. The app's builds go; the files
/// made with it (~/Craft/<id>) stay.
async fn uninstall(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = person_only(&headers) {
        return r;
    }
    if !valid_id(&id) {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "not an app id"}))).into_response();
    }
    if INSTALLING.lock().unwrap_or_else(|e| e.into_inner()).contains(&id) {
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "error": "it is installing; remove it when that ends"}))).into_response();
    }
    let mut chosen = read_chosen().unwrap_or_else(|| {
        read_state().and_then(|s| s.get("tools").and_then(Value::as_object).map(|m| {
            m.iter().filter(|(_, t)| installed_any(t)).map(|(k, _)| k.clone()).collect()
        })).unwrap_or_default()
    });
    chosen.remove(&id);
    if let Err(e) = write_chosen(&chosen) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": format!("the choice was not saved: {e}")}))).into_response();
    }
    let removed = match sync_command(&["--remove", &id]) {
        Some(mut cmd) => matches!(cmd.status().await, Ok(st) if st.success()),
        None => false,
    };
    FAILED.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    tracing::info!(app = %id, removed, measured = true, n_considered = 1, verdict = "tool_uninstalled", "the owner removed an app");
    Json(json!({"ok": true, "removed": removed, "files_kept": craft_dir(&id).to_string_lossy()})).into_response()
}

fn tools_root() -> PathBuf {
    crate::config::amux_home().join("tools")
}

fn read_state() -> Option<Value> {
    let text = std::fs::read_to_string(tools_root().join("state.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// GET /api/tools: every app the installer knows, with what it opens and
/// whether its browser build and CLI are installed. `measured: false` when
/// the installer has never run, so an empty list is never read as "none".
/// The registry the installer last copied in (`lib/registry.json`): every app
/// amux tracks, built or not, so the Craft tab can say which are not built yet.
fn read_registry() -> Option<Value> {
    // The registry beside the installer this server would run, so a new app
    // (Blender) is offered before the first sync copies it in; else that copy.
    let beside = crate::runtime_jobs::tools_sync::find_script()
        .and_then(|s| crate::runtime_jobs::tools_sync::registry_of(&s));
    let path = beside.unwrap_or_else(|| tools_root().join("lib/registry.json"));
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// The formats this build knows each app opens. The installer's own copy of the
/// registry is only as new as its last sync, so a format added here would wait
/// for one; the two are joined instead.
static SHIPPED: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../tools/registry.json")).unwrap_or_else(|e| {
        tracing::warn!(error = %e, verdict = "tools_registry_unreadable", measured = true, n_considered = 1,
            "the registry built into this server does not parse");
        Value::Null
    })
});

/// Every app this server was built with.
pub(crate) fn shipped_ids() -> Vec<String> {
    SHIPPED["tools"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default()
}

/// An app's `native` or `also` extensions: the installer's record, then any the
/// shipped registry adds.
fn exts(id: &str, installed: &Value, key: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for list in [installed.get(key), SHIPPED["tools"][id].get(key)].into_iter().flatten() {
        for e in list.as_array().into_iter().flatten().filter_map(Value::as_str) {
            let e = e.to_ascii_lowercase();
            if !out.contains(&e) {
                out.push(e);
            }
        }
    }
    out
}

/// Where an app's files live, shared by the owner (the Craft tab) and workers
/// (the craft MCP proxy grants it): `$AMUX_CRAFT_DIR/<id>`; else ~/Craft/<id>
/// for the real amux home (~/.amux), and `<AMUX_HOME>/craft/<id>` for any
/// other, so a test server never writes into the owner's ~/Craft.
/// scripts/tools/mcp_proxy.py and sync.py resolve it the same way.
pub fn craft_dir(id: &str) -> PathBuf {
    if let Some(base) = std::env::var("AMUX_CRAFT_DIR").ok().filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(base).join(id);
    }
    let home = dirs_home();
    let amux = crate::config::amux_home();
    if amux == home.join(".amux") { home.join("Craft").join(id) } else { amux.join("craft").join(id) }
}

fn dirs_home() -> PathBuf {
    std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("/"))
}

async fn list() -> Response {
    let registry = read_registry();
    let Some(mut state) = read_state().or_else(|| registry.as_ref().map(|_| json!({"measured": true, "tools": {}}))) else {
        return Json(json!({
            "measured": false, "n_considered": 0, "tools": [],
            "why_unmeasured": "the installer has not run on this machine (scripts/tools/sync.py; ~/.amux/tools/state.json is missing)",
        }))
        .into_response();
    };
    // Every registry app is listed; one the installer has not reached yet reads
    // as not built rather than missing.
    let reg_tools = registry.as_ref().and_then(|r| r.get("tools")).and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(map) = state.get_mut("tools").and_then(Value::as_object_mut) {
        for (id, rt) in &reg_tools {
            let e = map.entry(id.clone()).or_insert_with(|| json!({"verdict": "tool_not_installed"}));
            for k in ["label", "group", "native", "also", "repo", "source", "homepage"] {
                if e.get(k).is_none() {
                    if let Some(v) = rt.get(k) { e[k] = v.clone(); }
                }
            }
        }
    }
    let chosen = read_chosen();
    let installing = INSTALLING.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let failed = FAILED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut tools = Vec::new();
    if let Some(map) = state.get("tools").and_then(Value::as_object) {
        for (id, t) in map {
            if !valid_id(id) {
                continue;
            }
            let web = t.get("web").filter(|w| w.is_object());
            let cli = t.get("cli").filter(|c| c.is_object());
            let web_live = web.is_some() && tools_root().join(id).join("web/current/index.html").is_file();
            let pending: Vec<&Value> = [t.get("cli_pending"), t.get("web_pending")].into_iter().flatten().collect();
            let mut errors: Vec<Value> = [t.get("cli_error"), t.get("web_error"), t.get("app_error")].into_iter().flatten().cloned().collect();
            if let Some(why) = failed.get(id) {
                errors.push(json!(why));
            }
            // A vendor's own app (Blender): its program and version.
            let app = t.get("app").filter(|a| a.is_object())
                .filter(|a| a.get("path").and_then(Value::as_str).is_some_and(|p| std::path::Path::new(p).exists()));
            let reg = reg_tools.get(id);
            tools.push(json!({
                "id": id,
                "about": reg_tools.get(id).and_then(|r| r.get("about")),
                "repo": t.get("repo"),
                "registered": reg_tools.contains_key(id),
                // false: a tool workers call through MCP that edits no files
                // (Craft Anything). The Craft tab and Files leave it out.
                "files": reg_tools.get(id).and_then(|r| r.get("files")).and_then(Value::as_bool).unwrap_or(true),
                "folder": craft_dir(id).to_string_lossy(),
                "label": t.get("label"),
                "group": t.get("group"),
                "native": exts(id, t, "native"),
                "also": exts(id, t, "also"),
                "bridge": t.get("bridge"),
                "web": web_live,
                "web_url": if web_live { json!(format!("/tools/{id}/")) } else { Value::Null },
                "web_tag": web.and_then(|w| w.get("tag")),
                "cli": cli.is_some(),
                "cli_tag": cli.and_then(|c| c.get("tag")),
                "mcp_tools": cli.and_then(|c| c.get("mcp_tools")),
                "upstream": t.get("upstream"),
                "verdict": t.get("verdict"),
                "pending": pending,
                "errors": errors,
                "source": reg.and_then(|r| r.get("source")).cloned().unwrap_or(json!("build")),
                "homepage": reg.and_then(|r| r.get("homepage")),
                "app": app.is_some(),
                "app_path": app.and_then(|a| a.get("path")),
                "app_version": app.and_then(|a| a.get("version").or_else(|| a.get("tag"))),
                "installed": web_live || cli.is_some() || app.is_some(),
                // Opt-in: chosen in the Apps view, or (on a machine that never
                // chose) already installed.
                "chosen": chosen.as_ref().map(|c| c.contains(id)).unwrap_or_else(|| installed_any(t)),
                "installing": installing.contains(id),
            }));
        }
    }
    tools.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Json(json!({
        "measured": state.get("measured").and_then(Value::as_bool).unwrap_or(true),
        "n_considered": tools.len(),
        "checked_at": state.get("checked_at"),
        "mcp_registered": state.get("mcp_registered"),
        "registry": registry.is_some(),
        "chosen_recorded": chosen.is_some(),
        "tools": tools,
    }))
    .into_response()
}

/// The file extensions an installed app's browser build may save as bytes
/// through PUT /api/file (`content_base64`): its own and the ones it opens.
/// Only apps whose browser build is installed, since that is what saves.
pub fn writable_exts() -> Vec<String> {
    let Some(state) = read_state() else { return Vec::new() };
    let mut out = Vec::new();
    for (id, t) in state.get("tools").and_then(Value::as_object).into_iter().flatten() {
        // The build itself, not only its record: a download that failed or has
        // not finished leaves no index.html, and nothing could open such a file.
        if !valid_id(id) || !t.get("web").is_some_and(Value::is_object)
            || !tools_root().join(id).join("web/current/index.html").is_file()
        {
            continue;
        }
        for key in ["native", "also"] {
            out.extend(exts(id, t, key));
        }
    }
    out
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "webmanifest" => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

/// GET /tools/{id}/ and /tools/{id}/{*rest}: the app's installed browser build.
pub async fn serve_root(Path(id): Path<String>) -> Response {
    serve_file(&id, "index.html")
}

pub async fn serve(Path((id, rest)): Path<(String, String)>) -> Response {
    serve_file(&id, if rest.is_empty() { "index.html" } else { &rest })
}

fn serve_file(id: &str, rest: &str) -> Response {
    if !valid_id(id) || rest.split('/').any(|seg| seg == ".." || seg.starts_with('.')) || rest.contains('\\') {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let base = tools_root().join(id).join("web").join("current");
    let Ok(base) = base.canonicalize() else {
        tracing::info!(tool = id, verdict = "tool_web_not_installed", measured = true, n_considered = 1,
            "a tool's browser build was asked for and is not installed");
        return (StatusCode::NOT_FOUND, "this app's browser build is not installed; scripts/tools/sync.py installs it").into_response();
    };
    let Ok(file) = base.join(rest).canonicalize() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    if !file.starts_with(&base) || !file.is_file() {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let Ok(bytes) = std::fs::read(&file) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let ct = content_type(rest);
    // index.html names the hashed files of the build it belongs to, so it is
    // revalidated; the hashed files never change under their name.
    let cache = if rest.ends_with(".html") { "no-cache" } else { "public, max-age=31536000, immutable" };
    let mut resp = bytes.into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_paths_that_could_leave_the_build_are_refused() {
        assert!(valid_id("figcraft"));
        assert!(!valid_id("../x") && !valid_id("Fig") && !valid_id(""));
        for bad in ["../state.json", "a/../../x", ".hidden", "a\\b"] {
            let r = serve_file("figcraft", bad);
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{bad}");
        }
    }

    #[test]
    fn wasm_and_js_get_their_types() {
        assert_eq!(content_type("x_bg.wasm"), "application/wasm");
        assert_eq!(content_type("app-123.js"), "text/javascript; charset=utf-8");
        assert_eq!(content_type("index.html"), "text/html; charset=utf-8");
    }
}
