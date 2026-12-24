//! Adding photos to a library: drop files on the Photos tab or name a folder.
//!
//! The work is `scripts/photos/import_photos.py`, run as its own process so a
//! deploy of amux does not stop it. It writes `status.json`, which this reads
//! back, and `index.jsonl`, one row per indexed file: that is what makes a
//! second run skip finished files, and how the viewer opens an original.
//!
//! - `PUT    /api/photos/drop/{batch}?name=`   one dropped file, streamed to disk
//! - `POST   /api/photos/import`               `{provider?, dir}` or `{provider?, drop}`: start
//! - `GET    /api/photos/import?provider=`     progress
//! - `DELETE /api/photos/import?provider=`     stop after the current file; a new import resumes
//! - `GET    /api/photos/original/{photo_id}?provider=`  the file itself, by range
use super::photos::{bounded, reading, PhotosCtx};
use axum::body::Body;
use axum::extract::{Extension, Json, Path as UrlPath, Query, Request};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::Router;
use futures::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const SCRIPT: &str = include_str!("../../../../scripts/photos/import_photos.py");
/// A running import rewrites its status at least every few seconds; the one
/// long silence is a video whose frames take minutes (the script gives up on
/// a tool at 300 s).
const SILENT_S: f64 = 900.0;

pub fn routes() -> Router<crate::api::AppState> {
    Router::new()
        .route("/api/photos/import", get(progress).post(start).delete(stop))
        .route("/api/photos/drop/{batch}", put(drop_file).layer(axum::extract::DefaultBodyLimit::disable()))
        .route("/api/photos/original/{photo_id}", get(original))
}

fn say(code: StatusCode, message: impl Into<String>) -> Response {
    (code, Json(json!({"status": "error", "message": message.into()}))).into_response()
}

/// One folder per library: two namespaces never share an index.
fn home_of(ctx: &PhotosCtx, provider: &str, namespace: &str) -> PathBuf {
    ctx.home.join("photos").join("import").join(format!("{provider}-{namespace}"))
}

fn drops(ctx: &PhotosCtx) -> PathBuf {
    ctx.home.join("photos").join("drops")
}

fn plain(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn alive(pid: i64) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    pid > 1 && i32::try_from(pid).is_ok_and(|p| unsafe { libc::kill(p, 0) } == 0)
}

/// The last import's status. One whose process is gone is `interrupted`: its
/// file still says running, and a bar that never moves would say so forever.
fn status(home: &Path) -> Value {
    let read = std::fs::read(home.join("status.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let Some(mut v) = read else { return json!({"state": "none"}) };
    let quiet = crate::config::now_f64() - v["updated"].as_f64().unwrap_or(0.0) > SILENT_S;
    if v["state"] == json!("running") && (quiet || !alive(v["pid"].as_i64().unwrap_or(0))) {
        v["state"] = json!("interrupted");
        v["error"] = json!("The import stopped before it finished. Start it again and it carries on from here.");
    }
    v
}

/// Ids of the files indexed here, with where each one is.
pub(super) fn originals(ctx: &PhotosCtx, provider: &str, namespace: &str) -> HashMap<String, String> {
    let raw = std::fs::read_to_string(home_of(ctx, provider, namespace).join("index.jsonl")).unwrap_or_default();
    raw.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| Some((v["photo_id"].as_str()?.to_string(), v["path"].as_str()?.to_string()))).collect()
}

/// What a browser can show. HEIC and the rest open as their JPEG preview.
pub(super) fn viewable(path: &str) -> Option<&'static str> {
    Some(match Path::new(path).extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        _ => return None,
    })
}

async fn drop_file(Extension(ctx): Extension<Arc<PhotosCtx>>, UrlPath(batch): UrlPath<String>, Query(q): Query<HashMap<String, String>>, req: Request) -> Response {
    let name = q.get("name").map(String::as_str).unwrap_or("");
    let name = name.rsplit(['/', '\\']).next().unwrap_or("").trim_start_matches('.');
    if !plain(&batch) || name.is_empty() || name.len() > 240 || name.contains('\0') {
        return say(StatusCode::BAD_REQUEST, "That file has no usable name.");
    }
    let dir = drops(&ctx).join(&batch);
    let write = async {
        tokio::fs::create_dir_all(&dir).await?;
        // Two folders can hold the same name; neither replaces the other.
        let mut to = dir.join(name);
        for n in 2.. {
            match tokio::fs::OpenOptions::new().write(true).create_new(true).open(&to).await {
                Ok(mut f) => {
                    let mut body = req.into_body().into_data_stream();
                    while let Some(chunk) = body.next().await {
                        let chunk = match chunk { Ok(c) => c, Err(e) => { let _ = tokio::fs::remove_file(&to).await; return Err(std::io::Error::other(e)); } };
                        f.write_all(&chunk).await?;
                    }
                    f.flush().await?;
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => to = dir.join(format!("{n}-{name}")),
                Err(e) => return Err(e),
            }
        }
        Ok::<(), std::io::Error>(())
    };
    match write.await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => say(StatusCode::INTERNAL_SERVER_ERROR, format!("The file could not be saved: {e}")),
    }
}

async fn start(Extension(ctx): Extension<Arc<PhotosCtx>>, Json(body): Json<Value>) -> Response {
    let q: HashMap<String, String> = body["provider"].as_str().map(|p| ("provider".to_string(), p.to_string())).into_iter().collect();
    let (provider, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    let dir = match (body["drop"].as_str(), body["dir"].as_str()) {
        (Some(b), _) if plain(b) => drops(&ctx).join(b),
        (_, Some(d)) => {
            let d = d.trim();
            match d.strip_prefix("~/") {
                Some(rest) => dirs_home().join(rest),
                None => PathBuf::from(d),
            }
        }
        _ => return say(StatusCode::BAD_REQUEST, "Drop some photos or name a folder."),
    };
    if !dir.is_absolute() {
        return say(StatusCode::BAD_REQUEST, "Give the folder's full path, such as /Volumes/Bulk/media/google-photos.");
    }
    // Listing it, since macOS lets a process see a folder it may not read.
    if let Err(e) = std::fs::read_dir(&dir) {
        return say(StatusCode::BAD_REQUEST, format!("{} could not be opened: {e}", dir.display()));
    }
    let home = home_of(&ctx, provider, &client.namespace);
    if status(&home)["state"] == json!("running") {
        return say(StatusCode::CONFLICT, "An import into this library is already running.");
    }
    match spawn(&home, &dir, provider, &client) {
        Ok(mut child) => {
            tracing::info!(provider, namespace = %client.namespace, dir = %dir.display(), pid = child.id(), verdict = "photos_import_started", "photo import started");
            // Waited on so it does not linger as a zombie that still looks alive.
            tokio::spawn(async move {
                let end = child.wait().await;
                tracing::info!(provider, exit = ?end.ok().and_then(|s| s.code()), verdict = "photos_import_ended", "photo import ended");
            });
            Json(json!({"state": "running", "provider": provider})).into_response()
        }
        Err(e) => say(StatusCode::INTERNAL_SERVER_ERROR, format!("The import could not start: {e}")),
    }
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn spawn(home: &Path, dir: &Path, provider: &str, client: &crate::integrations::mixpeek::MixpeekClient) -> std::io::Result<tokio::process::Child> {
    std::fs::create_dir_all(home)?;
    let script = home.join("import_photos.py");
    std::fs::write(&script, SCRIPT)?;
    // Said before the process says it, so the first read is not the last run's.
    std::fs::write(home.join("status.json"), json!({"state": "running", "phase": "starting", "found": 0, "done": 0, "indexed": 0, "skipped": 0,
        "failed": 0, "failures": [], "dir": dir, "pid": std::process::id(), "updated": crate::config::now_f64()}).to_string())?;
    let log = std::fs::File::create(home.join("import.log"))?;
    let path = format!("/opt/homebrew/bin:/usr/local/bin:{}", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()));
    let mut cmd = tokio::process::Command::new("nice");
    // -I: the folder being read is not on Python's import path.
    cmd.args(["-n", "15", "python3", "-I"]).arg(&script)
        .arg("--endpoint").arg(&client.endpoint).arg("--namespace").arg(&client.namespace).arg("--dir").arg(dir).arg("--home").arg(home)
        .arg("--provider").arg(provider)
        .env("PATH", path).stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log).process_group(0);
    // By environment: an argument is visible to every process on the machine.
    if let Some(k) = client.api_key.as_deref().filter(|k| !k.is_empty()) {
        cmd.env("PHOTOS_API_KEY", k);
    }
    let started = cmd.spawn();
    if let Err(e) = &started {
        std::fs::write(home.join("status.json"), json!({"state": "failed", "error": e.to_string()}).to_string())?;
    }
    started
}

async fn progress(Extension(ctx): Extension<Arc<PhotosCtx>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let (provider, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    let mut v = status(&home_of(&ctx, provider, &client.namespace));
    v["provider"] = json!(provider);
    Json(v).into_response()
}

async fn stop(Extension(ctx): Extension<Arc<PhotosCtx>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let (provider, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    let v = status(&home_of(&ctx, provider, &client.namespace));
    let pid = v["pid"].as_i64().unwrap_or(0);
    // Our own pid stands in until the script writes its own.
    if v["state"] != json!("running") || pid <= 1 || pid == std::process::id() as i64 {
        return say(StatusCode::CONFLICT, "No import is running.");
    }
    // SAFETY: a signal to the import process this library's status names.
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    Json(json!({"state": "stopping"})).into_response()
}

async fn original(Extension(ctx): Extension<Arc<PhotosCtx>>, UrlPath(id): UrlPath<String>, Query(q): Query<HashMap<String, String>>, headers: HeaderMap) -> Response {
    let (provider, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    // Only a file an import put in this library, found by its id: no path is
    // ever taken from the request.
    let Some(path) = originals(&ctx, provider, &client.namespace).remove(&id) else { return StatusCode::NOT_FOUND.into_response() };
    let Some(kind) = viewable(&path) else { return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response() };
    let read = async {
        let mut f = tokio::fs::File::open(&path).await?;
        let size = f.metadata().await?.len();
        let asked = headers.get("range").and_then(|h| h.to_str().ok()).and_then(bounded);
        let Some((a, b)) = asked.as_deref().and_then(|r| r.strip_prefix("bytes=")?.split_once('-').and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?)))) else {
            // No range: a picture. Streamed, so its size is not held here.
            let chunks = futures::stream::try_unfold(f, |mut f| async move {
                let mut buf = vec![0u8; 256 << 10];
                let n = f.read(&mut buf).await?;
                buf.truncate(n);
                Ok::<_, std::io::Error>((n > 0).then_some((buf, f)))
            });
            return Ok::<_, std::io::Error>(Response::builder().header("content-length", size).body(Body::from_stream(chunks)));
        };
        if a >= size {
            return Ok(Response::builder().status(416).header("content-range", format!("bytes */{size}")).body(Body::empty()));
        }
        let b = b.min(size - 1);
        f.seek(std::io::SeekFrom::Start(a)).await?;
        let mut buf = vec![0u8; (b - a + 1) as usize];
        f.read_exact(&mut buf).await?;
        Ok(Response::builder().status(206).header("content-range", format!("bytes {a}-{b}/{size}")).body(Body::from(buf)))
    };
    match read.await {
        Ok(Ok(mut r)) => {
            for (k, v) in [("content-type", kind), ("accept-ranges", "bytes"), ("x-content-type-options", "nosniff"), ("cache-control", "private, max-age=86400")] {
                if let Ok(v) = v.parse() { r.headers_mut().insert(k, v); }
            }
            r
        }
        Ok(Err(_)) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        // Moved, or on a drive that is not plugged in: the preview still shows.
        Err(e) => say(StatusCode::NOT_FOUND, format!("The original could not be opened: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_import_whose_process_is_gone_reads_as_interrupted() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(status(d.path())["state"], json!("none"));
        let put = |v: Value| std::fs::write(d.path().join("status.json"), v.to_string()).unwrap();
        let now = crate::config::now_f64();
        put(json!({"state": "running", "pid": std::process::id(), "updated": now}));
        assert_eq!(status(d.path())["state"], json!("running"));
        put(json!({"state": "running", "pid": std::process::id(), "updated": now - SILENT_S - 1.0}));
        assert_eq!(status(d.path())["state"], json!("interrupted"));
        put(json!({"state": "running", "pid": i32::MAX, "updated": now}));
        assert_eq!(status(d.path())["state"], json!("interrupted"));
        put(json!({"state": "done", "pid": i32::MAX, "updated": 0}));
        assert_eq!(status(d.path())["state"], json!("done"));
    }

    #[test]
    fn a_batch_name_is_not_a_path_and_only_browser_formats_are_served() {
        assert!(plain("b-1a2") && !plain("../x") && !plain("") && !plain("a/b"));
        assert_eq!(viewable("/x/IMG.JPG"), Some("image/jpeg"));
        assert_eq!((viewable("/x/a.heic"), viewable("/x/a.svg"), viewable("/x/a.html"), viewable("/x/a")), (None, None, None, None));
    }
}
