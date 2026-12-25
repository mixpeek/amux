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
//! - `GET    /api/photos/people?provider=`    who is in the library, as last found, with the names given here
//! - `POST   /api/photos/people`              `{provider?, find: true}` looks for faces (progress as an import's);
//!   `{provider?, id, name}` names a person; `{provider?, id, join}` says two are one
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
const PEOPLE: &str = include_str!("../../../../scripts/photos/people.py");
/// A running import rewrites its status at least every few seconds; the one
/// long silence is a video whose frames take minutes (the script gives up on
/// a tool at 300 s).
const SILENT_S: f64 = 900.0;

pub fn routes() -> Router<crate::api::AppState> {
    Router::new()
        .route("/api/photos/import", get(progress).post(start).delete(stop))
        .route("/api/photos/drop/{batch}", put(drop_file).layer(axum::extract::DefaultBodyLimit::disable()))
        .route("/api/photos/people", get(people).post(people_change))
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
    launch(&ctx, provider, &client, Some(&dir))
}

/// Start the script on this library: over a folder, or with none to find people.
fn launch(ctx: &PhotosCtx, provider: &'static str, client: &crate::integrations::mixpeek::MixpeekClient, dir: Option<&Path>) -> Response {
    let home = home_of(ctx, provider, &client.namespace);
    if status(&home)["state"] == json!("running") {
        return say(StatusCode::CONFLICT, "This library is already being worked on. Try again when that finishes.");
    }
    match spawn(&home, dir, provider, client) {
        Ok(mut child) => {
            tracing::info!(provider, namespace = %client.namespace, dir = ?dir, pid = child.id(), verdict = "photos_import_started", "photo import started");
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

fn spawn(home: &Path, dir: Option<&Path>, provider: &str, client: &crate::integrations::mixpeek::MixpeekClient) -> std::io::Result<tokio::process::Child> {
    std::fs::create_dir_all(home)?;
    let script = home.join("import_photos.py");
    std::fs::write(&script, SCRIPT)?;
    std::fs::write(home.join("people.py"), PEOPLE)?;
    // Said before the process says it, so the first read is not the last run's.
    std::fs::write(home.join("status.json"), json!({"state": "running", "phase": "starting", "found": 0, "done": 0, "indexed": 0, "skipped": 0,
        "failed": 0, "failures": [], "dir": dir, "job": if dir.is_some() { "import" } else { "people" }, "pid": std::process::id(), "updated": crate::config::now_f64()}).to_string())?;
    let log = std::fs::File::create(home.join("import.log"))?;
    let path = format!("/opt/homebrew/bin:/usr/local/bin:{}", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()));
    let mut cmd = tokio::process::Command::new("nice");
    // -I: the folder being read is not on Python's import path.
    cmd.args(["-n", "15", "python3", "-I"]).arg(&script)
        .arg("--endpoint").arg(&client.endpoint).arg("--namespace").arg(&client.namespace).arg("--home").arg(home)
        .arg("--provider").arg(provider)
        .env("PATH", path).stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log).process_group(0);
    match dir {
        Some(d) => cmd.arg("--dir").arg(d),
        None => cmd.arg("--people"),
    };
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

fn stored(path: &Path) -> Value {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

fn store(path: &Path, v: &Value) -> std::io::Result<()> {
    let part = path.with_extension("tmp");
    std::fs::write(&part, v.to_string())?;
    std::fs::rename(part, path)
}

async fn people(Extension(ctx): Extension<Arc<PhotosCtx>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let (provider, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    let home = home_of(&ctx, provider, &client.namespace);
    let (found, edits) = (stored(&home.join("people.json")), stored(&home.join("people-edits.json")));
    let list: Vec<Value> = found["people"].as_array().into_iter().flatten().map(|p| json!({
        "id": p["id"], "photo_ids": p["photo_ids"], "cover": p["cover"],
        "name": p["id"].as_str().and_then(|i| edits["names"][i].as_str()).unwrap_or(""),
    })).collect();
    // Only Mixpeek has a face model to ask; minipeek's needs a package this does not install.
    Json(json!({"provider": provider, "available": provider == "mixpeek", "looked_at": found["at"], "faces": found["faces"], "people": list})).into_response()
}

async fn people_change(Extension(ctx): Extension<Arc<PhotosCtx>>, Json(body): Json<Value>) -> Response {
    let q: HashMap<String, String> = body["provider"].as_str().map(|p| ("provider".to_string(), p.to_string())).into_iter().collect();
    let (provider, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    if body["find"] == json!(true) {
        if provider != "mixpeek" {
            return say(StatusCode::BAD_REQUEST, "People works on a Mixpeek library.");
        }
        return launch(&ctx, provider, &client, None);
    }
    let home = home_of(&ctx, provider, &client.namespace);
    if status(&home)["state"] == json!("running") {
        return say(StatusCode::CONFLICT, "This library is being worked on. Try again when that finishes.");
    }
    let (mut found, mut edits) = (stored(&home.join("people.json")), stored(&home.join("people-edits.json")));
    if !edits.is_object() { edits = json!({}); }
    let id = body["id"].as_str().unwrap_or("").to_string();
    if !found["groups"][&id].is_array() {
        return say(StatusCode::NOT_FOUND, "That person is not in this library.");
    }
    if let Some(name) = body["name"].as_str() {
        let name: String = name.trim().chars().take(80).collect();
        edits["names"][&id] = json!(name);
    } else if let Some(other) = body["join"].as_str().filter(|o| *o != id && found["groups"][*o].is_array()) {
        join(&mut found, &mut edits, &id, other);
    } else {
        return say(StatusCode::BAD_REQUEST, "Give a name, or the person this one is the same as.");
    }
    let saved = store(&home.join("people-edits.json"), &edits).and_then(|_| store(&home.join("people.json"), &found));
    match saved {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => say(StatusCode::INTERNAL_SERVER_ERROR, format!("That could not be saved: {e}")),
    }
}

/// `other` becomes part of `id`, here and, by a pair of their faces, in every later run.
fn join(found: &mut Value, edits: &mut Value, id: &str, other: &str) {
    let gone = found["groups"].as_object_mut().and_then(|g| g.remove(other)).unwrap_or(Value::Null);
    let pair = json!([found["groups"][id][0], gone[0]]);
    if let (Some(to), Some(from)) = (found["groups"][id].as_array_mut(), gone.as_array()) {
        to.extend(from.iter().cloned());
    }
    match edits["joined"].as_array_mut() {
        Some(j) => j.push(pair),
        None => edits["joined"] = json!([pair]),
    }
    let from = edits["names"][other].as_str().unwrap_or("").to_string();
    if edits["names"][id].as_str().unwrap_or("").is_empty() && !from.is_empty() {
        edits["names"][id] = json!(from);
    }
    let Some(list) = found["people"].as_array_mut() else { return };
    let photos = |v: &Value| v["photo_ids"].as_array().cloned().unwrap_or_default();
    let theirs = list.iter().position(|p| p["id"] == json!(other)).map(|i| photos(&list.remove(i))).unwrap_or_default();
    if let Some(p) = list.iter_mut().find(|p| p["id"] == json!(id)) {
        let mut all = photos(p);
        for t in theirs { if !all.contains(&t) { all.push(t); } }
        p["photo_ids"] = json!(all);
    }
    list.sort_by_key(|p| std::cmp::Reverse(p["photo_ids"].as_array().map_or(0, Vec::len)));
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
    fn two_people_joined_are_one_here_and_in_the_next_run() {
        let mut found = json!({"groups": {"a": ["f1"], "b": ["f2", "f3"], "c": ["f4"]}, "people": [
            {"id": "b", "photo_ids": ["p2", "p3"]}, {"id": "c", "photo_ids": ["p4", "p5"]}, {"id": "a", "photo_ids": ["p1", "p2"]}]});
        let mut edits = json!({"names": {"b": "Sam"}});
        join(&mut found, &mut edits, "a", "b");
        assert_eq!(found["groups"], json!({"a": ["f1", "f2", "f3"], "c": ["f4"]}));
        assert_eq!(found["people"][0], json!({"id": "a", "photo_ids": ["p1", "p2", "p3"]}), "most photos first, each photo once");
        assert_eq!((&edits["names"]["a"], &edits["joined"]), (&json!("Sam"), &json!([["f1", "f2"]])));
    }

    #[test]
    fn a_batch_name_is_not_a_path_and_only_browser_formats_are_served() {
        assert!(plain("b-1a2") && !plain("../x") && !plain("") && !plain("a/b"));
        assert_eq!(viewable("/x/IMG.JPG"), Some("image/jpeg"));
        assert_eq!((viewable("/x/a.heic"), viewable("/x/a.svg"), viewable("/x/a.html"), viewable("/x/a")), (None, None, None, None));
    }
}
