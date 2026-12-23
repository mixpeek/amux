//! Outside apps (docs/design/external-tools.md): what is installed, and each
//! app's browser build, served from this origin so the Files view can host it
//! in an iframe and pass it files over `craft-web-host` (same-origin only).
//!
//! The installer (scripts/tools/sync.py) owns `~/.amux/tools`: it writes
//! `state.json` and switches `<id>/web/current` by rename. This module only
//! reads them, so a half-installed build is never served.

use super::AppState;
use axum::extract::Path;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(list))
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
    let text = std::fs::read_to_string(tools_root().join("lib/registry.json")).ok()?;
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
            for k in ["label", "group", "native", "also", "repo"] {
                if e.get(k).is_none() {
                    if let Some(v) = rt.get(k) { e[k] = v.clone(); }
                }
            }
        }
    }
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
            let errors: Vec<&Value> = [t.get("cli_error"), t.get("web_error")].into_iter().flatten().collect();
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
