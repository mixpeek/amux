//! Outside apps (docs/design/external-tools.md): what is installed, and each
//! app's browser build, served on an origin of its own (`origin_routes`) and framed
//! by the Files view, which passes it files over `craft-web-host`.
//!
//! The installer (scripts/tools/sync.py) owns `~/.amux/tools`: it writes
//! `state.json` and switches `<id>/web/current` by rename. This module only
//! reads them, so a half-installed build is never served.

use super::static_files::apps_origin;
use super::AppState;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;
use tower_http::compression::{predicate::{DefaultPredicate, Predicate}, CompressionLayer};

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

/// The newest install of each app: running, failed or done (api/ops.rs).
async fn installs(state: &AppState) -> std::collections::HashMap<String, Value> {
    match state.store.read_async(|c| Ok(super::ops::latest(c, "tool.install")?)).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "tool_installs_unread", "which apps are installing could not be read");
            Default::default()
        }
    }
}

/// The step a running install is on, which the installer writes as it goes
/// (sync.py `progress`): step, part of parts, and a download's bytes and total.
/// None until its first step, or with an installer too old to say.
fn read_progress(id: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(progress_path(id)).ok()?).ok()?;
    v.get("step")?.as_str()?;
    Some(json!({"step": v["step"], "part": v["part"], "parts": v["parts"], "bytes": v["bytes"], "total": v["total"]}))
}

fn progress_path(id: &str) -> PathBuf {
    tools_root().join("progress").join(format!("{id}.json"))
}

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
/// shows `installing` and its `progress` until it ends, then the app or its error.
async fn install(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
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
    if crate::runtime_jobs::tools_sync::find_script().is_none() {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "chosen": true,
            "error": "the installer (scripts/tools/sync.py) is not on this machine; the app installs when it is"}))).into_response();
    }
    clear_progress(&id);
    super::ops::start_response(&state, super::ops::Spec {
        kind: "tool.install", key: &id, title: format!("Install {}", label_of(&id)), open: "#view=craft", params: Value::Null,
    }).await
}

/// A run that was killed, or an attempt before this one, leaves its last step behind.
fn clear_progress(id: &str) {
    if let Err(e) = std::fs::remove_file(progress_path(id)) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(app = %id, error = %e, measured = true, n_considered = 1, verdict = "tool_progress_not_cleared",
                "an earlier install's last step could not be cleared; it shows until this one reports its own");
        }
    }
}

fn label_of(id: &str) -> String {
    let own = |v: &Value| v["tools"][id]["label"].as_str().map(str::to_string);
    read_registry().as_ref().and_then(own).or_else(|| own(&SHIPPED)).unwrap_or_else(|| id.to_string())
}

/// One attempt at an install (kind `tool.install`). The installer keeps what it
/// finished, so running it again after a cut or a failed download is safe.
pub(crate) fn run_install(ctx: super::ops::Ctx) -> super::ops::Work {
    use super::ops::Fail;
    Box::pin(async move {
        clear_progress(&ctx.key);
        let mut cmd = sync_command(&["--only", &ctx.key])
            .ok_or_else(|| Fail::Final("the installer (scripts/tools/sync.py) is not on this machine".into()))?;
        let child = cmd.spawn().map_err(|e| Fail::Final(format!("python3 could not start: {e}")))?;
        let out = child.wait_with_output().await.map_err(|e| Fail::Retry(e.to_string()))?;
        if out.status.success() {
            return Ok(json!({"installed": ctx.key}));
        }
        Err(Fail::Retry(String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("the installer failed").chars().take(300).collect()))
    })
}

/// `DELETE /api/tools/{id}/install`: opt out. The app's builds go; the files
/// made with it (~/Craft/<id>) stay.
async fn uninstall(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = person_only(&headers) {
        return r;
    }
    if !valid_id(&id) {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "not an app id"}))).into_response();
    }
    if installs(&state).await.get(&id).is_some_and(super::ops::is_live) {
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

/// One line of an app's guidance: the installer's registry, else the one this
/// server was built with, so an older checkout still says what an app is for.
fn guide(id: &str, reg: Option<&Value>, key: &str) -> Value {
    reg.and_then(|r| r.get(key)).or_else(|| SHIPPED["tools"][id].get(key)).cloned().unwrap_or(Value::Null)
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

async fn list(State(app): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    let registry = read_registry();
    // Where the browser builds are served: an origin of their own, never this one.
    let origin = apps_origin::craft_url(&headers, &uri);
    if let Err(why) = &origin {
        tracing::warn!(why, verdict = "tools_no_craft_origin", measured = true, n_considered = 1,
            "Craft apps cannot open in the browser: this server has no address for them");
    }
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
    let installs = installs(&app).await;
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
            // An app removed since is not one that failed to install.
            let wanted = chosen.as_ref().is_none_or(|c| c.contains(id));
            if let Some(why) = installs.get(id).filter(|op| wanted && op["phase"] == "failed").and_then(|op| op["error"].as_str()) {
                errors.push(json!(why));
            }
            // A vendor's own app (Blender): its program and version.
            let app = t.get("app").filter(|a| a.is_object())
                .filter(|a| a.get("path").and_then(Value::as_str).is_some_and(|p| std::path::Path::new(p).exists()));
            let reg = reg_tools.get(id);
            tools.push(json!({
                "id": id,
                "about": reg_tools.get(id).and_then(|r| r.get("about")),
                // Which app for what, written once in the registry.
                "use_for": guide(id, reg_tools.get(id), "use_for"),
                "instead": guide(id, reg_tools.get(id), "instead"),
                "saves": guide(id, reg_tools.get(id), "saves"),
                "limits": guide(id, reg_tools.get(id), "limits"),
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
                // Openable here: a build, and an address to run it at (else `web_off` says why).
                "web": web_live && origin.is_ok(),
                "web_url": origin.as_ref().ok().filter(|_| web_live).map(|o| format!("{o}/{id}/")),
                "web_off": origin.as_ref().err().filter(|_| web_live),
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
                "installing": installs.get(id).is_some_and(super::ops::is_live),
                "progress": if installs.get(id).is_some_and(super::ops::is_live) { read_progress(id) } else { None },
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

/// What an app exports, beside the formats it opens. Such a file may be written
/// as bytes only as a new one (`create_only`), never over what is there.
const EXPORTS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".webp", ".gif", ".tif", ".tiff", ".exr", ".hdr", ".tga", ".svg", ".pdf",
    ".mp4", ".mov", ".webm", ".wav", ".mp3", ".flac", ".ogg", ".mid", ".midi", ".json", ".lottie", ".zip",
    ".obj", ".mtl", ".gltf", ".glb", ".stl", ".step", ".stp", ".dxf", ".ply", ".usdz",
];

/// Whether a new file of this type may be written for an app: some app's browser
/// build is installed, and it is a picture, film, sound, model or document.
pub fn exportable(ext: &str) -> bool {
    EXPORTS.contains(&ext) && !writable_exts().is_empty()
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

// ---- Where an app's browser build runs ---------------------------------------
//
// On an origin of its own (static_files/apps_origin.rs `craft_url`), never the dashboard's: an
// app served beside the dashboard could read its page and call the API as the
// signed-in person (mixpeek-security, 2026-12-25). The dashboard frames
// `<app>/amux-shell.html`, which frames the app and passes a short list of
// messages between the two (static/craft-shell.js). An app answers only a parent
// on its own origin, which the shell is.

const SHELL: &str = "amux-shell.html";
const SHELL_JS: &str = "amux-shell.js";

/// The Craft listener's routes: the browser builds, each in its own folder.
pub(crate) fn origin_routes() -> Router {
    Router::new()
        .route("/{id}/{*rest}", get(serve))
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found") })
        .layer(CompressionLayer::new().compress_when(DefaultPredicate::new().and(may_compress)))
}

async fn serve(Path((id, rest)): Path<(String, String)>, uri: Uri, headers: HeaderMap) -> Response {
    // Before the policy: the name goes into it, and one with a `;` would add rules.
    if !valid_id(&id) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    // A service worker outlives the page and would see the next file opened.
    // No app needs one here: amux keeps the builds.
    if headers.contains_key("service-worker") {
        return (StatusCode::FORBIDDEN, "Craft apps run without a service worker").into_response();
    }
    let origin = match apps_origin::craft_url(&headers, &uri) {
        Ok(o) => o,
        Err(why) => return (StatusCode::SERVICE_UNAVAILABLE, why).into_response(),
    };
    let dashboards = apps_origin::dashboard_origins(&headers, &uri);
    let mut resp = if rest == SHELL { shell(&id, &dashboards) } else { serve_file(&id, &rest, &uri, &headers).await };
    // On every response, a script's included: a worker takes the policy of its own file.
    match HeaderValue::from_str(&policy(&format!("{origin}/{id}/"), &origin, &dashboards, rest == SHELL)) {
        Ok(v) => { resp.headers_mut().insert(header::CONTENT_SECURITY_POLICY, v); }
        Err(_) => return (StatusCode::BAD_REQUEST, "this address cannot be served").into_response(),
    }
    resp.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    resp
}

/// What an app's page may reach: its own files and nothing else. Not the
/// dashboard, not another Craft app (`own` is one app's folder),
/// not the internet, so FigCraft's online sharing is off. A peer connection
/// (WebRTC) is the one way out no policy closes. It cannot frame, post a
/// form or be framed by anything but the shell and the dashboard.
fn policy(own: &str, origin: &str, dashboards: &[String], shell: bool) -> String {
    let dashboards = dashboards.join(" ");
    let (frames, ancestors) = if shell { (own, dashboards) } else { ("'none'", format!("{origin} {dashboards}")) };
    let ancestors = if ancestors.trim().is_empty() { "'none'" } else { ancestors.trim() };
    format!("default-src 'none'; script-src {own} 'unsafe-inline' 'wasm-unsafe-eval' blob:; worker-src {own} blob:; \
        style-src {own} 'unsafe-inline'; img-src {own} data: blob:; media-src {own} data: blob:; font-src {own} data: blob:; \
        connect-src {own} data: blob:; manifest-src {own}; frame-src {frames}; frame-ancestors {ancestors}; \
        object-src 'none'; form-action 'none'; base-uri {own}")
}

/// The page the dashboard frames. The dashboard's address comes from the server,
/// so the shell never takes a page's word for who it is.
fn shell(id: &str, dashboards: &[String]) -> Response {
    let html = format!("<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
        <title>{id}</title><style>html,body{{margin:0;height:100%;overflow:hidden}}iframe{{display:block;width:100%;height:100%;border:0}}</style></head>\
        <body><script src=\"{SHELL_JS}?v={}\" data-app=\"{id}\" data-dashboards=\"{}\"></script></body></html>",
        amux_dashboard::asset_version(), dashboards.join(" "));
    // The app can reach this page's window, so it gives up peer connections too.
    let mut resp = without_peers(html.into_bytes()).into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Set on a response the router's gzip layer must leave alone (api/mod.rs).
#[derive(Clone, Copy)]
pub struct AsIs;

/// The router's compression rule: the default one, minus responses marked
/// [`AsIs`]. An app's program is 10 to 200 MB, and gzipping it again for every
/// open was about a third of the wait (2026-12-24, docs/design/external-tools.md).
pub fn may_compress(_: StatusCode, _: axum::http::Version, _: &HeaderMap, ext: &axum::http::Extensions) -> bool {
    ext.get::<AsIs>().is_none()
}

/// The page's own script for an app with no `craft-web-host` of its own
/// (registry `"bridge": "amux-page"`; static/craft-bridge.js says how it works).
const BRIDGE: &str = "amux-bridge.js";

fn with_bridge(id: &str, html: Vec<u8>) -> Vec<u8> {
    let tool = &SHIPPED["tools"][id];
    if tool["bridge"] != "amux-page" {
        return html;
    }
    let text = String::from_utf8_lossy(&html);
    // First in <head>: it has to see the listeners the app adds as it starts.
    let Some(at) = text.find("<head").and_then(|h| text[h..].find('>').map(|e| h + e + 1)) else {
        tracing::warn!(tool = id, verdict = "tool_bridge_no_head", measured = true, n_considered = 1,
            "the app's page has no <head>, so it cannot be given amux's file bridge and will not open files");
        return html;
    };
    let mut flags = String::new();
    if tool["start_dialog"].is_object() {
        let value = tool["start_dialog"].to_string().replace('&', "&amp;").replace('"', "&quot;");
        flags.push_str(&format!(" data-start-dialog=\"{value}\""));
    }
    if tool["own_save_name"] == true {
        flags.push_str(" data-own-save-name");
    }
    let native: Vec<&str> = tool["native"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let tag = format!("<script src=\"{BRIDGE}?v={}\" data-app=\"{id}\" data-native=\"{}\"{flags}></script>",
        amux_dashboard::asset_version(), native.join(" "));
    format!("{}{tag}{}", &text[..at], &text[at..]).into_bytes()
}

/// Takes peer connections away from an app's page before its own code runs. They
/// are the one way out the policy does not close, and no pinned app needs them. A
/// determined app gets round this; a careless one does not (mixpeek-security).
fn without_peers(html: Vec<u8>) -> Vec<u8> {
    let text = String::from_utf8_lossy(&html);
    let Some(at) = text.find("<head").and_then(|h| text[h..].find('>').map(|e| h + e + 1)) else { return html };
    format!("{}<script>for (const k of ['RTCPeerConnection', 'webkitRTCPeerConnection']) delete window[k];</script>{}", &text[..at], &text[at..]).into_bytes()
}

/// Whether a build's file carries its content's hash in its path (Trunk's
/// `x-a270a93d6ad3629_bg.wasm`): 12 or more hex digits in a row, one a number.
/// Only such a file never changes under its name. `anicraft_bg.wasm`,
/// `filmcraft_web_bg.wasm` and `parts.txt` do, at every update.
fn hashed_name(rest: &str) -> bool {
    rest.split(|c: char| !c.is_ascii_hexdigit()).any(|run| run.len() >= 12 && run.bytes().any(|b| b.is_ascii_digit()))
}

/// Whether the browser asking is on this machine, by the name it asked for.
/// Bytes sent to itself cost less than compressing and inflating them.
/// A browser speaks HTTP/2 here, which names the host in the address, not a header.
fn same_machine(uri: &Uri, headers: &HeaderMap) -> bool {
    let host = super::static_files::request_authority(headers, uri).unwrap_or_default();
    let host = host.as_str();
    let name = if host.starts_with('[') { host.split(']').next().unwrap_or("") } else { host.split(':').next().unwrap_or("") };
    let name = name.trim_start_matches('[');
    name.eq_ignore_ascii_case("localhost") || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn accepts(headers: &HeaderMap, coding: &str) -> bool {
    headers.get_all(header::ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|p| {
        let mut parts = p.split(';').map(str::trim);
        parts.next().is_some_and(|c| c.eq_ignore_ascii_case(coding)) && !parts.any(|q| matches!(q, "q=0" | "q=0.0" | "q=0.00" | "q=0.000"))
    })
}

async fn serve_file(id: &str, rest: &str, uri: &Uri, req: &HeaderMap) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "not found").into_response();
    if !valid_id(id) || rest.split('/').any(|seg| seg == ".." || seg.starts_with('.')) || rest.contains('\\') {
        return not_found();
    }
    let base = tools_root().join(id).join("web").join("current");
    let Ok(base) = base.canonicalize() else {
        tracing::info!(tool = id, verdict = "tool_web_not_installed", measured = true, n_considered = 1,
            "a tool's browser build was asked for and is not installed");
        return (StatusCode::NOT_FOUND, "this app's browser build is not installed; scripts/tools/sync.py installs it").into_response();
    };
    let set = |resp: &mut Response, ct: &'static str, cache: &'static str| {
        let h = resp.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    };
    const FOREVER: &str = "public, max-age=31536000, immutable";
    if rest == BRIDGE || rest == SHELL_JS {
        let Some(js) = amux_dashboard::asset(if rest == BRIDGE { "craft-bridge.js" } else { "craft-shell.js" }) else { return not_found() };
        let mut resp = js.into_owned().into_response();
        // Asked for with the dashboard's content version in its address.
        set(&mut resp, content_type(rest), FOREVER);
        return resp;
    }
    let Ok(file) = base.join(rest).canonicalize() else { return not_found() };
    if !file.starts_with(&base) || !file.is_file() {
        return not_found();
    }
    if rest.ends_with(".html") {
        let Ok(bytes) = tokio::fs::read(&file).await else { return not_found() };
        let page = without_peers(if rest == "index.html" { with_bridge(id, bytes) } else { bytes });
        let mut resp = page.into_response();
        set(&mut resp, content_type(rest), "no-cache");
        return resp;
    }
    // A file whose name can stay the same across updates is asked about each
    // time, and answered 304 while this build is the installed one.
    let hashed = hashed_name(rest);
    let build = base.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    // Weak: the raw and the compressed copy are the same file to a browser.
    let etag = format!("W/\"{build}\"");
    let cache = if hashed { FOREVER } else { "no-cache" };
    let known = req.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag));
    let etag = HeaderValue::from_str(&etag).ok();
    if known {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        set(&mut resp, content_type(rest), cache);
        if let Some(e) = etag { resp.headers_mut().insert(header::ETAG, e); }
        return resp;
    }
    let local = same_machine(uri, req);
    // The builder leaves `<file>.br` beside each large file.
    let packed = PathBuf::from(format!("{}.br", file.display()));
    let br = !local && accepts(req, "br") && packed.is_file();
    let Ok(f) = tokio::fs::File::open(if br { &packed } else { &file }).await else { return not_found() };
    let len = f.metadata().await.map(|m| m.len()).ok();
    let body = futures::stream::unfold(f, |mut f| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 256 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => { buf.truncate(n); Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(buf)), f)) }
            Err(e) => Some((Err(e), f)),
        }
    });
    // Fused: the router's gzip layer asks once more after the end, and an
    // unfold panics at that.
    let body = futures::StreamExt::fuse(body);
    let mut resp = axum::body::Body::from_stream(body).into_response();
    set(&mut resp, content_type(rest), cache);
    let h = resp.headers_mut();
    h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    if let Some(e) = etag { h.insert(header::ETAG, e); }
    if br { h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("br")); }
    if local || br {
        if let Some(n) = len { h.insert(header::CONTENT_LENGTH, HeaderValue::from(n)); }
        resp.extensions_mut().insert(AsIs);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ids_and_paths_that_could_leave_the_build_are_refused() {
        assert!(valid_id("figcraft"));
        assert!(!valid_id("../x") && !valid_id("Fig") && !valid_id(""));
        for bad in ["../state.json", "a/../../x", ".hidden", "a\\b"] {
            let r = serve_file("figcraft", bad, &Uri::from_static("/"), &HeaderMap::new()).await;
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{bad}");
        }
    }

    #[test]
    fn only_a_name_with_its_hash_is_kept_forever() {
        for yes in ["designcraft-web-a270a93d6ad3629_bg.wasm", "app/photocraft-web-5096e1ba37a9ce47.part-aa", "snippets/eframe-d31a8450ea12dfc1/inline0.js"] {
            assert!(hashed_name(yes), "{yes}");
        }
        for no in ["anicraft_bg.wasm", "anicraft.js", "filmcraft_web_bg.wasm", "app/parts.txt", "effectcraft_web.js", "guide/index.html"] {
            assert!(!hashed_name(no), "{no}");
        }
    }

    #[test]
    fn only_an_app_without_a_bridge_gets_ours_first_in_its_head() {
        let page = b"<!doctype html><html><head lang=x><script>app()</script></head></html>".to_vec();
        let out = String::from_utf8(with_bridge("anicraft", page.clone())).unwrap();
        let (ours, theirs) = (out.find(BRIDGE).expect("injected"), out.find("app()").unwrap());
        assert!(ours < theirs, "{out}");
        assert!(out.contains("data-app=\"anicraft\" data-native=\".anicraft\""), "{out}");
        assert!(!out.contains("data-start-dialog"), "{out}");
        let home = String::from_utf8(with_bridge("materialcraft", page.clone())).unwrap();
        assert!(home.contains("data-start-dialog=\"{&quot;") && home.contains("showHome = false"), "{home}");
        assert_eq!(with_bridge("figcraft", page.clone()), page, "FigCraft speaks for itself");
        assert_eq!(with_bridge("no-such-app", page.clone()), page);
        assert_eq!(with_bridge("anicraft", b"<p>no head".to_vec()), b"<p>no head");
    }

    #[test]
    fn peer_connections_go_before_the_apps_own_code() {
        let page = String::from_utf8(without_peers(with_bridge("anicraft", b"<html><head><script>app()</script></head></html>".to_vec()))).unwrap();
        let gone = page.find("RTCPeerConnection").expect("removed");
        assert!(gone < page.find(BRIDGE).unwrap() && gone < page.find("app()").unwrap(), "{page}");
        assert_eq!(without_peers(b"<p>no head".to_vec()), b"<p>no head");
    }

    #[test]
    fn an_apps_page_reaches_its_own_folder_and_nothing_else() {
        let own = "https://mac:8925/figcraft/";
        let dash = vec!["https://mac:8824".to_string()];
        let rule = |p: &str, name: &str| p.split(';').map(str::trim).find_map(|d| d.strip_prefix(name).map(|v| v.trim().to_string())).unwrap_or_else(|| panic!("no {name}: {p}"));
        let app = policy(own, "https://mac:8925", &dash, false);
        assert_eq!(rule(&app, "connect-src"), format!("{own} data: blob:"));
        assert_eq!(rule(&app, "default-src"), "'none'");
        assert_eq!(rule(&app, "frame-src"), "'none'");
        assert_eq!(rule(&app, "form-action"), "'none'");
        assert_eq!(rule(&app, "frame-ancestors"), "https://mac:8925 https://mac:8824");
        // The dashboard is named only as what may frame the page.
        assert_eq!(app.matches("https://mac:8824").count(), 1, "{app}");
        let shell = policy(own, "https://mac:8925", &dash, true);
        assert_eq!(rule(&shell, "frame-src"), own);
        assert_eq!(rule(&shell, "frame-ancestors"), "https://mac:8824");
        assert_eq!(rule(&policy(own, "https://mac:8925", &[], true), "frame-ancestors"), "'none'", "no known dashboard: nothing may frame it");
    }

    #[test]
    fn this_machine_is_told_by_the_name_it_asked_for() {
        let h = |host: &str| { let mut m = HeaderMap::new(); m.insert(header::HOST, HeaderValue::from_str(host).unwrap()); m };
        for yes in ["localhost:8824", "127.0.0.1:8824", "[::1]:8824", "LOCALHOST"] { assert!(same_machine(&Uri::from_static("/x"), &h(yes)), "{yes}"); }
        for no in ["mac.tail1234.ts.net", "192.168.1.4:8824", "localhost.example.com", ""] { assert!(!same_machine(&Uri::from_static("/x"), &h(no)), "{no}"); }
        // HTTP/2: no Host header at all.
        assert!(same_machine(&Uri::from_static("https://localhost:8824/x"), &HeaderMap::new()));
        assert!(!same_machine(&Uri::from_static("https://mac.tail1234.ts.net/x"), &HeaderMap::new()));
        let mut m = HeaderMap::new();
        m.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip, br;q=0.9, zstd;q=0"));
        assert!(accepts(&m, "br") && accepts(&m, "gzip") && !accepts(&m, "zstd") && !accepts(&m, "deflate"));
    }

    #[test]
    fn wasm_and_js_get_their_types() {
        assert_eq!(content_type("x_bg.wasm"), "application/wasm");
        assert_eq!(content_type("app-123.js"), "text/javascript; charset=utf-8");
        assert_eq!(content_type("index.html"), "text/html; charset=utf-8");
    }
}
