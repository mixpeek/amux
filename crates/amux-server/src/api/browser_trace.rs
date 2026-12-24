//! A worker's browser trace: every step it took in a browser, with what the
//! page looked like after each one that changed it.
//!
//! The owner (2026-12-22): "Similar to how workers have computer use with full
//! lineage each worker should also have a browser tab with full action list
//! lineage and screenshots ... so I can see the full trace of the workers'
//! worker related to the browser its pages etc."
//!
//! The lineage already existed: every route verb, navigation, observation and
//! CDP-proxy command writes a `browser.*` row to `session_events`
//! (`browser::record_browser_event`). What was missing was the picture. So:
//! - a route step that changes the page (click, type, input, key, scroll,
//!   back, viewport, files) and every navigation captures a JPEG after it and
//!   puts its path on the row as `screenshot`;
//! - the CDP proxy captures the page a worker acted on, debounced, as a
//!   `browser.cdp.screenshot` row (`cdp_proxy::relay`);
//! - `GET /api/browser/trace` reads them back for the worker's Browser tab,
//!   leaving out the per-call `Runtime.callFunctionOn` noise Playwright sends.
//!
//! Captures are bounded: 4 s each, a failure is a WARN with a verdict and the
//! step's row is still written, and the newest [`KEEP_SHOTS`] per worker are
//! kept on disk.

use super::AppState;
use crate::integrations::browser as chrome;
use axum::extract::{OriginalUri, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Screenshots kept per worker. ~60 KB each at quality 60, so about 18 MB at
/// most for a worker that drives a browser all day.
pub const KEEP_SHOTS: usize = 300;

/// Route actions after which the page can look different. `eval`, `extract`
/// and `wait` read the page (27k of 28.5k actions in the week to
/// 2026-12-22 were `eval`), so a picture after each would be cost with
/// nothing new in it.
pub const SHOT_VERBS: [&str; 11] = ["click", "drag", "type", "input", "key", "scroll", "back", "forward", "reload", "viewport", "files"];

pub fn shot_dir() -> PathBuf {
    chrome::amux_home().join("browser-screenshots").join("trace")
}

pub fn wants_shot(action: &str) -> bool {
    SHOT_VERBS.contains(&action)
}

/// Capture the page `cdp` is attached to into the trace folder. `None` when
/// the capture failed or timed out; the caller still records the step.
pub async fn capture(cdp: &mut chrome::CdpClient, worker: &str) -> Option<String> {
    let r = cdp
        .call(
            "Page.captureScreenshot",
            json!({ "format": "jpeg", "quality": 60, "fromSurface": true }),
            Duration::from_secs(4),
        )
        .await;
    let r = match r {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(target: "amux::browser_audit", worker, error = %e, verdict = "trace_shot_failed",
                "browser trace: the step is recorded without its screenshot");
            return None;
        }
    };
    let b64 = r.get("data").and_then(Value::as_str)?;
    use base64::Engine as _;
    let bytes = match base64::engine::general_purpose::STANDARD.decode(b64) {
        Ok(b) if !b.is_empty() => b,
        _ => {
            tracing::warn!(target: "amux::browser_audit", worker, verdict = "trace_shot_empty",
                "browser trace: the capture returned no image");
            return None;
        }
    };
    save(&shot_dir(), worker, &bytes, "jpg").await
}

/// Write one capture as `<worker>-<ms>.<ext>` and prune the worker's oldest.
pub async fn save(dir: &Path, worker: &str, bytes: &[u8], ext: &str) -> Option<String> {
    let stem = chrome::safe_file_component(worker);
    let ms = chrono::Utc::now().timestamp_millis();
    let file = dir.join(format!("{stem}-{ms}.{ext}"));
    let written = async {
        tokio::fs::create_dir_all(dir).await?;
        tokio::fs::write(&file, bytes).await
    }
    .await;
    if let Err(e) = written {
        tracing::warn!(target: "amux::browser_audit", worker, error = %e, dir = %dir.display(),
            verdict = "trace_shot_unwritable", "browser trace: the screenshot could not be saved");
        return None;
    }
    let d = dir.to_path_buf();
    if let Err(e) = tokio::task::spawn_blocking(move || prune(&d, &stem, KEEP_SHOTS)).await {
        tracing::warn!(target: "amux::browser_audit", worker, error = %e,
            verdict = "trace_prune_failed", "browser trace: old screenshots were not pruned");
    }
    Some(file.display().to_string())
}

/// Keep the newest `keep` captures of one worker. A name is `<stem>-<digits>.
/// (jpg|png)`, so worker `a` never prunes worker `a-b`'s files.
pub fn prune(dir: &Path, stem: &str, keep: usize) -> usize {
    let prefix = format!("{stem}-");
    let mut shots: Vec<(i64, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let n = p.file_name()?.to_str()?;
            let ts = n.strip_prefix(&prefix)?;
            let ts = ts.strip_suffix(".jpg").or_else(|| ts.strip_suffix(".png"))?;
            if ts.is_empty() || !ts.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            Some((ts.parse().ok()?, p))
        })
        .collect();
    shots.sort();
    let excess = shots.len().saturating_sub(keep);
    shots.iter().take(excess).filter(|(_, p)| std::fs::remove_file(p).is_ok()).count()
}

/// CDP-proxy commands that are steps a person would recognise. Everything
/// else the proxy records (evaluate, callFunctionOn, Fetch.enable) is counted
/// in its `browser.cdp.session` row, which the trace keeps.
const CDP_STEPS: [&str; 9] = [
    "Page.navigate",
    "Page.reload",
    "Target.createTarget",
    "Target.closeTarget",
    "Input.insertText",
    "Input.dispatchMouseEvent",
    "Input.dispatchKeyEvent",
    "Storage.setCookies",
    "Network.setCookies",
];

/// Route verbs whose amux-backend run also writes a native row.
const ROUTE_TWINS: [&str; 6] = [
    "browser.route.action",
    "browser.route.state",
    "browser.route.start",
    "browser.route.stop",
    "browser.route.screenshot",
    "browser.route.navigate",
];

/// `GET /api/browser/trace?session=<worker>&limit=N&before=<id>`: the
/// worker's browser steps, newest first, each with its screenshot path when
/// one was taken. A worker reads only its own; any worker's is the owner's,
/// as with `GET /api/computer/mac/activity`.
pub async fn trace(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let limit = q.get("limit").and_then(|v| v.parse::<i64>().ok()).unwrap_or(80).clamp(1, 500);
    let before = q.get("before").and_then(|v| v.parse::<i64>().ok()).unwrap_or(i64::MAX);
    let named = q.get("session").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let caller = headers
        .get("x-amux-session")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let worker = match (caller, named) {
        (Some(c), Some(n)) if c != n => {
            tracing::warn!(target: "amux::browser_audit", named = %n, caller = %c, verdict = "browser_trace_as_self",
                "browser trace: a worker asked for another worker's trace");
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "a worker reads its own browser trace: drop `session` or name yourself", "code": "trace_as_self" })),
            )
                .into_response();
        }
        // The header is the caller's own claim: a name whose minted token is
        // missing or wrong reads nothing without the owner's proof, or any
        // worker could read another's URLs, typed text and screenshots.
        (Some(c), _)
            if super::worker_identity::check(
                &crate::config::amux_home(),
                &c,
                headers.get(super::worker_identity::TOKEN_HEADER).and_then(|v| v.to_str().ok()),
            ) == super::worker_identity::Check::Invalid =>
        {
            if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "browser_trace_refused", "read a worker's browser trace") {
                return *r;
            }
            c
        }
        (Some(c), _) => c,
        (None, named) => {
            if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "browser_trace_refused", "read a worker's browser trace") {
                return *r;
            }
            match named {
                Some(n) => n,
                None => {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": "which worker? pass session=<worker>" }))).into_response();
                }
            }
        }
    };
    let store = state.store.clone();
    let w = worker.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<(i64, Vec<Value>)> {
        let conn = store.read()?;
        let steps = CDP_STEPS.iter().map(|m| format!("'{m}'")).collect::<Vec<_>>().join(",");
        // A route verb on the amux backend lands as its native row too (route
        // id = native id + 1), so its route row would show every step twice.
        // `route.status` is a poll of whether the browser is up: 3.6k rows a
        // week, none of them a step.
        let filter = format!(
            "session=?1 AND type LIKE 'browser.%' AND id<?2
             AND type!='browser.route.status'
             AND NOT (type IN ({twins}) AND json_extract(data,'$.backend')='amux')
             AND (type!='browser.cdp.command' OR json_extract(data,'$.command.method') IN ({steps}))",
            twins = ROUTE_TWINS.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(","),
        );
        let total: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM session_events WHERE {filter}"),
            rusqlite::params![w, before],
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id, ts, type, data FROM session_events WHERE {filter} ORDER BY id DESC LIMIT ?3"
        ))?;
        let rows = stmt
            .query_map(rusqlite::params![w, before, limit], |r| {
                let raw: Option<String> = r.get(3)?;
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "ts": r.get::<_, f64>(1)?,
                    "event": r.get::<_, String>(2)?,
                    "data": raw.as_deref().and_then(|v| serde_json::from_str::<Value>(v).ok()).unwrap_or(Value::Null),
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((total, rows))
    })
    .await;
    match joined {
        Ok(Ok((total, rows))) => Json(json!({
            "session": worker,
            "measured": true,
            "n_considered": total,
            "returned": rows.len(),
            "truncated": total > rows.len() as i64,
            "kept_shots_per_worker": KEEP_SHOTS,
            "rows": rows,
        }))
        .into_response(),
        Ok(Err(e)) => {
            tracing::warn!(target: "amux::browser_audit", worker, error = %e, verdict = "browser_trace_query_failed",
                "browser trace could not be read");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string(), "measured": false }))).into_response()
        }
        Err(e) => {
            tracing::warn!(target: "amux::browser_audit", worker, error = %e, verdict = "browser_trace_join_failed",
                "browser trace task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string(), "measured": false }))).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_changing_verbs_get_a_picture_and_reads_do_not() {
        for v in ["click", "drag", "type", "key", "scroll", "back", "forward", "reload", "viewport", "input", "files"] {
            assert!(wants_shot(v), "{v} changes the page");
        }
        for v in ["eval", "extract", "wait", "download", ""] {
            assert!(!wants_shot(v), "{v} only reads");
        }
    }

    #[test]
    fn prune_keeps_the_newest_of_one_worker_only() {
        let dir = std::env::temp_dir().join(format!("amux-trace-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for ts in [1, 2, 3, 10, 20] {
            std::fs::write(dir.join(format!("a-{ts}.jpg")), b"x").unwrap();
        }
        std::fs::write(dir.join("a-5.png"), b"x").unwrap();
        std::fs::write(dir.join("a-b-1.jpg"), b"x").unwrap();
        std::fs::write(dir.join("a-notes.txt"), b"x").unwrap();
        assert_eq!(prune(&dir, "a", 3), 3);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        // Numeric order, not text: 10 and 20 are newer than 5.
        assert_eq!(left, ["a-10.jpg", "a-20.jpg", "a-5.png", "a-b-1.jpg", "a-notes.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_saved_shot_is_named_for_its_worker() {
        let dir = std::env::temp_dir().join(format!("amux-trace-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = save(&dir, "../evil worker", b"jpegbytes", "jpg").await.expect("saved");
        let name = Path::new(&p).file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".._evil_worker-") && name.ends_with(".jpg"), "{name}");
        assert!(Path::new(&p).starts_with(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
