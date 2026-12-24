//! File opener routing: given a path and the client platform, returns ranked
//! openers (craft apps, native Mac apps, built-in viewers) filtered by what
//! is installed and by system resource pressure.
//!
//! GET /api/file-openers?path=<path>&platform=<mac|ios|browser>
//! GET /api/file-openers/capabilities

use super::AppState;
use axum::extract::Query;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(openers))
        .route("/capabilities", get(capabilities))
}

// ── Opener definitions ──────────────────────────────────────────────────

#[derive(Clone)]
struct OpenerDef {
    id: &'static str,
    label: &'static str,
    kind: &'static str, // "craft", "native_mac", "builtin", "ios_share"
    bundle_id: Option<&'static str>,
    app_path: Option<&'static str>,
    min_memory_pressure: u8, // max acceptable macOS pressure_level (1=normal, 2=warn, 4=crit)
    priority: u8,
}

fn ext_openers() -> Vec<(&'static [&'static str], Vec<OpenerDef>)> {
    vec![
        // PDF
        (&[".pdf"][..], vec![
            OpenerDef { id: "craft:pdfcraft", label: "PDF Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
            OpenerDef { id: "native:adobe-acrobat", label: "Adobe Acrobat", kind: "native_mac", bundle_id: Some("com.adobe.Acrobat.Pro"), app_path: Some("/Applications/Adobe Acrobat Reader.app"), min_memory_pressure: 2, priority: 2 },
            OpenerDef { id: "native:preview", label: "Preview", kind: "native_mac", bundle_id: Some("com.apple.Preview"), app_path: Some("/System/Applications/Preview.app"), min_memory_pressure: 4, priority: 5 },
            OpenerDef { id: "builtin:pdf-viewer", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Spreadsheets
        (&[".xlsx", ".xls"][..], vec![
            OpenerDef { id: "craft:gridcraft", label: "Grid Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
            OpenerDef { id: "native:excel", label: "Microsoft Excel", kind: "native_mac", bundle_id: Some("com.microsoft.Excel"), app_path: Some("/Applications/Microsoft Excel.app"), min_memory_pressure: 2, priority: 2 },
            OpenerDef { id: "native:numbers", label: "Numbers", kind: "native_mac", bundle_id: Some("com.apple.iWork.Numbers"), app_path: Some("/Applications/Numbers.app"), min_memory_pressure: 2, priority: 3 },
            OpenerDef { id: "builtin:xlsx-viewer", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // CSV (lighter)
        (&[".csv"][..], vec![
            OpenerDef { id: "craft:gridcraft", label: "Grid Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 2 },
            OpenerDef { id: "native:excel", label: "Microsoft Excel", kind: "native_mac", bundle_id: Some("com.microsoft.Excel"), app_path: Some("/Applications/Microsoft Excel.app"), min_memory_pressure: 2, priority: 3 },
            OpenerDef { id: "native:numbers", label: "Numbers", kind: "native_mac", bundle_id: Some("com.apple.iWork.Numbers"), app_path: Some("/Applications/Numbers.app"), min_memory_pressure: 2, priority: 4 },
            OpenerDef { id: "builtin:csv-viewer", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // ODS
        (&[".ods"][..], vec![
            OpenerDef { id: "craft:gridcraft", label: "Grid Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
            OpenerDef { id: "native:numbers", label: "Numbers", kind: "native_mac", bundle_id: Some("com.apple.iWork.Numbers"), app_path: Some("/Applications/Numbers.app"), min_memory_pressure: 2, priority: 3 },
            OpenerDef { id: "builtin:xlsx-viewer", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Word documents
        (&[".docx", ".doc"][..], vec![
            OpenerDef { id: "craft:wordcraft", label: "Word Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
            OpenerDef { id: "native:word", label: "Microsoft Word", kind: "native_mac", bundle_id: Some("com.microsoft.Word"), app_path: Some("/Applications/Microsoft Word.app"), min_memory_pressure: 2, priority: 2 },
            OpenerDef { id: "native:pages", label: "Pages", kind: "native_mac", bundle_id: Some("com.apple.iWork.Pages"), app_path: Some("/Applications/Pages.app"), min_memory_pressure: 2, priority: 3 },
            OpenerDef { id: "builtin:office-preview", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // RTF / ODT
        (&[".rtf", ".odt"][..], vec![
            OpenerDef { id: "craft:wordcraft", label: "Word Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
            OpenerDef { id: "native:pages", label: "Pages", kind: "native_mac", bundle_id: Some("com.apple.iWork.Pages"), app_path: Some("/Applications/Pages.app"), min_memory_pressure: 2, priority: 3 },
            OpenerDef { id: "builtin:office-preview", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Presentations
        (&[".pptx", ".ppt"][..], vec![
            OpenerDef { id: "craft:deckcraft", label: "Deck Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
            OpenerDef { id: "native:powerpoint", label: "Microsoft PowerPoint", kind: "native_mac", bundle_id: Some("com.microsoft.Powerpoint"), app_path: Some("/Applications/Microsoft PowerPoint.app"), min_memory_pressure: 2, priority: 2 },
            OpenerDef { id: "native:keynote", label: "Keynote", kind: "native_mac", bundle_id: Some("com.apple.iWork.Keynote"), app_path: Some("/Applications/Keynote.app"), min_memory_pressure: 2, priority: 3 },
            OpenerDef { id: "builtin:office-preview", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Keynote
        (&[".key"][..], vec![
            OpenerDef { id: "native:keynote", label: "Keynote", kind: "native_mac", bundle_id: Some("com.apple.iWork.Keynote"), app_path: Some("/Applications/Keynote.app"), min_memory_pressure: 1, priority: 1 },
            OpenerDef { id: "builtin:office-preview", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Pages
        (&[".pages"][..], vec![
            OpenerDef { id: "native:pages", label: "Pages", kind: "native_mac", bundle_id: Some("com.apple.iWork.Pages"), app_path: Some("/Applications/Pages.app"), min_memory_pressure: 1, priority: 1 },
            OpenerDef { id: "builtin:office-preview", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Numbers
        (&[".numbers"][..], vec![
            OpenerDef { id: "native:numbers", label: "Numbers", kind: "native_mac", bundle_id: Some("com.apple.iWork.Numbers"), app_path: Some("/Applications/Numbers.app"), min_memory_pressure: 1, priority: 1 },
            OpenerDef { id: "builtin:xlsx-viewer", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Video
        (&[".mp4", ".mov", ".mkv", ".avi", ".webm", ".m4v"][..], vec![
            OpenerDef { id: "native:iina", label: "IINA", kind: "native_mac", bundle_id: Some("com.colliderli.iina"), app_path: Some("/Applications/IINA.app"), min_memory_pressure: 2, priority: 2 },
            OpenerDef { id: "native:vlc", label: "VLC", kind: "native_mac", bundle_id: Some("org.videolan.vlc"), app_path: Some("/Applications/VLC.app"), min_memory_pressure: 2, priority: 3 },
            OpenerDef { id: "builtin:video-player", label: "Built-in player", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Audio
        (&[".mp3", ".wav", ".flac", ".m4a", ".aac", ".ogg"][..], vec![
            OpenerDef { id: "builtin:audio-player", label: "Built-in player", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Images (raster)
        (&[".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".ico", ".tiff", ".heic"][..], vec![
            OpenerDef { id: "craft:photocraft", label: "Photo Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 3 },
            OpenerDef { id: "native:preview", label: "Preview", kind: "native_mac", bundle_id: Some("com.apple.Preview"), app_path: Some("/System/Applications/Preview.app"), min_memory_pressure: 4, priority: 5 },
            OpenerDef { id: "builtin:image-viewer", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // SVG
        (&[".svg"][..], vec![
            OpenerDef { id: "craft:vectorcraft", label: "Vector Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 2 },
            OpenerDef { id: "builtin:image-viewer", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // PSD
        (&[".psd"][..], vec![
            OpenerDef { id: "craft:photocraft", label: "Photo Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
            OpenerDef { id: "native:preview", label: "Preview", kind: "native_mac", bundle_id: Some("com.apple.Preview"), app_path: Some("/System/Applications/Preview.app"), min_memory_pressure: 4, priority: 5 },
            OpenerDef { id: "builtin:image-viewer", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Ebooks
        (&[".epub"][..], vec![
            OpenerDef { id: "native:books", label: "Books", kind: "native_mac", bundle_id: Some("com.apple.iBooksX"), app_path: Some("/System/Applications/Books.app"), min_memory_pressure: 2, priority: 2 },
            OpenerDef { id: "builtin:ebook-reader", label: "Built-in reader", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Lottie
        (&[".lottie", ".json"][..], vec![
            OpenerDef { id: "craft:effectcraft", label: "Effect Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 5 },
            OpenerDef { id: "builtin:text-editor", label: "Built-in editor", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // DXF
        (&[".dxf"][..], vec![
            OpenerDef { id: "craft:cadcraft", label: "CAD Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
            OpenerDef { id: "builtin:text-editor", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // WAV (also in audio, but soundcraft can edit)
        (&[".wav"][..], vec![
            OpenerDef { id: "craft:soundcraft", label: "Sound Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 2 },
        ]),
        // DNG (raw photos)
        (&[".dng", ".cr2", ".nef", ".arw"][..], vec![
            OpenerDef { id: "craft:lightcraft", label: "Light Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
            OpenerDef { id: "native:preview", label: "Preview", kind: "native_mac", bundle_id: Some("com.apple.Preview"), app_path: Some("/System/Applications/Preview.app"), min_memory_pressure: 4, priority: 5 },
            OpenerDef { id: "builtin:image-viewer", label: "Built-in viewer", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
        // Figma / Sketch / XD
        (&[".fig", ".sketch", ".xd"][..], vec![
            OpenerDef { id: "craft:figcraft", label: "Fig Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
        ]),
        // InDesign
        (&[".idml"][..], vec![
            OpenerDef { id: "craft:designcraft", label: "Design Craft", kind: "craft", bundle_id: None, app_path: None, min_memory_pressure: 2, priority: 1 },
        ]),
        // Text/code (always built-in)
        (&[".md", ".txt", ".yaml", ".yml", ".toml", ".css", ".js", ".ts", ".rs", ".py", ".go", ".html", ".xml"][..], vec![
            OpenerDef { id: "builtin:text-editor", label: "Built-in editor", kind: "builtin", bundle_id: None, app_path: None, min_memory_pressure: 4, priority: 10 },
        ]),
    ]
}

// ── Capability detection ────────────────────────────────────────────────

struct Capabilities {
    native_apps: Vec<NativeApp>,
    craft_tools: Vec<CraftTool>,
    resources: Resources,
    measured_at: Instant,
}

#[derive(Clone)]
struct NativeApp {
    id: String,
    label: String,
    bundle_id: String,
    path: String,
}

#[derive(Clone)]
struct CraftTool {
    id: String,
    label: String,
    native_exts: Vec<String>,
    also_exts: Vec<String>,
    web_live: bool,
}

#[derive(Clone)]
struct Resources {
    memory_pressure: u8,
    memory_pressure_name: String,
    swap_used_mb: f64,
    disk_free_gb: f64,
    disk_state: String,
    constrained: bool,
}

static CAPS_CACHE: Mutex<Option<Capabilities>> = Mutex::new(None);
const CAPS_TTL_SECS: u64 = 60;

fn detect_native_apps() -> Vec<NativeApp> {
    let checks = [
        ("adobe-acrobat", "Adobe Acrobat Reader", "com.adobe.Acrobat.Pro", "/Applications/Adobe Acrobat Reader.app"),
        ("adobe-acrobat-dc", "Adobe Acrobat DC", "com.adobe.Acrobat.Pro", "/Applications/Adobe Acrobat DC/Adobe Acrobat.app"),
        ("excel", "Microsoft Excel", "com.microsoft.Excel", "/Applications/Microsoft Excel.app"),
        ("word", "Microsoft Word", "com.microsoft.Word", "/Applications/Microsoft Word.app"),
        ("powerpoint", "Microsoft PowerPoint", "com.microsoft.Powerpoint", "/Applications/Microsoft PowerPoint.app"),
        ("numbers", "Numbers", "com.apple.iWork.Numbers", "/Applications/Numbers.app"),
        ("pages", "Pages", "com.apple.iWork.Pages", "/Applications/Pages.app"),
        ("keynote", "Keynote", "com.apple.iWork.Keynote", "/Applications/Keynote.app"),
        ("preview", "Preview", "com.apple.Preview", "/System/Applications/Preview.app"),
        ("vlc", "VLC", "org.videolan.vlc", "/Applications/VLC.app"),
        ("iina", "IINA", "com.colliderli.iina", "/Applications/IINA.app"),
        ("books", "Books", "com.apple.iBooksX", "/System/Applications/Books.app"),
        ("calibre", "calibre", "net.kovidgoyal.calibre", "/Applications/calibre.app"),
    ];
    let mut apps = Vec::new();
    for (id, label, bundle_id, path) in checks {
        if Path::new(path).exists() {
            apps.push(NativeApp {
                id: id.to_string(),
                label: label.to_string(),
                bundle_id: bundle_id.to_string(),
                path: path.to_string(),
            });
        }
    }
    apps
}

fn detect_craft_tools() -> Vec<CraftTool> {
    let state_path = crate::config::amux_home().join("tools/state.json");
    let Ok(text) = std::fs::read_to_string(&state_path) else { return Vec::new() };
    let Ok(state): Result<Value, _> = serde_json::from_str(&text) else { return Vec::new() };
    let Some(tools) = state.get("tools").and_then(Value::as_object) else { return Vec::new() };
    let tools_root = crate::config::amux_home().join("tools");
    let mut out = Vec::new();
    for (id, t) in tools {
        let web_live = t.get("web").is_some_and(Value::is_object)
            && tools_root.join(id).join("web/current/index.html").is_file();
        let native_exts: Vec<String> = t.get("native").and_then(Value::as_array)
            .into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
        let also_exts: Vec<String> = t.get("also").and_then(Value::as_array)
            .into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
        if !web_live && native_exts.is_empty() && also_exts.is_empty() { continue; }
        out.push(CraftTool {
            id: id.clone(),
            label: t.get("label").and_then(Value::as_str).unwrap_or(id).to_string(),
            native_exts,
            also_exts,
            web_live,
        });
    }
    out
}

fn detect_resources() -> Resources {
    let mem = super::health::mem_health();
    let disk = super::health::disk_health();
    let pressure = mem.pressure_level.unwrap_or(1) as u8;
    let pressure_name = mem.pressure.to_string();
    let swap = mem.swap_used_mb.unwrap_or(0.0);
    let disk_free = disk.free_gb.unwrap_or(0.0);
    let disk_state = disk.state.to_string();
    let constrained = pressure >= 2 || disk_state == "critical" || (disk_free < 5.0 && disk_state != "unknown");
    Resources { memory_pressure: pressure, memory_pressure_name: pressure_name, swap_used_mb: swap, disk_free_gb: disk_free, disk_state, constrained }
}

fn get_capabilities() -> (Vec<NativeApp>, Vec<CraftTool>, Resources) {
    let Ok(mut guard) = CAPS_CACHE.lock() else {
        return (Vec::new(), Vec::new(), detect_resources());
    };
    if let Some(c) = guard.as_ref() {
        if c.measured_at.elapsed().as_secs() < CAPS_TTL_SECS {
            return (c.native_apps.clone(), c.craft_tools.clone(), c.resources.clone());
        }
    }
    let native = detect_native_apps();
    let craft = detect_craft_tools();
    let resources = detect_resources();
    *guard = Some(Capabilities {
        native_apps: native.clone(),
        craft_tools: craft.clone(),
        resources: resources.clone(),
        measured_at: Instant::now(),
    });
    (native, craft, resources)
}

// ── User preferences ────────────────────────────────────────────────────

fn read_user_prefs() -> Option<Value> {
    let path = crate::config::amux_home().join("file-openers.json");
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

// ── Endpoint: GET /api/file/openers ─────────────────────────────────────

#[derive(Deserialize)]
struct OpenersQuery {
    path: Option<String>,
    platform: Option<String>,
}

async fn openers(Query(q): Query<OpenersQuery>) -> Response {
    let path = q.path.unwrap_or_default();
    let platform = q.platform.as_deref().unwrap_or("browser");

    let ext = Path::new(&path)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();

    if ext.is_empty() {
        return Json(json!({
            "openers": [],
            "recommended": null,
            "platform": platform,
            "resources": null,
            "measured": true,
            "n_considered": 0,
            "why_empty": "no file extension"
        })).into_response();
    }

    let (native_apps, craft_tools, resources) = get_capabilities();
    let prefs = read_user_prefs();
    let all_defs = ext_openers();

    let mut candidates: Vec<OpenerDef> = Vec::new();
    for (exts, defs) in &all_defs {
        if exts.iter().any(|e| *e == ext) {
            candidates.extend(defs.iter().cloned());
        }
    }

    // deduplicate by id (keep first / highest priority)
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|c| seen.insert(c.id));

    let n_considered = candidates.len();

    // filter by platform
    candidates.retain(|c| match c.kind {
        "native_mac" => platform == "mac",
        "craft" => platform == "mac" || platform == "browser",
        "ios_share" => platform == "ios",
        "builtin" => true,
        _ => true,
    });

    // filter by what is installed
    candidates.retain(|c| match c.kind {
        "native_mac" => {
            if let Some(app_path) = c.app_path {
                native_apps.iter().any(|a| a.path == app_path)
            } else { false }
        }
        "craft" => {
            let craft_id = c.id.strip_prefix("craft:").unwrap_or("");
            craft_tools.iter().any(|t| t.id == craft_id && t.web_live
                && (t.native_exts.iter().any(|e| *e == ext)
                    || t.also_exts.iter().any(|e| *e == ext)))
        }
        "builtin" => true,
        _ => true,
    });

    // filter by resource pressure
    if resources.constrained {
        candidates.retain(|c| c.min_memory_pressure >= 4);
    }

    // sort by priority
    candidates.sort_by_key(|c| c.priority);

    // apply user preference override
    let pref_id = prefs.as_ref()
        .and_then(|p| p.get("overrides"))
        .and_then(Value::as_object)
        .and_then(|o| o.get(&ext))
        .and_then(Value::as_str);
    if let Some(pid) = pref_id {
        if let Some(pos) = candidates.iter().position(|c| c.id == pid) {
            let moved = candidates.remove(pos);
            candidates.insert(0, moved);
        }
    }

    let recommended = candidates.first().map(|c| c.id);

    let openers_json: Vec<Value> = candidates.iter().map(|c| {
        let mut o = json!({
            "id": c.id,
            "label": c.label,
            "kind": c.kind,
            "priority": c.priority,
        });
        if let Some(bid) = c.bundle_id {
            o["bundle_id"] = json!(bid);
        }
        o
    }).collect();

    Json(json!({
        "openers": openers_json,
        "recommended": recommended,
        "platform": platform,
        "ext": ext,
        "resources": {
            "memory_pressure": resources.memory_pressure,
            "memory_pressure_name": resources.memory_pressure_name,
            "swap_used_mb": resources.swap_used_mb,
            "disk_free_gb": resources.disk_free_gb,
            "disk_state": resources.disk_state,
            "constrained": resources.constrained,
        },
        "measured": true,
        "n_considered": n_considered,
    })).into_response()
}

// ── Endpoint: GET /api/file/openers/capabilities ────────────────────────

async fn capabilities() -> Response {
    let (native_apps, craft_tools, resources) = get_capabilities();

    let native_json: Vec<Value> = native_apps.iter().map(|a| json!({
        "id": a.id,
        "label": a.label,
        "bundle_id": a.bundle_id,
        "path": a.path,
    })).collect();

    let craft_json: Vec<Value> = craft_tools.iter().filter(|t| t.web_live).map(|t| json!({
        "id": t.id,
        "label": t.label,
        "native_exts": t.native_exts,
        "also_exts": t.also_exts,
    })).collect();

    let n = native_json.len() + craft_json.len();

    Json(json!({
        "native_apps": native_json,
        "craft_tools": craft_json,
        "resources": {
            "memory_pressure": resources.memory_pressure,
            "memory_pressure_name": resources.memory_pressure_name,
            "swap_used_mb": resources.swap_used_mb,
            "disk_free_gb": resources.disk_free_gb,
            "disk_state": resources.disk_state,
            "constrained": resources.constrained,
        },
        "measured": true,
        "n_considered": n,
    })).into_response()
}
