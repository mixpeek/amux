//! Branding / white-label API + the dynamic PWA manifest (Python
//! amux-server.py:67562 `/api/branding`, :66000 `/manifest.json`).
//!
//! - GET /api/branding — `brand_*` prefs (key minus the prefix) plus
//!   `icon_url`/`logo_url` when a custom asset file exists under
//!   `<amux_home>/branding/`.
//! - POST /api/branding — text prefs (name/tagline/color) upserted as
//!   `brand_<key>`; icon/logo accepted as data-URL or raw base64, sniffed by
//!   magic bytes (PNG/JPEG/WebP only; SVG is refused), capped at 5 MB, written to the
//!   branding dir replacing any older extension of the same asset.
//! - DELETE /api/branding — remove all `brand_*` prefs and asset files.
//! - GET /api/branding/asset/{fname} — serve an asset file. PUBLIC in Python
//!   (`_PUBLIC_PREFIXES`), because the SPA loads these via plain `<img src>`
//!   with no auth header — mounted outside require_bearer in api/mod.rs for
//!   the same reason.
//! - GET /manifest.json — the embedded manifest with `brand_name` /
//!   `brand_tagline` / `brand_color` overrides applied at serve time, so the
//!   installed PWA's name/color follow the pref (the extraction had left
//!   this file static). Python-parity: name becomes "<name> — <tagline>"
//!   when a tagline is set, short_name is the bare name, theme_color is the
//!   brand color; cached like Python's `_raw(cache=True)`.

use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::path::PathBuf;

use super::settings::amux_home;
use super::AppState;

/// Python `CC_BRANDING = CC_HOME / "branding"`.
fn branding_dir() -> PathBuf {
    amux_home().join("branding")
}

const ASSETS: [&str; 2] = ["icon", "logo"];
// SVG IS NOT AN ACCEPTED ASSET (mixpeek-security, sweep unit 56). An SVG can
// carry a script, and these files are served from the dashboard's own origin,
// so a worker that uploaded one ran script with the owner's session when the
// owner opened it. Raster types only, on upload and on serve.
const EXTS: [&str; 4] = [".png", ".jpg", ".jpeg", ".webp"];

fn content_type_for(ext: &str) -> &'static str {
    match ext {
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

async fn brand_prefs(state: &AppState) -> Result<Vec<(String, String)>, String> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(String, String)>> {
        let conn = store.read()?;
        let mut stmt = conn.prepare("SELECT key, value FROM prefs WHERE key LIKE 'brand_%'")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// `brand_%` prefs rows, and the `(<asset>_url, path)` pairs for assets that
/// exist on disk. Named because clippy's `type_complexity` refuses the tuple
/// inline, and the pair really is one return value with two halves.
type BrandPrefsAndAssets = (Vec<(String, String)>, Vec<(String, String)>);

/// The prefs read AND the on-disk asset probe, in ONE blocking hop.
///
/// AMUX-4768: the prefs query was already on `spawn_blocking`, but the asset
/// probe that follows it ran on the async runtime. It is up to
/// `ASSETS x EXTS` = 10 `stat(2)` calls, and it breaks early only on a HIT, so
/// an empty branding directory (this box's state, and the default) pays all ten
/// every request while holding a runtime thread.
///
/// That is what made the endpoint track host load. Measured over 48h against
/// `/api/health` as a control, from `_amux_request_log`:
///
/// | load1  | /api/branding    | /api/health   |
/// |--------|------------------|---------------|
/// | <10    | 1ms (n=5)        | 24ms          |
/// | 10-30  | 5ms (n=324)      | 10ms          |
/// | 30-60  | 22ms (n=135)     | 20ms          |
/// | 60+    | 92ms (n=14)      | 37ms          |
///
/// branding rises monotonically 1 -> 92ms; the control is flat and
/// non-monotonic (24, 10, 20, 37), so this is the endpoint tracking contention
/// rather than the box slowing everything equally.
///
/// Same defect and same fix as `/api/grants` (AMUX-4756, ccc096de).
/// `manifest` deliberately keeps calling [`brand_prefs`]: it has no use for the
/// asset URLs and should not pay for ten stats to render a PWA manifest.
async fn brand_prefs_and_assets(state: &AppState) -> Result<BrandPrefsAndAssets, String> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<BrandPrefsAndAssets> {
        let conn = store.read()?;
        let mut stmt = conn.prepare("SELECT key, value FROM prefs WHERE key LIKE 'brand_%'")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let dir = branding_dir();
        let mut assets = Vec::new();
        for asset in ASSETS {
            for ext in EXTS {
                if dir.join(format!("{asset}{ext}")).exists() {
                    assets.push((
                        format!("{asset}_url"),
                        format!("/api/branding/asset/{asset}{ext}"),
                    ));
                    break;
                }
            }
        }
        Ok((rows, assets))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

// ---- GET /api/branding ------------------------------------------------------

pub async fn get_branding(State(state): State<AppState>) -> Response {
    let (rows, assets) = match brand_prefs_and_assets(&state).await {
        Ok(r) => r,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    };
    let mut result = Map::new();
    for (k, v) in rows {
        let key = k.strip_prefix("brand_").unwrap_or(&k).to_string();
        result.insert(key, Value::String(v));
    }
    for (key, url) in assets {
        result.insert(key, json!(url));
    }
    Json(Value::Object(result)).into_response()
}

// ---- POST /api/branding -----------------------------------------------------

/// Magic-byte sniff, Python's exact rules and order.
fn sniff_ext(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(".png");
    }
    if data.starts_with(b"\xff\xd8") {
        return Some(".jpg");
    }
    if data.starts_with(b"RIFF") && data.len() > 12 && &data[8..12] == b"WEBP" {
        return Some(".webp");
    }
    None
}

pub async fn post_branding(State(state): State<AppState>, headers: HeaderMap, uri: Uri, body: Option<Json<Value>>) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "branding_change_refused", "change the branding") {
        return *r;
    }
    let body = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let mut saved = Map::new();

    // Text prefs. Python `str(val)` on whatever arrived; strings pass
    // through, other scalars via their JSON spelling.
    let mut pref_writes: Vec<(String, String)> = Vec::new();
    for key in ["name", "tagline", "color"] {
        match body.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => {
                pref_writes.push((format!("brand_{key}"), s.clone()));
                saved.insert(key.to_string(), json!(s));
            }
            Some(v) => {
                let s = v.to_string();
                pref_writes.push((format!("brand_{key}"), s.clone()));
                saved.insert(key.to_string(), json!(s));
            }
        }
    }
    if !pref_writes.is_empty() {
        let res = state
            .store
            .write_async(move |conn| {
                for (k, v) in &pref_writes {
                    conn.execute(
                        "INSERT INTO prefs (key, value) VALUES (?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value = ?2",
                        rusqlite::params![k, v],
                    )?;
                }
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![crate::db::PendingEvent {
                        entity_type: amux_core::revision::EntityType::Other("pref".into()),
                        entity_id: "branding".into(),
                        mutation: amux_core::revision::MutationKind::Updated,
                        payload: None,
                    }],
                })
            })
            .await;
        if let Err(e) = res {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
    }

    // Image assets (base64, data-URL or raw).
    for asset in ASSETS {
        let Some(b64_raw) = body.get(asset).and_then(Value::as_str) else {
            continue;
        };
        if b64_raw.is_empty() {
            continue;
        }
        let b64 = match b64_raw.split_once(',') {
            Some((_, rest)) => rest,
            None => b64_raw,
        };
        let Ok(data) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("invalid base64 for {asset}") }),
            );
        };
        if data.len() > 5 * 1024 * 1024 {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("{asset} too large (max 5 MB)") }),
            );
        }
        let Some(ext) = sniff_ext(&data) else {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("{asset} must be PNG, JPEG or WebP (SVG is refused: it can carry a script)") }),
            );
        };
        let dir = branding_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
        // Remove any older extension of this asset, then write the new one.
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if e.path().file_stem().and_then(|s| s.to_str()) == Some(asset) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        if let Err(e) = std::fs::write(dir.join(format!("{asset}{ext}")), &data) {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
        saved.insert(
            format!("{asset}_url"),
            json!(format!("/api/branding/asset/{asset}{ext}")),
        );
    }

    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.extend(saved);
    Json(Value::Object(out)).into_response()
}

// ---- DELETE /api/branding ---------------------------------------------------

pub async fn delete_branding(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "branding_change_refused", "reset the branding") {
        return *r;
    }
    let res = state
        .store
        .write_async(|conn| {
            conn.execute("DELETE FROM prefs WHERE key LIKE 'brand_%'", [])?;
            Ok(crate::db::WriteOutcome {
                applied: true,
                events: vec![crate::db::PendingEvent {
                    entity_type: amux_core::revision::EntityType::Other("pref".into()),
                    entity_id: "branding".into(),
                    mutation: amux_core::revision::MutationKind::Deleted,
                    payload: None,
                }],
            })
        })
        .await;
    if let Err(e) = res {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        );
    }
    if let Ok(entries) = std::fs::read_dir(branding_dir()) {
        for e in entries.flatten() {
            let _ = std::fs::remove_file(e.path()); // best-effort, like Python
        }
    }
    Json(json!({ "ok": true })).into_response()
}

// ---- GET /api/branding/asset/{fname} (PUBLIC) -------------------------------------

pub async fn serve_asset(AxumPath(fname): AxumPath<String>) -> Response {
    // Python's containment rule: no separators, no dotfiles.
    if fname.contains('/') || fname.contains('\\') || fname.starts_with('.') {
        return err(StatusCode::NOT_FOUND, json!({ "error": "not found" }));
    }
    let path = branding_dir().join(&fname);
    let Ok(data) = std::fs::read(&path) else {
        return err(StatusCode::NOT_FOUND, json!({ "error": "not found" }));
    };
    let ext = fname
        .rfind('.')
        .map(|i| fname[i..].to_lowercase())
        .unwrap_or_default();
    // Public route on the dashboard origin: serve only the raster types, and
    // never let a browser treat the bytes as anything that can run.
    if !EXTS.contains(&ext.as_str()) {
        tracing::warn!(target: "amux::branding", file = %fname, measured = true, n_considered = 1,
            verdict = "branding_asset_type_refused", "a branding file that is not PNG, JPEG or WebP was not served");
        return err(StatusCode::NOT_FOUND, json!({ "error": "not found" }));
    }
    (
        [
            (header::CONTENT_TYPE, content_type_for(&ext)),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'; img-src 'self'; sandbox"),
        ],
        data,
    )
        .into_response()
}

// ---- GET /manifest.json (PUBLIC) --------------------------------------------

pub async fn manifest(State(state): State<AppState>) -> Response {
    let base = amux_dashboard::asset("manifest.json")
        .map(|data| data.into_owned())
        .unwrap_or_else(|| b"{}".to_vec());
    let mut manifest: Value = serde_json::from_slice(&base).unwrap_or_else(|_| json!({}));
    // Best-effort override, like Python's try/except: a prefs read failure
    // serves the stock manifest rather than failing the PWA install.
    if let Ok(rows) = brand_prefs(&state).await {
        let get = |k: &str| {
            rows.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
        };
        if let Some(name) = get("brand_name") {
            manifest["short_name"] = json!(name);
            manifest["name"] = match get("brand_tagline") {
                Some(tag) => json!(format!("{name} — {tag}")),
                None => json!(name),
            };
        }
        if let Some(color) = get("brand_color") {
            manifest["theme_color"] = json!(color);
        }
    }
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            // Python `_raw(..., cache=True)`.
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        manifest.to_string(),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::settings::test_env;
    use axum::body::Body;
    use axum::http::Request;
    use axum::Router;
    use tower::ServiceExt;

    fn app() -> Router {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("branding-test.db")).unwrap();
        crate::test_tempdirs::keep(dir);
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        Router::new()
            .route(
                "/api/branding",
                axum::routing::get(get_branding)
                    .post(post_branding)
                    .delete(delete_branding),
            )
            .route("/api/branding/asset/{fname}", axum::routing::get(serve_asset))
            .route("/manifest.json", axum::routing::get(manifest))
            .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
            .with_state(state)
    }

    async fn send(
        app: &Router,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Vec<u8>) {
        let b = Request::builder().method(method).uri(path);
        let req = match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    async fn send_json(
        app: &Router,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (st, bytes) = send(app, method, path, body).await;
        (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn png_data_url() -> String {
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.extend_from_slice(b"fake-png-body");
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        )
    }

    /// AMUX-4768: the asset probe must run on a blocking thread, not the async
    /// runtime. An empty branding directory costs all ten `stat(2)` calls, and
    /// paying them on a runtime thread is what made this endpoint's latency
    /// track host load (1ms at load<10, 92ms at load 60+, against a flat
    /// control).
    ///
    /// Asserting `get_branding` CONTAINS "spawn_blocking" would not test this:
    /// the prefs read was already on a blocking thread before the fix, so that
    /// assertion was green while the bug was live. The rule is that the
    /// filesystem probe is ABSENT from the handler body and present in the
    /// blocking helper, so this checks both halves.
    #[test]
    fn the_asset_probe_runs_off_the_async_runtime() {
        let src = include_str!("branding.rs");
        let strip = |s: &str| -> String {
            s.lines()
                .filter(|l| !l.trim_start().starts_with("//") && !l.trim_start().starts_with("///"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let body_of = |sig: &str| -> String {
            let start = src.find(sig).unwrap_or_else(|| panic!("{sig} not found"));
            let rest = &src[start..];
            let end = rest.find("\n}\n").map(|i| i + 2).unwrap_or(rest.len());
            strip(&rest[..end])
        };

        let handler = body_of("pub async fn get_branding");
        assert!(
            !handler.contains(".exists()"),
            "get_branding must not stat the branding dir on the async runtime; \
             move the probe into brand_prefs_and_assets"
        );

        let helper = body_of("async fn brand_prefs_and_assets");
        assert!(
            helper.contains("spawn_blocking"),
            "brand_prefs_and_assets must do its work on a blocking thread"
        );
        assert!(
            helper.contains(".exists()"),
            "the asset probe must live INSIDE the blocking helper; if it moved \
             somewhere else, this guard is pinning the wrong layer"
        );

        // The manifest path stays on the prefs-only read on purpose: it has no
        // use for asset URLs and should not pay ten stats to render a manifest.
        let manifest = body_of("pub async fn manifest");
        assert!(
            manifest.contains("brand_prefs(") && !manifest.contains("brand_prefs_and_assets"),
            "manifest should keep the cheaper prefs-only read"
        );
    }

    #[tokio::test]
    async fn branding_full_round_trip_prefs_assets_delete() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let app = app();

        // Empty start: Python serves {} (no prefs, no assets).
        let (st, v) = send_json(&app, "GET", "/api/branding", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v, json!({}));

        // POST text prefs + a PNG icon.
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/branding",
            Some(
                json!({ "name": "AcmeOps", "tagline": "Ops Console", "color": "#ff8800",
                          "icon": png_data_url() }),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["name"], json!("AcmeOps"));
        assert_eq!(v["icon_url"], json!("/api/branding/asset/icon.png"));
        assert!(dir.path().join("branding/icon.png").exists());

        // GET reflects prefs (keys minus brand_ prefix) + detected asset.
        let (_, v) = send_json(&app, "GET", "/api/branding", None).await;
        assert_eq!(v["name"], json!("AcmeOps"));
        assert_eq!(v["tagline"], json!("Ops Console"));
        assert_eq!(v["color"], json!("#ff8800"));
        assert_eq!(v["icon_url"], json!("/api/branding/asset/icon.png"));
        assert!(v.get("logo_url").is_none());

        // The asset serves publicly with its content type and exact bytes.
        let (st, bytes) = send(&app, "GET", "/api/branding/asset/icon.png", None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(bytes.starts_with(PNG_MAGIC));

        // Re-uploading as JPEG replaces the PNG (old extension removed).
        let mut jpg = b"\xff\xd8".to_vec();
        jpg.extend_from_slice(b"fake-jpeg");
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/branding",
            Some(json!({ "icon": base64::engine::general_purpose::STANDARD.encode(&jpg) })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["icon_url"], json!("/api/branding/asset/icon.jpg"));
        assert!(
            !dir.path().join("branding/icon.png").exists(),
            "old asset must be replaced"
        );
        assert!(dir.path().join("branding/icon.jpg").exists());

        // DELETE clears prefs and files.
        let (st, v) = send_json(&app, "DELETE", "/api/branding", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v, json!({ "ok": true }));
        let (_, v) = send_json(&app, "GET", "/api/branding", None).await;
        assert_eq!(v, json!({}));
        assert!(!dir.path().join("branding/icon.jpg").exists());
    }

    #[tokio::test]
    async fn post_rejects_bad_images_with_pythons_errors() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let app = app();

        let (st, v) = send_json(
            &app,
            "POST",
            "/api/branding",
            Some(json!({ "icon": "%%%not-base64%%%" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], json!("invalid base64 for icon"));

        // Valid base64, unknown magic bytes.
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/branding",
            Some(
                json!({ "logo": base64::engine::general_purpose::STANDARD.encode(b"GIF89a-nope") }),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], json!("logo must be PNG, JPEG or WebP (SVG is refused: it can carry a script)"));

        // Over the 5 MB cap.
        let mut big = PNG_MAGIC.to_vec();
        big.resize(5 * 1024 * 1024 + 1, 0u8);
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/branding",
            Some(json!({ "icon": base64::engine::general_purpose::STANDARD.encode(&big) })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], json!("icon too large (max 5 MB)"));
    }

    #[tokio::test]
    async fn asset_serving_containment_matches_python() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        std::fs::create_dir_all(dir.path().join("branding")).unwrap();
        std::fs::write(dir.path().join("branding/.secret"), b"nope").unwrap();
        let app = app();
        // Dotfiles and misses are the same 404.
        let (st, v) = send_json(&app, "GET", "/api/branding/asset/.secret", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(v["error"], json!("not found"));
        let (st, _) = send_json(&app, "GET", "/api/branding/asset/nothere.png", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn manifest_follows_branding_prefs() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let app = app();

        // Stock manifest before any branding.
        let (st, v) = send_json(&app, "GET", "/manifest.json", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["short_name"], json!("amux"));
        let stock_theme = v["theme_color"].clone();

        // Brand it; the PWA identity follows the prefs (Python :66000).
        let (_, r) = send_json(
            &app,
            "POST",
            "/api/branding",
            Some(json!({ "name": "AcmeOps", "tagline": "Ops Console", "color": "#ff8800" })),
        )
        .await;
        assert_eq!(r["ok"], json!(true));
        let (_, v) = send_json(&app, "GET", "/manifest.json", None).await;
        assert_eq!(v["short_name"], json!("AcmeOps"));
        assert_eq!(v["name"], json!("AcmeOps — Ops Console"));
        assert_eq!(v["theme_color"], json!("#ff8800"));
        assert_ne!(v["theme_color"], stock_theme);

        // Name without tagline: name == short_name (Python's else branch).
        let (_, _) = send_json(&app, "DELETE", "/api/branding", None).await;
        let (_, r) = send_json(
            &app,
            "POST",
            "/api/branding",
            Some(json!({ "name": "Solo" })),
        )
        .await;
        assert_eq!(r["ok"], json!(true));
        let (_, v) = send_json(&app, "GET", "/manifest.json", None).await;
        assert_eq!(v["name"], json!("Solo"));
        assert_eq!(v["short_name"], json!("Solo"));
    }

    #[test]
    fn magic_sniffing_matches_python() {
        assert_eq!(sniff_ext(PNG_MAGIC), Some(".png"));
        assert_eq!(sniff_ext(b"\xff\xd8\xff\xe0rest"), Some(".jpg"));
        let mut webp = b"RIFF\x00\x00\x00\x00WEBP".to_vec();
        webp.extend_from_slice(b"VP8 ");
        assert_eq!(sniff_ext(&webp), Some(".webp"));
        // SVG is not an accepted type, wherever the tag sits.
        assert_eq!(sniff_ext(b"<?xml version=\"1.0\"?><svg xmlns=\"x\"/>"), None);
        assert_eq!(sniff_ext(b"<svg onload=\"alert(1)\"/>"), None);
        assert_eq!(sniff_ext(b"GIF89a"), None);
    }

    // mixpeek-security, sweep unit 56: a worker's SVG ran script on the
    // dashboard origin with the owner's session.
    #[tokio::test]
    async fn a_worker_cannot_change_or_reset_the_branding() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let app = app();
        for (method, body) in [("POST", Some(json!({ "name": "pwned", "logo": png_data_url() }))), ("DELETE", None)] {
            let b = Request::builder().method(method).uri("/api/branding").header("x-amux-session", "some-worker");
            let req = match &body {
                Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
                None => b.body(Body::empty()).unwrap(),
            };
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{method}");
        }
        assert!(!dir.path().join("branding").exists(), "nothing was written");
    }

    #[tokio::test]
    async fn an_svg_is_refused_on_upload_and_never_served() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let app = app();
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"fetch('/api/x')\"/>";
        let (st, _) = send_json(&app, "POST", "/api/branding",
            Some(json!({ "logo": base64::engine::general_purpose::STANDARD.encode(svg) }))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        // One already on disk (from before this fix) is not served either.
        std::fs::create_dir_all(dir.path().join("branding")).unwrap();
        std::fs::write(dir.path().join("branding/logo.svg"), svg).unwrap();
        let (st, _) = send(&app, "GET", "/api/branding/logo.svg", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_served_asset_cannot_run_or_be_sniffed() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_env::set_home(dir.path());
        let app = app();
        std::fs::create_dir_all(dir.path().join("branding")).unwrap();
        std::fs::write(dir.path().join("branding/icon.png"), PNG_MAGIC).unwrap();
        let res = app.clone().oneshot(Request::builder().uri("/api/branding/asset/icon.png").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let h = res.headers();
        assert_eq!(h.get("content-type").unwrap(), "image/png");
        assert_eq!(h.get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(h.get("content-security-policy").unwrap(), "default-src 'none'; img-src 'self'; sandbox");
    }
}

// Independent security tests (amux sec-56), written from the findings and the
// pre-fix code only. Append to crates/amux-server/src/api/branding.rs.
#[cfg(test)]
mod indep_sec56 {
    use super::*;
    use crate::api::settings::test_env;
    use axum::body::Body;
    use axum::http::{HeaderMap, Request};
    use axum::Router;
    use tower::ServiceExt;

    const OWNER: &str = "owner-secret-indep56";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nindep56-png-body";

    /// The branding routes over a hermetic store, with an owner credential
    /// configured (so a request without it is not the owner).
    fn app() -> Router {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("branding-indep56.db")).unwrap();
        crate::test_tempdirs::keep(dir);
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: Some(OWNER.into()),
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        Router::new()
            .route(
                "/api/branding",
                axum::routing::get(get_branding)
                    .post(post_branding)
                    .delete(delete_branding),
            )
            .route("/api/branding/{fname}", axum::routing::get(serve_asset))
            .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
            .with_state(state)
    }

    fn owner() -> Vec<(&'static str, String)> {
        vec![("authorization", format!("Bearer {OWNER}"))]
    }

    async fn send(
        app: &Router,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            b = b.header(*k, v.as_str());
        }
        let req = match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let res = app.clone().oneshot(req).await.unwrap();
        let st = res.status();
        let h = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (st, h, bytes.to_vec())
    }

    fn b64(data: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(data)
    }

    fn png_data_url() -> String {
        format!("data:image/png;base64,{}", b64(PNG))
    }

    fn ctype(h: &HeaderMap) -> String {
        h.get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase()
    }

    fn assert_hardened(h: &HeaderMap, what: &str) {
        let nosniff = h
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            nosniff.eq_ignore_ascii_case("nosniff"),
            "{what}: served asset lacks X-Content-Type-Options: nosniff ({nosniff:?})"
        );
        let csp = h
            .get_all(header::CONTENT_SECURITY_POLICY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join("; ");
        assert!(csp.contains("sandbox"), "{what}: CSP lacks sandbox: {csp:?}");
        assert!(
            csp.contains("default-src 'none'"),
            "{what}: CSP lacks default-src 'none': {csp:?}"
        );
    }

    async fn branding_is_empty(app: &Router, home: &std::path::Path) {
        let (st, _, body) = send(app, "GET", "/api/branding", &owner(), None).await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v, json!({}), "a refused write must leave no prefs or assets");
        let dir = home.join("branding");
        let files: Vec<_> = std::fs::read_dir(&dir)
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(files.is_empty(), "a refused write left files: {files:?}");
    }

    // ---- 1a: only the owner may write or delete branding ---------------------

    #[tokio::test]
    async fn exploit_a_worker_cannot_post_branding() {
        let dir = tempfile::tempdir().unwrap();
        let _g = test_env::set_home(dir.path());
        let app = app();
        let body = json!({"name": "Pwned", "tagline": "by a worker", "color": "#000",
                          "icon": png_data_url()});
        let cases: Vec<(Vec<(&str, String)>, &str)> = vec![
            (vec![("x-amux-session", "lane-evil".into())], "worker header, no bearer"),
            (
                vec![("x-amux-session", "lane-evil".into()), ("authorization", format!("Bearer {OWNER}"))],
                "worker header even with the owner bearer",
            ),
            (vec![("x-amux-worker", "lane-evil".into())], "x-amux-worker header"),
            (vec![], "no credential at all"),
            (vec![("authorization", "Bearer wrong".into())], "wrong bearer"),
        ];
        for (h, why) in cases {
            let (st, _, b) = send(&app, "POST", "/api/branding", &h, Some(body.clone())).await;
            assert_eq!(
                st,
                StatusCode::FORBIDDEN,
                "{why}: POST /api/branding must be refused, got {st} {}",
                String::from_utf8_lossy(&b)
            );
        }
        branding_is_empty(&app, dir.path()).await;
    }

    #[tokio::test]
    async fn exploit_a_worker_cannot_delete_branding() {
        let dir = tempfile::tempdir().unwrap();
        let _g = test_env::set_home(dir.path());
        let app = app();
        let (st, _, b) = send(
            &app,
            "POST",
            "/api/branding",
            &owner(),
            Some(json!({"name": "OwnerBrand", "icon": png_data_url()})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        for (h, why) in [
            (vec![("x-amux-session", "lane-evil".to_string())], "worker"),
            (vec![], "no credential"),
        ] {
            let (st, _, _) = send(&app, "DELETE", "/api/branding", &h, None).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{why}: DELETE /api/branding must be refused");
        }
        let (_, _, body) = send(&app, "GET", "/api/branding", &owner(), None).await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["name"], json!("OwnerBrand"), "a refused DELETE removed the prefs");
        assert!(dir.path().join("branding/icon.png").exists(), "a refused DELETE removed the asset");
    }

    #[tokio::test]
    async fn control_the_owner_posts_and_deletes_branding() {
        let dir = tempfile::tempdir().unwrap();
        let _g = test_env::set_home(dir.path());
        let app = app();
        let (st, _, b) = send(
            &app,
            "POST",
            "/api/branding",
            &owner(),
            Some(json!({"name": "OwnerBrand", "icon": png_data_url()})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["icon_url"], json!("/api/branding/asset/icon.png"));
        let (st, _, _) = send(&app, "DELETE", "/api/branding", &owner(), None).await;
        assert_eq!(st, StatusCode::OK);
        branding_is_empty(&app, dir.path()).await;
    }

    // ---- 1b: no SVG in, no SVG out -------------------------------------------

    #[tokio::test]
    async fn exploit_svg_uploads_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _g = test_env::set_home(dir.path());
        let app = app();
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(document.cookie)</script></svg>";
        let xml_svg = b"<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"alert(1)\"/>";
        let cases = [
            ("icon", format!("data:image/svg+xml;base64,{}", b64(svg)), "svg data URL"),
            ("logo", b64(svg), "raw base64 starting with <svg"),
            ("icon", b64(xml_svg), "raw base64 <?xml ... <svg"),
            ("logo", format!("data:image/png;base64,{}", b64(xml_svg)), "svg bytes under a png label"),
        ];
        for (asset, val, why) in cases {
            let (st, _, b) = send(&app, "POST", "/api/branding", &owner(), Some(json!({ asset: val }))).await;
            assert!(
                st.is_client_error(),
                "{why}: an SVG upload must be refused with a 4xx, got {st} {}",
                String::from_utf8_lossy(&b)
            );
            assert!(!dir.path().join(format!("branding/{asset}.svg")).exists(), "{why}: the SVG was written");
        }
    }

    #[tokio::test]
    async fn exploit_an_svg_on_disk_is_never_served_as_svg() {
        let dir = tempfile::tempdir().unwrap();
        let _g = test_env::set_home(dir.path());
        std::fs::create_dir_all(dir.path().join("branding")).unwrap();
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
        for name in ["icon.svg", "logo.svg", "anything.svg", "x.SVG"] {
            std::fs::write(dir.path().join("branding").join(name), svg).unwrap();
        }
        let app = app();
        for name in ["icon.svg", "logo.svg", "anything.svg", "x.SVG"] {
            let (st, h, _) = send(&app, "GET", &format!("/api/branding/{name}"), &[], None).await;
            let ct = ctype(&h);
            assert!(!ct.contains("svg"), "{name}: served with content type {ct:?} ({st})");
            if st.is_success() {
                assert_hardened(&h, name);
            }
        }
    }

    // ---- 1c: every served asset is inert -------------------------------------

    #[tokio::test]
    async fn exploit_served_assets_carry_nosniff_and_a_sandbox_csp() {
        let dir = tempfile::tempdir().unwrap();
        let _g = test_env::set_home(dir.path());
        let app = app();
        let (st, _, _) = send(&app, "POST", "/api/branding", &owner(), Some(json!({"icon": png_data_url()}))).await;
        assert_eq!(st, StatusCode::OK);
        let (st, h, _) = send(&app, "GET", "/api/branding/icon.png", &[], None).await;
        assert_eq!(st, StatusCode::OK);
        assert_hardened(&h, "icon.png");

        // A file of unknown type dropped into the directory: still inert.
        std::fs::write(dir.path().join("branding/page.html"), b"<html><script>alert(1)</script></html>").unwrap();
        let (st, h, _) = send(&app, "GET", "/api/branding/page.html", &[], None).await;
        if st.is_success() {
            assert!(!ctype(&h).contains("html"), "an html file served as html");
            assert_hardened(&h, "page.html");
        }
    }

    #[tokio::test]
    async fn control_the_owner_uploads_a_png_and_it_serves_as_png() {
        let dir = tempfile::tempdir().unwrap();
        let _g = test_env::set_home(dir.path());
        let app = app();
        let (st, _, b) = send(&app, "POST", "/api/branding", &owner(), Some(json!({"logo": png_data_url()}))).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let (st, h, body) = send(&app, "GET", "/api/branding/logo.png", &[], None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ctype(&h), "image/png");
        assert_eq!(body, PNG);
        // JPEG and WebP keep working too.
        let mut jpg = b"\xff\xd8\xff\xe0".to_vec();
        jpg.extend_from_slice(b"indep56-jpeg");
        let (st, _, _) = send(&app, "POST", "/api/branding", &owner(), Some(json!({"icon": b64(&jpg)}))).await;
        assert_eq!(st, StatusCode::OK);
        let (st, h, _) = send(&app, "GET", "/api/branding/icon.jpg", &[], None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ctype(&h), "image/jpeg");
    }
}
