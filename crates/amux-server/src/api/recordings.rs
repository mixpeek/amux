//! Recordings (AMUX-4624). The dashboard's Record tab keeps audio on the
//! device until it is online, then uploads it here. This module files it in
//! the folder the person chose, and the `recordings-transcribe` job turns it
//! into text with the engine the shared transcription setting picks
//! (`api/transcription.rs`): a local whisper.cpp model, or Gemini with the
//! key Dictate uses.
//!
//! THE FOLDER IS THE STORE. One recording is up to four files sharing a base
//! name, `<YYYY-MM-DD_HH-MM-SS>_<id>`, in the recording's own local time:
//!
//! - `<base>.<ext>`: the audio. When ffmpeg is present it is remuxed (no
//!   re-encode) with the recording datetime in its container metadata
//!   (`creation_time`, `date`, `title`, ISO 6709 `location`). In every case
//!   the file's times are set to the moment recording started, the way a
//!   camera stamps a photo.
//! - `<base>.json`: the sidecar. Everything the device knew (start, end,
//!   timezone, location, device, the uploaded bytes' sha256) plus the
//!   transcript state. It is what makes a repeated upload idempotent.
//! - `<base>.md` and `<base>.transcript.json`: the transcript, front matter
//!   first, carrying the same datetime.
//!
//! There is no table. A person can move, back up or sync the folder with any
//! tool, and amux holds no second copy of the truth to disagree with it.
//!
//! Folder: `AMUX_RECORDINGS_DIR` (server.env) wins, then the `recordings_dir`
//! pref the tab writes, then `~/Recordings`.

use super::fs::{expanduser, is_dangerous_write, is_path_allowed};
use super::AppState;
use crate::db::{PendingEvent, WriteOutcome};
use crate::runtime_jobs::registry;
use amux_core::revision::{EntityType, MutationKind};
use axum::extract::{Path as AxPath, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use sha2::Digest;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

const ENV_DIR: &str = "AMUX_RECORDINGS_DIR";
const ENV_MODEL: &str = "AMUX_RECORDINGS_WHISPER_MODEL";
const PREF_DIR: &str = "recordings_dir";
const DEFAULT_DIR: &str = "~/Recordings";
/// ggml-base.en transcribed 11 s of speech in 4.6 s on this Intel host;
/// small.en took 13.6 s, slower than real time. Override with the env var.
const DEFAULT_MODEL: &str = "base.en";
const SIDECAR_KIND: &str = "amux-recording";
/// A day of 32 kbps speech is about 350 MB. This bounds a mistake, not a use.
const MAX_UPLOAD_BYTES: usize = 1 << 30;
/// A screen recording streams to disk instead of memory. An hour of a 1080p
/// call is 1 to 3 GB; this bounds a mistake, not a use.
const MAX_VIDEO_UPLOAD_BYTES: u64 = 32 << 30;
pub(crate) const MAX_TRANSCRIBE_ATTEMPTS: i64 = 3;
/// Gemini gets a long recording in pieces of this many seconds.
const GEMINI_PIECE_S: u64 = 600;
/// A `running` transcript older than this belongs to a process that died.
const RUNNING_STALE_MS: i64 = 30 * 60 * 1000;
/// One job tick stops STARTING new transcriptions after this long, so a
/// backlog drains across ticks instead of pinning one tick for hours.
const TICK_BUDGET: Duration = Duration::from_secs(10 * 60);

/// Serializes writes into the folder: an upload's check-then-write and the
/// job's read-modify-write of a sidecar. Never held across a transcription.
static FOLDER_LOCK: Mutex<()> = Mutex::new(());

fn folder_lock() -> std::sync::MutexGuard<'static, ()> {
    FOLDER_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list))
        .route("/config", get(get_config).post(post_config))
        // Body limit off: the handler reads up to MAX_UPLOAD_BYTES itself and
        // must be the one to answer, like /api/dictate.
        .route(
            "/upload",
            post(upload).layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route("/screen/events", post(screen_event))
        .route("/{id}", get(get_one))
        .route("/{id}/transcribe", post(retranscribe))
        .route("/{id}/trim", post(trim))
        .merge(super::recording_sessions::routes())
        .merge(super::recording_live::routes())
        .merge(super::notetaker::routes())
}

// ---- folder ----------------------------------------------------------------

fn env_dir() -> Option<String> {
    std::env::var(ENV_DIR)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn pref_dir(conn: &rusqlite::Connection) -> Option<String> {
    let raw: String = conn
        .query_row("SELECT value FROM prefs WHERE key=?1", [PREF_DIR], |r| {
            r.get(0)
        })
        .ok()?;
    // Tolerate a JSON-quoted value, which is how the generic prefs API stores strings.
    let v = serde_json::from_str::<String>(&raw).unwrap_or(raw);
    Some(v.trim().to_string()).filter(|s| !s.is_empty())
}

/// The folder and which setting chose it: `env`, `pref` or `default`.
pub(crate) fn resolve_dir(conn: &rusqlite::Connection) -> (PathBuf, &'static str) {
    if let Some(d) = env_dir() {
        return (expanduser(&d), "env");
    }
    if let Some(d) = pref_dir(conn) {
        return (expanduser(&d), "pref");
    }
    (expanduser(DEFAULT_DIR), "default")
}

async fn current_dir(state: &AppState) -> anyhow::Result<(PathBuf, &'static str)> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<(PathBuf, &'static str)> {
        let conn = store.read()?;
        Ok(resolve_dir(&conn))
    })
    .await?
}

/// The recordings folder for a handler: resolved and checked against the
/// write policy, or the error response to return.
pub(crate) async fn folder(state: &AppState) -> Result<PathBuf, Response> {
    let (dir, source) = current_dir(state)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    validate_dir(&dir.display().to_string())
        .map_err(|(s, m)| err(s, format!("the recordings folder ({source}) is refused: {m}")))?;
    Ok(dir)
}

pub(crate) fn folder_lock_pub() -> std::sync::MutexGuard<'static, ()> {
    folder_lock()
}

pub(crate) fn find_sidecar_pub(dir: &Path, id: &str) -> Option<(PathBuf, Value)> {
    find_sidecar(dir, id)
}

/// Where recordings may be written. The Files API's own path policy, so the
/// tab cannot aim audio at `~/.ssh` or a launch-agent folder.
pub(crate) fn validate_dir(raw: &str) -> Result<PathBuf, (StatusCode, String)> {
    let t = raw.trim();
    if t.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "dir required".into()));
    }
    let p = expanduser(t);
    if !p.is_absolute() {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("use an absolute path or one starting with ~/: {t}"),
        ));
    }
    if !is_path_allowed(&p) || is_dangerous_write(&p) {
        return Err((
            StatusCode::FORBIDDEN,
            format!("amux will not write recordings into {t}"),
        ));
    }
    if p.exists() && !p.is_dir() {
        return Err((StatusCode::BAD_REQUEST, format!("not a folder: {t}")));
    }
    Ok(p)
}

// ---- what the device sent ----------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Location {
    pub lat: f64,
    pub lon: f64,
    pub accuracy_m: Option<f64>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecordingMeta {
    pub id: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub dur_ms: i64,
    /// Minutes EAST of UTC on the device when recording started (EDT is -240).
    pub tz_offset_min: i32,
    pub mime: String,
    pub ext: &'static str,
    pub location: Option<Location>,
    pub device: String,
    pub recovered: bool,
    /// A screen recording's origin (`SCREEN_SOURCES`), None for audio.
    pub source: Option<&'static str>,
}

impl RecordingMeta {
    /// A screen recording: a video container, or any upload naming a screen source.
    pub(crate) fn is_video(&self) -> bool {
        self.source.is_some() || matches!(self.ext, "mp4" | "mov")
    }
}

/// Where a screen recording came from: the Mac app capturing a window, a
/// dragged region or a whole display, the browser's screen share, or the iOS
/// broadcast extension. The same names label the `screen_recording_*` verdicts.
pub(crate) const SCREEN_SOURCES: &[&str] = &["mac-window", "mac-region", "mac-display", "browser", "ios"];

#[derive(serde::Deserialize, Default)]
pub struct UploadQuery {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    ended_at: Option<String>,
    #[serde(default)]
    dur_ms: Option<String>,
    #[serde(default)]
    tz_offset_min: Option<String>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    lat: Option<String>,
    #[serde(default)]
    lon: Option<String>,
    #[serde(default)]
    accuracy_m: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    recovered: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

impl UploadQuery {
    /// The same fields from a session manifest, so a session is checked by
    /// exactly the rules a one-shot upload is.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        id: Option<String>, started_at: Option<String>, ended_at: Option<String>, dur_ms: Option<String>,
        tz_offset_min: Option<String>, mime: Option<String>, lat: Option<String>, lon: Option<String>,
        accuracy_m: Option<String>, device: Option<String>, recovered: Option<String>,
    ) -> Self {
        UploadQuery { id, started_at, ended_at, dur_ms, tz_offset_min, mime, lat, lon, accuracy_m, device, recovered, source: None }
    }
}

fn ext_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => Some("m4a"),
        "audio/webm" | "video/webm" => Some("webm"),
        "audio/ogg" | "application/ogg" => Some("ogg"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "audio/aac" => Some("aac"),
        // Screen recordings: the Mac app and iOS write MPEG-4, a browser WebM.
        "video/mp4" => Some("mp4"),
        "video/quicktime" => Some("mov"),
        _ => None,
    }
}

/// Containers ffmpeg can write these tags into. Raw AAC and WAV cannot carry
/// them, so for those the datetime lives on the file and in the sidecar.
fn embeddable(ext: &str) -> bool {
    matches!(ext, "m4a" | "webm" | "ogg" | "mp3" | "mp4" | "mov")
}

pub(crate) fn valid_id(id: &str) -> bool {
    (6..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn num<T: std::str::FromStr>(v: &Option<String>) -> Option<T> {
    v.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse().ok())
}

pub(crate) fn parse_meta(
    q: &UploadQuery,
    content_type: &str,
    now: i64,
) -> Result<RecordingMeta, (StatusCode, String)> {
    let bad = |m: String| (StatusCode::BAD_REQUEST, m);
    let id = q.id.as_deref().unwrap_or("").trim().to_string();
    if !valid_id(&id) {
        return Err(bad("id must be 6 to 64 letters, digits, - or _".into()));
    }
    let started: i64 =
        num(&q.started_at).ok_or_else(|| bad("started_at (epoch ms) required".into()))?;
    // 2000-01-01 up to a day ahead: a clock further off would misfile the recording.
    if !(946_684_800_000..=now + 86_400_000).contains(&started) {
        return Err(bad(format!(
            "started_at {started} is not a plausible recording time"
        )));
    }
    let dur_q: Option<i64> = num::<i64>(&q.dur_ms).filter(|d| *d >= 0);
    let ended = num::<i64>(&q.ended_at)
        .filter(|e| *e >= started)
        .or(dur_q.map(|d| started + d))
        .unwrap_or(started);
    let dur = dur_q.unwrap_or(ended - started);
    let tz: i32 = num(&q.tz_offset_min).unwrap_or(0);
    if !(-840..=840).contains(&tz) {
        return Err(bad(format!("tz_offset_min {tz} is out of range")));
    }
    let mime_raw = q
        .mime
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(content_type);
    let mime = mime_raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let ext = ext_for_mime(&mime).ok_or_else(|| {
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("unsupported audio or video type {mime:?}"),
        )
    })?;
    let source = match q.source.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(
            *SCREEN_SOURCES
                .iter()
                .find(|k| **k == s)
                .ok_or_else(|| bad(format!("source {s:?} is not one of {}", SCREEN_SOURCES.join(", "))))?,
        ),
    };
    let location = match (num::<f64>(&q.lat), num::<f64>(&q.lon)) {
        (Some(lat), Some(lon))
            if lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0 =>
        {
            Some(Location {
                lat,
                lon,
                accuracy_m: num::<f64>(&q.accuracy_m).filter(|a| a.is_finite() && *a >= 0.0),
            })
        }
        _ => None,
    };
    let device: String = q
        .device
        .as_deref()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let recovered = matches!(
        q.recovered.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    );
    Ok(RecordingMeta {
        id,
        started_at_ms: started,
        ended_at_ms: ended,
        dur_ms: dur,
        tz_offset_min: tz,
        mime,
        ext,
        location,
        device,
        recovered,
        source,
    })
}

// ---- time and names ----------------------------------------------------------

fn utc_of(ms: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms).unwrap_or_default()
}

fn local_of(ms: i64, tz_offset_min: i32) -> chrono::DateTime<chrono::FixedOffset> {
    let off = chrono::FixedOffset::east_opt(tz_offset_min * 60)
        .unwrap_or_else(|| chrono::FixedOffset::east_opt(0).expect("zero offset"));
    utc_of(ms).with_timezone(&off)
}

pub(crate) fn base_name(meta: &RecordingMeta) -> String {
    format!(
        "{}_{}",
        local_of(meta.started_at_ms, meta.tz_offset_min).format("%Y-%m-%d_%H-%M-%S"),
        meta.id
    )
}

/// ISO 6709, the form QuickTime and ffmpeg's mp4 `location` tag use.
pub(crate) fn iso6709(lat: f64, lon: f64) -> String {
    format!("{lat:+08.4}{lon:+09.4}/")
}

/// Stamp a file with the moment recording started: modified and accessed
/// time everywhere, creation time on macOS, so Finder and `ls -lt` order a
/// recording by when it was made rather than when it synced.
pub(crate) fn stamp_times(path: &Path, ms: i64) -> std::io::Result<()> {
    let t = UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64);
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    #[allow(unused_mut)]
    let mut times = std::fs::FileTimes::new().set_modified(t).set_accessed(t);
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::FileTimesExt;
        times = times.set_created(t);
    }
    f.set_times(times)
}

/// The ffmpeg remux that embeds the recording's datetime (and location, when
/// the device sent one) without re-encoding the audio.
pub(crate) fn metadata_args(meta: &RecordingMeta, input: &Path, output: &Path) -> Vec<String> {
    let local = local_of(meta.started_at_ms, meta.tz_offset_min);
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y", "-i"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    a.push(input.display().to_string());
    // A screen recording keeps every stream (video and its audio tracks).
    let map = if meta.is_video() { "0" } else { "0:a" };
    a.extend(
        ["-map", map, "-c", "copy", "-map_metadata", "-1"]
            .iter()
            .map(|s| s.to_string()),
    );
    let mut tags = vec![
        (
            "creation_time",
            utc_of(meta.started_at_ms)
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string(),
        ),
        ("date", local.format("%Y-%m-%d").to_string()),
        (
            "title",
            format!(
                "{} {}",
                if meta.is_video() && meta.source.is_some() { "Screen recording" } else { "Recording" },
                local.format("%Y-%m-%d %H:%M")
            ),
        ),
        (
            "comment",
            format!("amux recording {} started {}", meta.id, local.to_rfc3339()),
        ),
    ];
    if let Some(l) = &meta.location {
        tags.push(("location", iso6709(l.lat, l.lon)));
    }
    for (k, v) in tags {
        a.push("-metadata".into());
        a.push(format!("{k}={v}"));
    }
    if matches!(meta.ext, "m4a" | "mp4" | "mov") {
        a.push("-movflags".into());
        a.push("+faststart+use_metadata_tags".into());
    }
    a.push(output.display().to_string());
    a
}

/// Run a tool to completion under a deadline. The error names the tool and
/// carries the tail of its stderr, which goes to a file so a chatty tool can
/// never fill a pipe and hang.
pub(crate) fn run_bounded(bin: &Path, args: &[String], timeout: Duration) -> Result<(), String> {
    use std::io::{Read, Seek};
    let name = bin
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut errf = tempfile::tempfile().map_err(|e| format!("{name}: {e}"))?;
    let child_err = errf.try_clone().map_err(|e| format!("{name}: {e}"))?;
    let mut child = std::process::Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(child_err)
        .spawn()
        .map_err(|e| format!("{name}: {e}"))?;
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if t0.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{name} timed out after {}s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("{name}: {e}")),
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut stderr = String::new();
    let _ = errf.seek(std::io::SeekFrom::Start(0));
    let _ = errf.read_to_string(&mut stderr);
    let tail: Vec<char> = stderr.trim().chars().collect();
    let tail: String = tail[tail.len().saturating_sub(300)..].iter().collect();
    Err(format!("{name} exited with {status}: {tail}"))
}

// ---- sidecars ----------------------------------------------------------------

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn is_sidecar_name(name: &str) -> bool {
    !name.starts_with('.') && name.ends_with(".json") && !name.ends_with(".transcript.json")
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice::<Value>(&std::fs::read(path).ok()?).ok()
}

/// Every recording sidecar in `dir`, newest recording first. Other JSON files
/// in the folder are left alone.
pub(crate) fn read_sidecars(dir: &Path) -> Vec<(PathBuf, Value)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, Value)> = rd
        .flatten()
        .filter(|e| is_sidecar_name(&e.file_name().to_string_lossy()))
        .filter_map(|e| {
            let v = read_json(&e.path())?;
            (v["kind"] == SIDECAR_KIND && v["id"].is_string()).then(|| (e.path(), v))
        })
        .collect();
    out.sort_by_key(|(_, v)| std::cmp::Reverse(v["started_at"].as_i64().unwrap_or(0)));
    out
}

fn find_sidecar(dir: &Path, id: &str) -> Option<(PathBuf, Value)> {
    let suffix = format!("_{id}.json");
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        if !is_sidecar_name(&name) || !name.ends_with(&suffix) {
            return None;
        }
        let v = read_json(&e.path())?;
        (v["kind"] == SIDECAR_KIND && v["id"] == id).then(|| (e.path(), v))
    })
}

/// Change a sidecar under the folder lock, keeping every field `f` leaves alone.
pub(crate) fn update_sidecar(path: &Path, f: impl FnOnce(&mut Value)) -> std::io::Result<Value> {
    let _g = folder_lock();
    let mut v = read_json(path).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "unreadable sidecar"))?;
    f(&mut v);
    write_atomic(path, &serde_json::to_vec_pretty(&v).unwrap_or_default())?;
    if let Some(ms) = v["started_at"].as_i64() {
        let _ = stamp_times(path, ms);
    }
    Ok(v)
}

/// The recordings folder, for a job (no HTTP response to build).
pub(crate) async fn folder_path(state: &AppState) -> anyhow::Result<PathBuf> {
    current_dir(state).await.map(|(d, _)| d)
}

/// `write_transcript` for the live path (recording_live.rs).
pub(crate) fn write_transcript_pub(dir: &Path, sidecar: &Value, segments: &[Segment], engine: &str, model: &str,
    language: Value, t0: Instant) -> Result<Value, String> {
    write_transcript(dir, sidecar, segments, engine, model, language, t0)
}

/// Replace a sidecar's `transcript` object, keeping every other field exactly
/// as it is on disk.
fn set_transcript(path: &Path, transcript: Value) -> std::io::Result<Value> {
    let _g = folder_lock();
    let mut v = read_json(path).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "unreadable sidecar")
    })?;
    v["transcript"] = transcript;
    write_atomic(path, &serde_json::to_vec_pretty(&v).unwrap_or_default())?;
    if let Some(ms) = v["started_at"].as_i64() {
        let _ = stamp_times(path, ms);
    }
    Ok(v)
}

#[derive(Debug)]
pub(crate) enum StoreError {
    Conflict {
        existing_sha256: String,
        file: String,
    },
    Io(String),
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e.to_string())
    }
}

/// File one uploaded recording and return `(sidecar, deduped)`. The same id
/// with the same bytes is the device retrying and answers with what is
/// already there; the same id with DIFFERENT bytes is refused, because
/// overwriting would destroy the only other copy of someone's recording.
pub(crate) fn store_upload(
    dir: &Path,
    meta: &RecordingMeta,
    bytes: &[u8],
    ffmpeg: Option<&Path>,
) -> Result<(Value, bool), StoreError> {
    let _g = folder_lock();
    std::fs::create_dir_all(dir)?;
    let sha = hex::encode(sha2::Sha256::digest(bytes));
    if let Some(found) = existing_upload(dir, meta, &sha) {
        return found;
    }
    let upload_tmp = dir.join(format!(".{}.upload.{}", base_name(meta), meta.ext));
    std::fs::write(&upload_tmp, bytes)?;
    file_upload(dir, meta, &upload_tmp, &sha, bytes.len() as u64, ffmpeg, None)
}

/// The sidecar already filed under this id: the same bytes again is a
/// duplicate (Ok, deduped), different bytes are a conflict.
fn existing_upload(dir: &Path, meta: &RecordingMeta, sha: &str) -> Option<Result<(Value, bool), StoreError>> {
    let (_, existing) = find_sidecar(dir, &meta.id)?;
    let have = existing["upload_sha256"].as_str().unwrap_or("").to_string();
    if have == sha {
        return Some(Ok((existing, true)));
    }
    let file = existing["file"].as_str().unwrap_or("").to_string();
    Some(Err(StoreError::Conflict { existing_sha256: have, file }))
}

/// File an audio file that is already on disk (`src`, in `dir`, renamed into
/// place) and write its sidecar. `extra` is merged into the sidecar (a
/// session's tracks and gaps). Caller holds `folder_lock`.
pub(crate) fn file_upload(
    dir: &Path,
    meta: &RecordingMeta,
    src: &Path,
    sha: &str,
    upload_len: u64,
    ffmpeg: Option<&Path>,
    extra: Option<Value>,
) -> Result<(Value, bool), StoreError> {
    if let Some(found) = existing_upload(dir, meta, sha) {
        let _ = std::fs::remove_file(src);
        return found;
    }
    let base = base_name(meta);
    let audio = dir.join(format!("{base}.{}", meta.ext));
    let upload_tmp = dir.join(format!(".{base}.upload.{}", meta.ext));
    if src != upload_tmp {
        std::fs::rename(src, &upload_tmp)?;
    }
    let (embedded, metadata_error): (bool, Option<String>) = match ffmpeg {
        Some(ff) if embeddable(meta.ext) => {
            let out_tmp = dir.join(format!(".{base}.meta.{}", meta.ext));
            let budget = Duration::from_secs(60 + (upload_len >> 20) * 2);
            let ran = run_bounded(ff, &metadata_args(meta, &upload_tmp, &out_tmp), budget);
            let wrote = std::fs::metadata(&out_tmp)
                .map(|m| m.len() > 0)
                .unwrap_or(false);
            if ran.is_ok() && wrote {
                std::fs::rename(&out_tmp, &audio)?;
                let _ = std::fs::remove_file(&upload_tmp);
                (true, None)
            } else {
                let _ = std::fs::remove_file(&out_tmp);
                std::fs::rename(&upload_tmp, &audio)?;
                let why = ran
                    .err()
                    .unwrap_or_else(|| "ffmpeg wrote an empty file".into());
                tracing::warn!("[recordings] metadata not embedded for {}: {why}; stored the audio as uploaded", meta.id);
                (false, Some(why))
            }
        }
        Some(_) => {
            std::fs::rename(&upload_tmp, &audio)?;
            let why = format!(
                ".{} files cannot carry these tags; the datetime is on the file and in the sidecar",
                meta.ext
            );
            (false, Some(why))
        }
        None => {
            std::fs::rename(&upload_tmp, &audio)?;
            tracing::warn!(
                "[recordings] ffmpeg not found, so {} was stored without embedded metadata",
                meta.id
            );
            (false, Some("ffmpeg not found".into()))
        }
    };
    stamp_times(&audio, meta.started_at_ms)?;
    let final_bytes = std::fs::metadata(&audio)?.len();
    let file = audio
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sidecar = json!({
        "kind": SIDECAR_KIND,
        "schema": 1,
        "id": meta.id,
        "file": file,
        "path": audio.display().to_string(),
        "mime": meta.mime,
        "bytes": final_bytes,
        "upload_bytes": upload_len,
        "upload_sha256": sha,
        "started_at": meta.started_at_ms,
        "ended_at": meta.ended_at_ms,
        "dur_ms": meta.dur_ms,
        "tz_offset_min": meta.tz_offset_min,
        "recorded_at_utc": utc_of(meta.started_at_ms).to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "recorded_at_local": local_of(meta.started_at_ms, meta.tz_offset_min).to_rfc3339(),
        "location": meta.location.as_ref().map(|l| json!({
            "lat": l.lat, "lon": l.lon, "accuracy_m": l.accuracy_m, "iso6709": iso6709(l.lat, l.lon),
        })),
        "device": meta.device,
        "recovered": meta.recovered,
        "media": if meta.is_video() { "video" } else { "audio" },
        "source": meta.source,
        "metadata_embedded": embedded,
        "metadata_error": metadata_error,
        "synced_at": now_ms(),
        "transcript": { "status": "pending", "attempts": 0 },
    });
    let mut sidecar = sidecar;
    if let (Some(obj), Some(Value::Object(more))) = (sidecar.as_object_mut(), extra) {
        obj.extend(more);
    }
    let sidecar_path = dir.join(format!("{base}.json"));
    write_atomic(
        &sidecar_path,
        &serde_json::to_vec_pretty(&sidecar).unwrap_or_default(),
    )?;
    let _ = stamp_times(&sidecar_path, meta.started_at_ms);
    Ok((sidecar, false))
}

// ---- transcription -------------------------------------------------------------

pub(crate) struct Transcriber {
    pub bin: PathBuf,
    pub model: PathBuf,
    pub threads: usize,
}

fn model_path() -> PathBuf {
    let raw = std::env::var(ENV_MODEL)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    if raw.contains('/') {
        return expanduser(&raw);
    }
    let stem = raw.trim_start_matches("ggml-").trim_end_matches(".bin");
    crate::config::amux_home()
        .join("models")
        .join(format!("ggml-{stem}.bin"))
}

/// The local engine, or why there is none, in words a person can act on.
pub(crate) fn transcriber() -> Result<Transcriber, String> {
    let bin = std::env::var("AMUX_WHISPER_CLI")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| super::file_viewer::find_bin("whisper-cli"))
        .ok_or_else(|| {
            format!(
                "whisper-cli is not installed on this server ({})",
                super::transcription::install_hint("whisper-cpp", "build it from github.com/ggml-org/whisper.cpp")
            )
        })?;
    let model = model_path();
    if !model.is_file() {
        return Err(format!(
            "no local model at {} (put a whisper.cpp ggml model there, for example ggml-base.en.bin from huggingface.co/ggerganov/whisper.cpp)",
            model.display()
        ));
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get() / 2)
        .unwrap_or(4)
        .clamp(1, 8);
    Ok(Transcriber {
        bin,
        model,
        threads,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Segment {
    pub from_ms: i64,
    pub to_ms: i64,
    pub text: String,
}

fn ffmpeg_missing() -> String {
    format!("ffmpeg is not installed ({})", super::transcription::install_hint("ffmpeg", "apt install ffmpeg"))
}

/// The local engine for the transcription setting: `Ok(model)` when
/// whisper.cpp and ffmpeg can run here, else why not.
pub(crate) fn local_status() -> Result<String, String> {
    super::file_viewer::find_bin("ffmpeg").ok_or_else(ffmpeg_missing)?;
    let t = transcriber()?;
    Ok(t.model.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
}

/// Everything a transcription pass needs from the database, read once by the
/// job so the pass itself runs without a connection.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    /// The Recordings setting (Settings > Connect > Transcription).
    pub pref: super::transcription::Pref,
    /// The cloud engines a recording may go to, in order: the chosen one
    /// first, then each other one with a key (api/stt.rs). Empty: none.
    pub cloud: Vec<super::stt::Cloud>,
    /// The vocabulary prompt cloud engines are given.
    pub vocab: String,
}

impl Plan {
    pub(crate) fn read(conn: &rusqlite::Connection) -> Plan {
        Plan {
            pref: super::transcription::pref_for(conn, super::stt::Use::Recordings),
            cloud: super::stt::cloud_chain(conn, super::stt::Use::Recordings),
            vocab: super::dictation::dictation_vocab(conn),
        }
    }
    /// The engine this plan resolves to on this host.
    pub(crate) fn engine(&self) -> (super::transcription::Engine, Result<(PathBuf, Transcriber), String>) {
        let local = super::file_viewer::find_bin("ffmpeg")
            .ok_or_else(ffmpeg_missing)
            .and_then(|ff| transcriber().map(|t| (ff, t)));
        let e = super::transcription::choose(
            self.pref,
            local.as_ref().map(|_| ()).map_err(String::as_str),
            !self.cloud.is_empty(),
        );
        (e, local)
    }
}

/// Gemini takes audio inline up to about 20 MB per request.
const GEMINI_MAX_AUDIO: usize = 18 * 1024 * 1024;

/// Run a future from the blocking transcription pass: the job runs it on a
/// blocking thread inside the runtime, a unit test on a bare thread.
pub(crate) fn block_on<F: std::future::Future>(f: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => h.block_on(f),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime")
            .block_on(f),
    }
}

/// Transcribe one stored recording with the cloud engines the Recordings
/// setting allows, in order (api/stt.rs): the chosen one first, the next one
/// on a provider error. One segment per piece: they return text, not offsets.
pub(crate) fn transcribe_one_cloud(
    dir: &Path,
    sidecar: &Value,
    ffmpeg: Option<&Path>,
    cloud: &[super::stt::Cloud],
    vocab: &str,
) -> Result<Value, String> {
    let t0 = Instant::now();
    let file = sidecar["file"].as_str().ok_or("the sidecar names no audio file")?;
    let audio = dir.join(file);
    if !audio.is_file() {
        return Err(format!("the audio file is missing: {}", audio.display()));
    }
    let dur_s = (sidecar["dur_ms"].as_i64().unwrap_or(0) / 1000).max(0) as u64;
    let work = tempfile::tempdir().map_err(|e| e.to_string())?;
    // Small mono speech audio when ffmpeg is here, in GEMINI_PIECE_S pieces:
    // one request per piece, so a two-hour meeting is twelve requests of about
    // 2.4 MB rather than one request over the inline cap (it failed every
    // recording longer than about an hour, 2026-10-27 audit).
    let pieces: Vec<(Vec<u8>, String)> = match ffmpeg {
        Some(ff) => {
            let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y", "-i"].iter().map(|s| s.to_string()).collect();
            a.push(audio.display().to_string());
            a.extend(["-ac", "1", "-ar", "16000", "-b:a", "32k", "-f", "segment", "-segment_time"].iter().map(|s| s.to_string()));
            a.push(GEMINI_PIECE_S.to_string());
            a.push(work.path().join("piece%04d.mp3").display().to_string());
            run_bounded(ff, &a, Duration::from_secs(120 + dur_s / 4))?;
            let mut names: Vec<PathBuf> = std::fs::read_dir(work.path()).map_err(|e| e.to_string())?
                .flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "mp3")).collect();
            names.sort();
            names.iter().map(|p| std::fs::read(p).map(|b| (b, "audio/mpeg".to_string())).map_err(|e| e.to_string()))
                .collect::<Result<_, _>>()?
        }
        None => vec![(
            std::fs::read(&audio).map_err(|e| e.to_string())?,
            sidecar["mime"].as_str().unwrap_or("audio/webm").split(';').next().unwrap_or("audio/webm").to_string(),
        )],
    };
    if let Some((b, _)) = pieces.iter().find(|(b, _)| b.len() > GEMINI_MAX_AUDIO) {
        return Err(format!(
            "the audio is {} MB, more than the {} MB Gemini takes in one request, and without ffmpeg it cannot be split; \
             install ffmpeg or choose a local engine in {}",
            b.len() >> 20,
            GEMINI_MAX_AUDIO >> 20,
            super::transcription::SETTING
        ));
    }
    let total_ms = sidecar["dur_ms"].as_i64().unwrap_or(0);
    let piece_ms = (GEMINI_PIECE_S * 1000) as i64;
    let n = pieces.len();
    let mut segments: Vec<Segment> = Vec::new();
    // The chain is reordered as it goes: an engine that failed a piece is
    // asked last for the rest, so one empty account costs one request.
    let mut chain: Vec<super::stt::Cloud> = cloud.to_vec();
    let mut fallback: Vec<Value> = Vec::new();
    let mut used: Option<(super::stt::Provider, String)> = None;
    for (i, (bytes, mime)) in pieces.iter().enumerate() {
        let piece_s = if n > 1 { GEMINI_PIECE_S } else { dur_s };
        let timeout = (90 + piece_s / 2).min(600);
        let heard = block_on(super::stt::transcribe_chain(super::stt::Use::Recordings, &chain, mime, bytes, vocab, timeout))
            .map_err(|e| if n > 1 { format!("piece {} of {n}: {e}", i + 1) } else { e })?;
        for (p, m, why) in &heard.fallback {
            if !fallback.iter().any(|f| f["engine"] == p.id()) {
                fallback.push(json!({"engine": p.id(), "model": m, "why": why}));
            }
            if let Some(pos) = chain.iter().position(|c| c.provider == *p) {
                let failed = chain.remove(pos);
                chain.push(failed);
            }
        }
        used = Some((heard.provider, heard.model.clone()));
        if !heard.text.trim().is_empty() {
            let from = i as i64 * piece_ms;
            let to = if i + 1 == n { total_ms.max(from) } else { from + piece_ms };
            segments.push(Segment { from_ms: from, to_ms: to, text: heard.text.trim().to_string() });
        }
    }
    let (engine, model) = used
        .map(|(p, m)| (p.id(), m))
        .or_else(|| chain.first().map(|c| (c.provider.id(), c.model.clone())))
        .unwrap_or(("none", String::new()));
    let mut t = write_transcript(dir, sidecar, &segments, engine, &model, Value::Null, t0)?;
    // The take says which engine it fell back from, and why.
    if !fallback.is_empty() {
        let whys: Vec<&str> = fallback.iter().filter_map(|f| f["why"].as_str()).collect();
        let label = super::stt::Provider::ALL.into_iter().find(|p| p.id() == engine).map(|p| p.label()).unwrap_or(engine);
        t["note"] = json!(format!("{label} transcribed this because {}.", whys.join(", and ")));
        t["fallback"] = Value::Array(fallback);
    }
    Ok(t)
}

/// whisper-cli's `-oj` output as segments, blank ones dropped.
pub(crate) fn parse_whisper_json(v: &Value) -> Vec<Segment> {
    v["transcription"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| {
                    let text = s["text"].as_str()?.trim().to_string();
                    (!text.is_empty()).then(|| Segment {
                        from_ms: s["offsets"]["from"].as_i64().unwrap_or(0),
                        to_ms: s["offsets"]["to"].as_i64().unwrap_or(0),
                        text,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

fn human_duration(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    match s {
        3600.. => format!("{}h {}m {}s", s / 3600, s / 60 % 60, s % 60),
        60.. => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{s}s"),
    }
}

/// The transcript file. Front matter carries the recording's own datetime, so
/// a notes app orders it by when it was said; then one line per segment with
/// its offset into the audio.
pub(crate) fn render_transcript(
    sidecar: &Value,
    segments: &[Segment],
    engine: &str,
    model: &str,
    transcribed_at: &str,
) -> String {
    let mut s = String::from("---\n");
    let _ = writeln!(
        s,
        "recorded_at: {}",
        sidecar["recorded_at_local"].as_str().unwrap_or("")
    );
    let _ = writeln!(
        s,
        "duration: {}",
        human_duration(sidecar["dur_ms"].as_i64().unwrap_or(0))
    );
    if let (Some(lat), Some(lon)) = (
        sidecar["location"]["lat"].as_f64(),
        sidecar["location"]["lon"].as_f64(),
    ) {
        let _ = writeln!(s, "location: {lat:.5}, {lon:.5}");
    }
    let _ = writeln!(s, "audio: {}", sidecar["file"].as_str().unwrap_or(""));
    let _ = writeln!(
        s,
        "engine: {engine}\nmodel: {model}\ntranscribed_at: {transcribed_at}\n---\n"
    );
    if segments.is_empty() {
        s.push_str("(no speech detected)\n");
    }
    for seg in segments {
        let _ = writeln!(s, "[{}] {}", clock(seg.from_ms), seg.text);
    }
    s
}

fn strip_front_matter(s: &str) -> &str {
    s.strip_prefix("---\n")
        .and_then(|rest| {
            rest.find("\n---\n")
                .map(|i| rest[i + 5..].trim_start_matches('\n'))
        })
        .unwrap_or(s)
}

/// Transcribe one stored recording and return the transcript state to record.
pub(crate) fn transcribe_one(
    dir: &Path,
    sidecar: &Value,
    tr: &Transcriber,
    ffmpeg: &Path,
) -> Result<Value, String> {
    let t0 = Instant::now();
    let file = sidecar["file"]
        .as_str()
        .ok_or("the sidecar names no audio file")?;
    let audio = dir.join(file);
    if !audio.is_file() {
        return Err(format!("the audio file is missing: {}", audio.display()));
    }
    let work = tempfile::tempdir().map_err(|e| e.to_string())?;
    let wav = work.path().join("audio.wav");
    let dur_s = (sidecar["dur_ms"].as_i64().unwrap_or(0) / 1000).max(0) as u64;
    let mut fargs: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y", "-i"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    fargs.push(audio.display().to_string());
    fargs.extend(
        ["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"]
            .iter()
            .map(|s| s.to_string()),
    );
    fargs.push(wav.display().to_string());
    run_bounded(ffmpeg, &fargs, Duration::from_secs(120 + dur_s / 4))?;
    let model_name = tr
        .model
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lang = if model_name.ends_with(".en") {
        "en"
    } else {
        "auto"
    };
    let out = work.path().join("out");
    let wargs: Vec<String> = vec![
        "-m".into(),
        tr.model.display().to_string(),
        "-f".into(),
        wav.display().to_string(),
        // The long form on purpose: tests/tmux_target_audit.rs reads every short
        // t-flag argument in server source as a tmux target, and this value is
        // a thread count (AMUX-4629).
        "--threads".into(),
        tr.threads.to_string(),
        "-l".into(),
        lang.into(),
        "-np".into(),
        "-oj".into(),
        "-of".into(),
        out.display().to_string(),
    ];
    // Three times real time plus model load. base.en ran 2.4x FASTER than real time here.
    run_bounded(&tr.bin, &wargs, Duration::from_secs(300 + dur_s * 3))?;
    let raw = std::fs::read(work.path().join("out.json"))
        .map_err(|e| format!("whisper-cli wrote no JSON: {e}"))?;
    let v: Value =
        serde_json::from_slice(&raw).map_err(|e| format!("whisper-cli JSON is unreadable: {e}"))?;
    let segments = parse_whisper_json(&v);
    write_transcript(dir, sidecar, &segments, "whisper.cpp", &model_name, v["result"]["language"].clone(), t0)
}

/// Write `<base>.md` and `<base>.transcript.json` and return the transcript
/// state to record, whichever engine produced the segments.
fn write_transcript(
    dir: &Path,
    sidecar: &Value,
    segments: &[Segment],
    engine: &str,
    model_name: &str,
    language: Value,
    t0: Instant,
) -> Result<Value, String> {
    let file = sidecar["file"].as_str().ok_or("the sidecar names no audio file")?;
    let base = file.rsplit_once('.').map(|(b, _)| b).unwrap_or(file);
    let started = sidecar["started_at"].as_i64().unwrap_or(0);
    let tz = sidecar["tz_offset_min"].as_i64().unwrap_or(0) as i32;
    let md_name = format!("{base}.md");
    let md = render_transcript(
        sidecar,
        segments,
        engine,
        model_name,
        &local_of(now_ms(), tz).to_rfc3339(),
    );
    write_atomic(&dir.join(&md_name), md.as_bytes()).map_err(|e| e.to_string())?;
    let _ = stamp_times(&dir.join(&md_name), started);
    let seg_name = format!("{base}.transcript.json");
    let seg_json = json!({
        "id": sidecar["id"],
        "engine": engine,
        "model": model_name,
        "language": language,
        "segments": segments.iter().map(|s| json!({"from_ms": s.from_ms, "to_ms": s.to_ms, "text": s.text})).collect::<Vec<_>>(),
    });
    write_atomic(
        &dir.join(&seg_name),
        &serde_json::to_vec_pretty(&seg_json).unwrap_or_default(),
    )
    .map_err(|e| e.to_string())?;
    let _ = stamp_times(&dir.join(&seg_name), started);
    let text = segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    Ok(json!({
        "status": "done",
        "engine": engine,
        "model": model_name,
        "md": md_name,
        "segments_file": seg_name,
        "words": text.split_whitespace().count(),
        "excerpt": text.chars().take(280).collect::<String>(),
        "finished_at": now_ms(),
        "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
    }))
}

/// The attempt about to start: (attempts, crashes, resumed after a crash).
/// A stale `running` died with its process and does not spend an attempt.
pub(crate) fn next_attempt(t: &Value) -> (i64, i64, bool) {
    let crashed = t["status"] == "running";
    let attempts = t["attempts"].as_i64().unwrap_or(0) + i64::from(!crashed);
    (attempts, t["crashes"].as_i64().unwrap_or(0) + i64::from(crashed), crashed)
}

/// Does this transcript state still owe work? `unavailable` does, so a
/// recording made before a model was installed is picked up afterwards.
pub(crate) fn needs_transcription(t: &Value, now: i64) -> bool {
    match t["status"].as_str().unwrap_or("pending") {
        "pending" | "unavailable" => true,
        "failed" => t["attempts"].as_i64().unwrap_or(0) < MAX_TRANSCRIBE_ATTEMPTS,
        "running" => now - t["running_since"].as_i64().unwrap_or(0) > RUNNING_STALE_MS,
        _ => false,
    }
}

static LAST_UNAVAILABLE: Mutex<String> = Mutex::new(String::new());

/// Record why nothing can be transcribed on every recording waiting for it,
/// and say so in the log once per distinct reason.
pub(crate) fn mark_unavailable(owed: &[(PathBuf, Value)], why: &str) {
    {
        let mut last = LAST_UNAVAILABLE.lock().unwrap_or_else(|p| p.into_inner());
        if *last != why {
            tracing::warn!(
                "[recordings] transcription unavailable: {why} ({} recordings waiting)",
                owed.len()
            );
            *last = why.to_string();
        }
    }
    for (path, v) in owed {
        let t = &v["transcript"];
        if t["status"] != "unavailable" || t["error"] != why {
            let _ = set_transcript(
                path,
                json!({"status": "unavailable", "error": why, "attempts": t["attempts"], "fresh": t["fresh"]}),
            );
        }
    }
}

/// One pass over `dir`: every recording that still owes a transcript, oldest
/// first, one at a time, until the tick budget is spent. Returns how many
/// transcripts were written.
#[cfg(test)]
pub(crate) fn transcribe_pending_in(dir: &Path, budget: Duration, plan: &Plan) -> usize {
    let opts = super::recording_live::Options { live: true, notes: false, organize: false };
    transcribe_pending_with(dir, budget, plan, opts)
}

/// The pass, with the Record options: a recording transcribed live is
/// finished from its live pieces, and a finished transcript owes notes when
/// the options ask for them.
pub(crate) fn transcribe_pending_with(dir: &Path, budget: Duration, plan: &Plan, opts: super::recording_live::Options) -> usize {
    let now = now_ms();
    let mut owed: Vec<(PathBuf, Value)> = read_sidecars(dir)
        .into_iter()
        .filter(|(_, v)| needs_transcription(&v["transcript"], now))
        .collect();
    if owed.is_empty() {
        return 0;
    }
    owed.reverse();
    use super::transcription::Engine;
    let (engine, local) = plan.engine();
    let local = match engine {
        Engine::Unavailable(why) => {
            // Words the app heard need no engine here.
            let (whole, rest): (Vec<_>, Vec<_>) = owed.into_iter().partition(|(_, v)| super::recording_live::needs_no_engine(v));
            mark_unavailable(&rest, &why);
            if whole.is_empty() { return 0; }
            owed = whole;
            None
        }
        Engine::Local => local.ok(),
        Engine::Cloud => None,
    };
    let ffmpeg_for_cloud = super::file_viewer::find_bin("ffmpeg");
    LAST_UNAVAILABLE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    let t0 = Instant::now();
    let mut done = 0;
    for (path, v) in owed {
        if t0.elapsed() > budget {
            break;
        }
        let id = v["id"].as_str().unwrap_or("").to_string();
        // A stale `running` is an attempt whose process died (a crash, a
        // deploy): it is retried without spending another attempt. Crashes are
        // counted on their own, so a recording that kills the process every
        // time still stops after MAX_TRANSCRIBE_ATTEMPTS.
        let (attempts, crashes, crashed) = next_attempt(&v["transcript"]);
        if crashes >= MAX_TRANSCRIBE_ATTEMPTS {
            tracing::warn!(id, crashes, measured = true, n_considered = 1, verdict = "recording_transcribe_crashed_out",
                "[recordings] transcription died with its process every time; giving up on this recording");
            let _ = set_transcript(&path, json!({"status": "failed", "attempts": MAX_TRANSCRIBE_ATTEMPTS, "crashes": crashes,
                "error": format!("the transcription process died {crashes} times on this recording"), "finished_at": now_ms()}));
            continue;
        }
        if crashed {
            tracing::warn!(id, crashes, measured = true, n_considered = 1, verdict = "recording_transcribe_resumed_after_crash",
                "[recordings] a transcription whose process died is retried without spending an attempt");
        }
        if set_transcript(
            &path,
            json!({"status": "running", "running_since": now_ms(), "attempts": attempts, "crashes": crashes, "fresh": v["transcript"]["fresh"]}),
        )
        .is_err()
        {
            continue;
        }
        // Transcribed live: the pieces are kept and only the tail is new work.
        let from_live = super::recording_live::transcribe_with_live(dir, &v, super::recording_live::ClipEngine::from_plan(plan).ok().as_ref());
        let result = match (from_live, &local, plan.cloud.is_empty()) {
            (Some(r), _, _) => r,
            (None, Some((ffmpeg, tr)), _) => transcribe_one(dir, &v, tr, ffmpeg),
            (None, None, false) => transcribe_one_cloud(dir, &v, ffmpeg_for_cloud.as_deref(), &plan.cloud, &plan.vocab),
            (None, None, true) => Err("no transcription engine".to_string()),
        };
        match result {
            Ok(mut t) => {
                t["attempts"] = json!(attempts);
                tracing::info!(
                    "[recordings] transcribed {id}: {} words in {}s",
                    t["words"],
                    t["secs"]
                );
                let _ = update_sidecar(&path, |s| {
                    s["transcript"] = t;
                    super::recording_live::owe_notes(s, opts);
                });
                done += 1;
            }
            Err(e) => {
                tracing::warn!(
                    "[recordings] transcription failed for {id} (attempt {attempts} of {MAX_TRANSCRIBE_ATTEMPTS}): {e}"
                );
                let _ = set_transcript(
                    &path,
                    json!({"status": "failed", "error": e, "attempts": attempts, "finished_at": now_ms(), "fresh": v["transcript"]["fresh"]}),
                );
            }
        }
    }
    done
}

/// The `recordings-transcribe` job's tick.
pub async fn transcribe_pending(state: AppState) {
    let dir = match current_dir(&state).await {
        Ok((d, _)) => d,
        Err(e) => {
            tracing::warn!("[recordings] could not resolve the recordings folder: {e}");
            return;
        }
    };
    let store = state.store.clone();
    let notes_dir = dir.clone();
    let _ = tokio::task::spawn_blocking(move || {
        // Sessions first: a finished or abandoned session becomes a filed
        // recording, which this same tick can then transcribe.
        let ffmpeg = super::file_viewer::find_bin("ffmpeg");
        let (filed, failed) = super::recording_sessions::session_folders(&dir).iter()
            .map(|d| super::recording_sessions::finish_sessions_in(d, ffmpeg.as_deref(), now_ms()))
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        if filed + failed > 0 {
            tracing::info!(filed, failed, measured = true, n_considered = filed + failed,
                verdict = "recording_sessions_tick", "recordings: assembled finished sessions");
        }
        let (plan, opts) = match store.read() {
            Ok(conn) => (Plan::read(&conn), super::recording_live::options(&conn)),
            Err(e) => {
                tracing::warn!("[recordings] could not read the transcription setting: {e}");
                return 0;
            }
        };
        transcribe_pending_with(&dir, TICK_BUDGET, &plan, opts)
    })
    .await;
    // Notes and meeting understanding follow the transcripts, in this tick.
    super::recording_live::notes_pass(&state, &notes_dir).await;
}

// ---- handlers --------------------------------------------------------------------

async fn config_json(state: &AppState) -> anyhow::Result<Value> {
    let (dir, source) = current_dir(state).await?;
    let store = state.store.clone();
    let (engine, ffmpeg, resolved, plan) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let plan = Plan::read(&*store.read()?);
        let (resolved, _) = plan.engine();
        Ok((transcriber(), super::file_viewer::find_bin("ffmpeg"), resolved, plan))
    })
    .await??;
    let model = model_path();
    let model_name = model
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    use super::transcription::Engine;
    let setting = json!({"engine": plan.pref.as_str(), "where": super::transcription::SETTING});
    let transcriber = match (resolved, engine) {
        (Engine::Local, Ok(t)) => json!({
            "available": true, "engine": "whisper.cpp", "bin": t.bin.display().to_string(),
            "model": model_name, "model_path": t.model.display().to_string(), "threads": t.threads,
            "setting": setting,
        }),
        (Engine::Cloud, _) => json!({
            "available": true,
            "engine": plan.cloud.first().map(|c| c.provider.id()).unwrap_or("none"),
            "model": plan.cloud.first().map(|c| c.model.clone()).unwrap_or_default(),
            "fallback": plan.cloud.iter().skip(1).map(|c| c.provider.id()).collect::<Vec<_>>(),
            "setting": setting,
        }),
        (Engine::Unavailable(why), _) => json!({
            "available": false, "engine": "none", "model": model_name, "model_path": model.display().to_string(),
            "why_unavailable": why, "setting": setting,
        }),
        (Engine::Local, Err(why)) => json!({
            "available": false, "engine": "none", "why_unavailable": why, "setting": setting,
        }),
    };
    Ok(json!({
        "dir": dir.display().to_string(),
        "dir_source": source,
        "dir_exists": dir.is_dir(),
        "env_var": ENV_DIR,
        "ffmpeg": ffmpeg.is_some(),
        "transcriber": transcriber,
        "job": registry::ids::RECORDINGS_TRANSCRIBE,
        // False when fleet isolation registered the job without its loop: then
        // nothing transcribes on this server, and the tab should say so.
        "job_running": registry::is_triggerable(registry::ids::RECORDINGS_TRANSCRIBE),
    }))
}

async fn get_config(State(state): State<AppState>) -> Response {
    match config_json(&state).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn post_config(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    if let Some(v) = env_dir() {
        return err(
            StatusCode::CONFLICT,
            format!("{ENV_DIR} is set to {v} in the server environment and wins over this setting; change it there"),
        );
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let dir = match validate_dir(body["dir"].as_str().unwrap_or("")) {
        Ok(p) => p,
        Err((s, m)) => return err(s, m),
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return err(
            StatusCode::BAD_REQUEST,
            format!("could not create {}: {e}", dir.display()),
        );
    }
    let value = dir.display().to_string();
    let write = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO prefs (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                rusqlite::params![PREF_DIR, value],
            )?;
            Ok(WriteOutcome {
                applied: true,
                events: vec![PendingEvent {
                    entity_type: EntityType::Other("pref".into()),
                    entity_id: PREF_DIR.into(),
                    mutation: MutationKind::Updated,
                    payload: None,
                }],
            })
        })
        .await;
    if let Err(e) = write {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    tracing::info!("[recordings] folder set to {}", dir.display());
    get_config(State(state)).await
}

#[derive(serde::Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    limit: Option<String>,
}

async fn list(State(state): State<AppState>, Query(q): Query<ListQuery>) -> Response {
    let (dir, source) = match current_dir(&state).await {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let limit = q
        .limit
        .as_deref()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 1000);
    let d = dir.clone();
    let rows = tokio::task::spawn_blocking(move || read_sidecars(&d))
        .await
        .unwrap_or_default();
    Json(json!({
        "dir": dir.display().to_string(),
        "dir_source": source,
        "dir_exists": dir.is_dir(),
        "n": rows.len(),
        "recordings": rows.into_iter().take(limit).map(|(_, v)| v).collect::<Vec<_>>(),
    }))
    .into_response()
}

async fn get_one(State(state): State<AppState>, AxPath(id): AxPath<String>) -> Response {
    if !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such recording");
    }
    let dir = match current_dir(&state).await {
        Ok((d, _)) => d,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let found = tokio::task::spawn_blocking(move || {
        let (_, mut v) = find_sidecar(&dir, &id)?;
        if let Some(md) = v["transcript"]["md"].as_str().map(str::to_string) {
            if let Ok(text) = std::fs::read_to_string(dir.join(md)) {
                v["transcript"]["text"] = json!(strip_front_matter(&text));
            }
        }
        // The lines, for the transcript view: who, when, what.
        if let Some(f) = v["transcript"]["segments_file"].as_str().map(str::to_string) {
            if let Some(j) = read_json(&dir.join(f)) {
                v["transcript"]["segments"] = j["segments"].clone();
                if let Some(i) = super::recording_insights::of(&j["segments"]) {
                    v["insights"] = i;
                }
            }
        }
        // Not finished yet: the words it had while it ran, so the page never goes empty.
        if v["transcript"]["segments"].is_null() && v["transcript"]["status"] != "done" {
            let lines = super::recording_live::live_lines(&v);
            if !lines.is_empty() { v["transcript"]["segments"] = json!(lines); }
        }
        v["them_name"] = json!(super::recording_insights::them_name(&v));
        v["formats"] = json!(super::recording_insights::FORMATS.iter().map(|f| json!({"id": f.0, "name": f.1})).collect::<Vec<_>>());
        if let Some(md) = v["notes"]["md"].as_str().map(str::to_string) {
            if let Ok(text) = std::fs::read_to_string(dir.join(md)) {
                v["notes"]["text"] = json!(text);
            }
        }
        Some(v)
    })
    .await
    .ok()
    .flatten();
    match found {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "no such recording"),
    }
}

/// `POST /{id}/transcribe`: again, from the audio. `{"keep": true}` keeps the
/// words there are and fills only the stretches with sound and no words.
async fn retranscribe(State(state): State<AppState>, AxPath(id): AxPath<String>, body: axum::body::Bytes) -> Response {
    let keep = serde_json::from_slice::<Value>(&body).is_ok_and(|b| b["keep"] == true);
    if !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such recording");
    }
    let dir = match current_dir(&state).await {
        Ok((d, _)) => d,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let key = id.clone();
    let reset = tokio::task::spawn_blocking(move || {
        let (path, _) = find_sidecar(&dir, &key)?;
        set_transcript(&path, json!({"status": "pending", "attempts": 0, "fresh": !keep})).ok()
    })
    .await
    .ok()
    .flatten();
    let Some(v) = reset else {
        return err(StatusCode::NOT_FOUND, "no such recording");
    };
    let triggered = registry::trigger(registry::ids::RECORDINGS_TRANSCRIBE);
    if !triggered {
        // The person pressed "Transcribe again"; a job that is switched off (or
        // a server without its loop) must not turn that into a silent no-op.
        tracing::info!(id = %id, measured = true, n_considered = 1, verdict = "recordings_transcribe_direct",
            "recordings-transcribe job is not running here; transcribing this request directly");
        tokio::spawn(transcribe_pending(state.clone()));
    }
    Json(json!({"ok": true, "id": id, "transcript": v["transcript"], "triggered": triggered, "direct": !triggered}))
        .into_response()
}

/// `POST /{id}/trim {from_ms, to_ms}` keeps the part of a recording between
/// two times as `<base>.trim.<ext>` beside it; `{restore: true}` removes that
/// copy. The original is never changed, so a trim can always be undone
/// (Athena's trim with restore, research/athena-vs-amux-2026-12-20.md item 12).
/// The copy holds nothing from outside the range ([`trim_args`]): a share link
/// (the Record tab publishes through Apps) publishes this file when there is one.
async fn trim(State(state): State<AppState>, AxPath(id): AxPath<String>, Json(body): Json<Value>) -> Response {
    if !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such recording");
    }
    let dir = match current_dir(&state).await {
        Ok((d, _)) => d,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let restore = body.get("restore").and_then(Value::as_bool).unwrap_or(false);
    let from = body.get("from_ms").and_then(Value::as_i64).unwrap_or(0);
    let to = body.get("to_ms").and_then(Value::as_i64).unwrap_or(0);
    if !restore && (from < 0 || to <= from) {
        return err(StatusCode::BAD_REQUEST, "send {from_ms, to_ms} with to_ms after from_ms, or {restore: true}");
    }
    let ffmpeg = super::file_viewer::find_bin("ffmpeg");
    let out = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let (path, v) = find_sidecar(&dir, &id).ok_or((StatusCode::NOT_FOUND, "no such recording".to_string()))?;
        let file = v["file"].as_str().ok_or((StatusCode::CONFLICT, "the recording names no media file".to_string()))?.to_string();
        let (base, ext) = file.rsplit_once('.').unwrap_or((file.as_str(), "mp4"));
        let trimmed = dir.join(format!("{base}.trim.{ext}"));
        if restore {
            let had = trimmed.exists();
            let _ = std::fs::remove_file(&trimmed);
            let v = update_sidecar(&path, |v| {
                if let Some(o) = v.as_object_mut() {
                    o.remove("trim");
                }
            })
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            tracing::info!(id = %id, had_trim = had, measured = true, n_considered = 1, verdict = "recording_trim_restored",
                "[recordings] the trimmed copy was removed; the original plays again");
            return Ok(v);
        }
        if let Some(dur) = v["dur_ms"].as_i64().filter(|d| *d > 0) {
            if from >= dur {
                return Err((StatusCode::BAD_REQUEST, format!("from_ms is past the end of the recording ({dur} ms)")));
            }
        }
        let ff = ffmpeg.ok_or((StatusCode::SERVICE_UNAVAILABLE, ffmpeg_missing()))?;
        let src = dir.join(&file);
        let tmp = dir.join(format!(".{base}.trim.{}.{ext}", ulid::Ulid::new()));
        let video = v["media"] == "video" || matches!(ext, "mp4" | "mov");
        let args = trim_args(&src, &tmp, ext, video, from, to);
        // A video is encoded again: allow twice its length.
        let ran = run_bounded(&ff, &args, Duration::from_secs(120 + (to - from).max(0) as u64 / 500));
        let bytes = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        if let Err(e) = ran.and_then(|_| if bytes > 0 { Ok(()) } else { Err("ffmpeg wrote an empty file".into()) }) {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!(id = %id, from_ms = from, to_ms = to, measured = true, n_considered = 1, verdict = "recording_trim_failed",
                "[recordings] trim failed: {e}");
            return Err((StatusCode::UNPROCESSABLE_ENTITY, format!("the trim failed: {e}")));
        }
        std::fs::rename(&tmp, &trimmed).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if let Some(ms) = v["started_at"].as_i64() {
            let _ = stamp_times(&trimmed, ms);
        }
        let name = trimmed.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let v = update_sidecar(&path, |v| {
            v["trim"] = json!({ "from_ms": from, "to_ms": to, "file": name, "path": trimmed.display().to_string(),
                                "bytes": bytes, "at": now_ms() });
        })
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        tracing::info!(id = %id, from_ms = from, to_ms = to, bytes, measured = true, n_considered = 1, verdict = "recording_trimmed",
            "[recordings] kept a trimmed copy beside the original");
        Ok(v)
    })
    .await;
    match out {
        Ok(Ok(v)) => Json(json!({ "ok": true, "id": v["id"], "trim": v["trim"], "path": v["path"] })).into_response(),
        Ok(Err((code, msg))) => err(code, msg),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// ffmpeg arguments that write `[from, to)` ms of `src` to `out`.
///
/// Sound alone is copied, which cuts to within one packet (about 20 ms). A
/// video is encoded again. Copying it kept every frame back to the keyframe
/// before the cut, so footage the owner had trimmed off was still in the file a
/// share link publishes (measured 2026-12-21: asked for 3 s to 6 s, the file
/// held 0 s to 6 s).
///
/// The seek lands on that keyframe and `fps=...:start_time=0` drops what comes
/// before the cut. It also holds the last earlier frame over it: the Mac
/// recorder writes a frame only when the screen changes, so a cut inside a
/// still slide has no frame of its own there.
fn trim_args(src: &Path, out: &Path, ext: &str, video: bool, from: i64, to: i64) -> Vec<String> {
    let secs = |ms: i64| format!("{}.{:03}", ms / 1000, ms % 1000);
    let (from_s, to_s, len_s) = (secs(from), secs(to), secs(to - from));
    let (src, out) = (src.display().to_string(), out.display().to_string());
    let mut a: Vec<&str> = vec!["-hide_banner", "-loglevel", "error", "-y"];
    if video {
        a.extend(["-noaccurate_seek", "-ss", &from_s, "-i", &src, "-to", &len_s, "-map", "0:v:0", "-map", "0:a?"]);
        a.extend(["-vf", "fps=30:start_time=0", "-af", "aresample=async=1:first_pts=0"]);
        if ext == "webm" {
            a.extend(["-c:v", "libvpx", "-deadline", "realtime", "-cpu-used", "8", "-b:v", "4M", "-c:a", "libopus"]);
        } else {
            a.extend(["-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p", "-c:a", "aac"]);
        }
    } else {
        a.extend(["-ss", &from_s, "-to", &to_s, "-i", &src, "-map", "0", "-c", "copy", "-avoid_negative_ts", "make_zero"]);
    }
    if matches!(ext, "mp4" | "m4a" | "mov") {
        a.extend(["-movflags", "+faststart"]);
    }
    a.push(&out);
    a.into_iter().map(String::from).collect()
}

async fn upload(
    State(state): State<AppState>,
    Query(q): Query<UploadQuery>,
    req: Request,
) -> Response {
    let ctype = req
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let meta = match parse_meta(&q, &ctype, now_ms()) {
        Ok(m) => m,
        Err((s, m)) => {
            if q.source.is_some() {
                tracing::warn!(source = q.source.as_deref().unwrap_or(""), reason = %m, measured = true, n_considered = 1,
                    verdict = "screen_recording_upload_failed", "screen recording refused before upload");
            }
            return err(s, m);
        }
    };
    if meta.is_video() {
        return upload_video(state, meta, req).await;
    }
    let body = match axum::body::to_bytes(req.into_body(), MAX_UPLOAD_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return err(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "could not read the audio (limit {} MB): {e}",
                    MAX_UPLOAD_BYTES >> 20
                ),
            )
        }
    };
    if body.is_empty() {
        return err(StatusCode::BAD_REQUEST, "the recording is empty");
    }
    let (dir, source) = match current_dir(&state).await {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if let Err((s, m)) = validate_dir(&dir.display().to_string()) {
        return err(
            s,
            format!("the recordings folder ({source}) is refused: {m}"),
        );
    }
    let id = meta.id.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let ffmpeg = super::file_viewer::find_bin("ffmpeg");
        store_upload(&dir, &meta, &body, ffmpeg.as_deref())
    })
    .await;
    match stored {
        Ok(Ok((sidecar, deduped))) => {
            let triggered = !deduped && registry::trigger(registry::ids::RECORDINGS_TRANSCRIBE);
            if !deduped {
                tracing::info!(
                    "[recordings] stored {} ({} bytes, metadata_embedded={}, transcription_triggered={triggered})",
                    sidecar["file"],
                    sidecar["bytes"],
                    sidecar["metadata_embedded"]
                );
            }
            let mut out = sidecar;
            out["ok"] = json!(true);
            out["deduped"] = json!(deduped);
            out["transcribe_triggered"] = json!(triggered);
            Json(out).into_response()
        }
        Ok(Err(StoreError::Conflict {
            existing_sha256,
            file,
        })) => {
            tracing::warn!("[recordings] upload refused: {id} is already stored as {file} with different bytes");
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": format!("recording {id} is already stored as {file} with different audio; nothing was overwritten"),
                    "kind": "id_conflict",
                    "existing_sha256": existing_sha256,
                    "file": file,
                })),
            )
                .into_response()
        }
        Ok(Err(StoreError::Io(e))) => {
            tracing::warn!("[recordings] could not store {id}: {e}");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not store the recording: {e}"),
            )
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Stream a screen recording to a scratch file in the folder, hashing as it
/// goes, then file it the way an audio upload is filed. Never held in memory:
/// an hour of screen is gigabytes.
async fn upload_video(state: AppState, meta: RecordingMeta, req: Request) -> Response {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;
    let src = meta.source.unwrap_or("unknown");
    let fail = |status: StatusCode, why: String| {
        tracing::warn!(id = %meta.id, source = src, reason = %why, measured = true, n_considered = 1,
            verdict = "screen_recording_upload_failed", "screen recording not saved");
        err(status, why)
    };
    let (dir, dir_source) = match current_dir(&state).await {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if let Err((s, m)) = validate_dir(&dir.display().to_string()) {
        return fail(s, format!("the recordings folder ({dir_source}) is refused: {m}"));
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, format!("could not create {}: {e}", dir.display()));
    }
    let tmp = dir.join(format!(
        ".{}.stream.{}.{}",
        base_name(&meta),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
        meta.ext
    ));
    let mut file = match tokio::fs::File::create(&tmp).await {
        Ok(f) => f,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, format!("could not write {}: {e}", tmp.display())),
    };
    let mut hasher = sha2::Sha256::new();
    let mut len: u64 = 0;
    let mut body = req.into_body().into_data_stream();
    let mut broken: Option<(StatusCode, String)> = None;
    while let Some(chunk) = body.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                broken = Some((StatusCode::BAD_REQUEST, format!("the upload broke off after {len} bytes: {e}")));
                break;
            }
        };
        len += chunk.len() as u64;
        if len > MAX_VIDEO_UPLOAD_BYTES {
            broken = Some((StatusCode::PAYLOAD_TOO_LARGE, format!("the video is over {} GB", MAX_VIDEO_UPLOAD_BYTES >> 30)));
            break;
        }
        hasher.update(&chunk);
        if let Err(e) = file.write_all(&chunk).await {
            broken = Some((StatusCode::INTERNAL_SERVER_ERROR, format!("could not write the video: {e}")));
            break;
        }
    }
    if broken.is_none() {
        if let Err(e) = file.flush().await {
            broken = Some((StatusCode::INTERNAL_SERVER_ERROR, format!("could not write the video: {e}")));
        }
    }
    drop(file);
    if broken.is_none() && len == 0 {
        broken = Some((StatusCode::BAD_REQUEST, "the recording is empty".into()));
    }
    if let Some((s, why)) = broken {
        let _ = std::fs::remove_file(&tmp);
        return fail(s, why);
    }
    let sha = hex::encode(hasher.finalize());
    let id = meta.id.clone();
    let m2 = meta.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let ffmpeg = super::file_viewer::find_bin("ffmpeg");
        let _g = folder_lock();
        if let Some(found) = existing_upload(&dir, &m2, &sha) {
            let _ = std::fs::remove_file(&tmp);
            return found;
        }
        file_upload(&dir, &m2, &tmp, &sha, len, ffmpeg.as_deref(), None)
    })
    .await;
    match stored {
        Ok(Ok((sidecar, deduped))) => {
            let triggered = !deduped && registry::trigger(registry::ids::RECORDINGS_TRANSCRIBE);
            if !deduped {
                tracing::info!(id = %id, source = src, dur_ms = meta.dur_ms, bytes = sidecar["bytes"].as_u64().unwrap_or(0),
                    path = sidecar["path"].as_str().unwrap_or(""), metadata_embedded = sidecar["metadata_embedded"].as_bool().unwrap_or(false),
                    measured = true, n_considered = 1, verdict = "screen_recording_saved", "screen recording saved");
            }
            let mut out = sidecar;
            out["ok"] = json!(true);
            out["deduped"] = json!(deduped);
            out["transcribe_triggered"] = json!(triggered);
            Json(out).into_response()
        }
        Ok(Err(StoreError::Conflict { existing_sha256, file })) => {
            tracing::warn!(id = %id, source = src, reason = "id_conflict", measured = true, n_considered = 1,
                verdict = "screen_recording_upload_failed", "screen recording refused: the id holds a different file");
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": format!("recording {id} is already stored as {file} with a different file; nothing was overwritten"),
                    "kind": "id_conflict",
                    "existing_sha256": existing_sha256,
                    "file": file,
                })),
            )
                .into_response()
        }
        Ok(Err(StoreError::Io(e))) => fail(StatusCode::INTERNAL_SERVER_ERROR, format!("could not store the recording: {e}")),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// What a recorder reports about a screen recording the server cannot see:
/// it started, it stopped, or it failed (a permission macOS or the browser
/// withheld, an upload that broke). One verdict per event, in the server log
/// a sweep already reads: `screen_recording_{started,stopped,saved,failed,interrupted}`.
async fn screen_event(body: axum::body::Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let clip = |k: &str| -> String {
        v[k].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(300).collect()
    };
    let event = clip("event");
    let Some(verdict) = (match event.as_str() {
        "started" => Some("screen_recording_started"),
        "stopped" => Some("screen_recording_stopped"),
        "saved" => Some("screen_recording_saved"),
        "failed" => Some("screen_recording_failed"),
        // The capture paused under a recording that is still running: the
        // window was minimized or hidden (owner, 2026-12-14).
        "interrupted" => Some("screen_recording_interrupted"),
        _ => None,
    }) else {
        return err(StatusCode::BAD_REQUEST, "event must be started, stopped, saved, failed or interrupted");
    };
    let source = clip("source");
    if !SCREEN_SOURCES.contains(&source.as_str()) {
        return err(StatusCode::BAD_REQUEST, format!("source must be one of {}", SCREEN_SOURCES.join(", ")));
    }
    let reason = clip("reason");
    let path = clip("path");
    let id = clip("id");
    let dur_ms = v["dur_ms"].as_i64().unwrap_or(-1);
    let bytes = v["bytes"].as_i64().unwrap_or(-1);
    if event == "failed" {
        tracing::warn!(id = %id, source = %source, reason = %reason, dur_ms, bytes, measured = true, n_considered = 1,
            verdict, "screen recording failed on the device");
    } else {
        tracing::info!(id = %id, source = %source, reason = %reason, dur_ms, bytes, path = %path, measured = true,
            n_considered = 1, verdict, "screen recording event from the device");
    }
    Json(json!({"ok": true, "verdict": verdict})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    /// 2026-09-14T22:51:03Z, which is 18:51:03 in New York (EDT, -240).
    const T0: i64 = 1_789_426_263_000;

    fn meta(id: &str) -> RecordingMeta {
        RecordingMeta {
            id: id.into(),
            started_at_ms: T0,
            ended_at_ms: T0 + 12_000,
            dur_ms: 12_000,
            tz_offset_min: -240,
            mime: "audio/webm".into(),
            ext: "webm",
            location: None,
            device: "test".into(),
            recovered: false,
            source: None,
        }
    }

    fn mtime_ms(p: &Path) -> i64 {
        std::fs::metadata(p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    /// Parsed by the same extractor the handler uses.
    fn q(pairs: &[(&str, &str)]) -> UploadQuery {
        let s = pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let uri: axum::http::Uri = format!("/upload?{s}").parse().unwrap();
        Query::<UploadQuery>::try_from_uri(&uri).unwrap().0
    }

    #[test]
    fn an_upload_is_named_by_its_local_start_time_and_the_file_carries_that_time() {
        let dir = tempfile::tempdir().unwrap();
        let (sc, deduped) =
            store_upload(dir.path(), &meta("rTest01"), b"not really audio", None).unwrap();
        assert!(!deduped);
        assert_eq!(sc["file"], "2026-09-14_18-51-03_rTest01.webm");
        assert_eq!(sc["recorded_at_local"], "2026-09-14T18:51:03-04:00");
        assert_eq!(sc["recorded_at_utc"], "2026-09-14T22:51:03.000Z");
        assert_eq!(
            sc["upload_sha256"],
            hex::encode(sha2::Sha256::digest(b"not really audio"))
        );
        assert_eq!(sc["transcript"]["status"], "pending");
        assert_eq!(
            sc["metadata_embedded"], false,
            "no ffmpeg was passed, so nothing was embedded: {sc}"
        );
        let audio = dir.path().join("2026-09-14_18-51-03_rTest01.webm");
        assert_eq!(
            mtime_ms(&audio),
            T0,
            "the audio file's modified time is the recording start"
        );
        assert_eq!(std::fs::read(&audio).unwrap(), b"not really audio");
        let on_disk = read_json(&dir.path().join("2026-09-14_18-51-03_rTest01.json")).unwrap();
        assert_eq!(on_disk["id"], "rTest01");
    }

    #[test]
    fn the_same_recording_uploaded_twice_is_stored_once() {
        let dir = tempfile::tempdir().unwrap();
        store_upload(dir.path(), &meta("rTwice1"), b"abc", None).unwrap();
        let (_, deduped) = store_upload(dir.path(), &meta("rTwice1"), b"abc", None).unwrap();
        assert!(deduped);
        let audio: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".webm"))
            .collect();
        assert_eq!(audio.len(), 1);
    }

    #[test]
    fn different_audio_under_an_existing_id_is_refused_and_the_original_survives() {
        let dir = tempfile::tempdir().unwrap();
        store_upload(dir.path(), &meta("rClash1"), b"first", None).unwrap();
        match store_upload(dir.path(), &meta("rClash1"), b"second", None) {
            Err(StoreError::Conflict {
                existing_sha256, ..
            }) => {
                assert_eq!(existing_sha256, hex::encode(sha2::Sha256::digest(b"first")))
            }
            other => panic!("expected a conflict, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(dir.path().join("2026-09-14_18-51-03_rClash1.webm")).unwrap(),
            b"first"
        );
    }

    #[test]
    fn upload_parameters_are_validated_and_location_is_optional() {
        let now = T0;
        let ok = parse_meta(
            &q(&[
                ("id", "rParse1"),
                ("started_at", "1789426263000"),
                ("dur_ms", "5000"),
                ("tz_offset_min", "-240"),
                ("lat", "40.7128"),
                ("lon", "-74.006"),
                ("accuracy_m", "12"),
            ]),
            "audio/mp4",
            now,
        )
        .unwrap();
        assert_eq!(
            (ok.ext, ok.ended_at_ms, ok.tz_offset_min),
            ("m4a", T0 + 5000, -240)
        );
        assert_eq!(
            ok.location,
            Some(Location {
                lat: 40.7128,
                lon: -74.006,
                accuracy_m: Some(12.0)
            })
        );
        let no_loc = parse_meta(
            &q(&[
                ("id", "rParse2"),
                ("started_at", "1789426263000"),
                ("lat", "40"),
            ]),
            "audio/webm;codecs=opus",
            now,
        )
        .unwrap();
        assert_eq!(
            (no_loc.ext, no_loc.location),
            ("webm", None),
            "a latitude without a longitude is no location"
        );
        let code = |pairs: &[(&str, &str)], ct: &str| parse_meta(&q(pairs), ct, now).unwrap_err().0;
        assert_eq!(
            code(
                &[("id", "../x"), ("started_at", "1789426263000")],
                "audio/mp4"
            ),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            code(&[("id", "rParse3")], "audio/mp4"),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            code(
                &[("id", "rParse4"), ("started_at", "1789426263000")],
                "text/plain"
            ),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(
            code(&[("id", "rParse5"), ("started_at", "12")], "audio/mp4"),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn the_remux_embeds_the_utc_creation_time_local_date_and_iso6709_location() {
        let mut m = meta("rArgs01");
        m.ext = "m4a";
        let args = metadata_args(&m, Path::new("/in.m4a"), Path::new("/out.m4a"));
        let joined = args.join(" ");
        assert!(
            args.contains(&"creation_time=2026-09-14T22:51:03.000Z".to_string()),
            "{joined}"
        );
        assert!(args.contains(&"date=2026-09-14".to_string()), "{joined}");
        assert!(joined.contains("-c copy"), "never re-encode: {joined}");
        assert!(
            !joined.contains("location="),
            "no location was recorded: {joined}"
        );
        m.location = Some(Location {
            lat: 40.7128,
            lon: -74.006,
            accuracy_m: None,
        });
        let args = metadata_args(&m, Path::new("/in.m4a"), Path::new("/out.m4a"));
        assert!(
            args.contains(&"location=+40.7128-074.0060/".to_string()),
            "{}",
            args.join(" ")
        );
        assert_eq!(iso6709(-5.1, 7.25), "-05.1000+007.2500/");
    }

    /// The real tool, when this machine has it: ffprobe must read the
    /// recording's datetime back out of the stored file.
    #[test]
    fn with_ffmpeg_present_the_stored_file_reports_the_recording_time() {
        let (Some(ff), Some(fp)) = (
            super::super::file_viewer::find_bin("ffmpeg"),
            super::super::file_viewer::find_bin("ffprobe"),
        ) else {
            eprintln!("SKIPPED: ffmpeg/ffprobe not installed, embedding was not exercised");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.webm");
        let made = std::process::Command::new(&ff)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:a",
                "libopus",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(made.success());
        let store = dir.path().join("store");
        let mut m = meta("rProbe1");
        m.location = Some(Location {
            lat: 40.7128,
            lon: -74.006,
            accuracy_m: None,
        });
        let (sc, _) = store_upload(&store, &m, &std::fs::read(&src).unwrap(), Some(&ff)).unwrap();
        assert_eq!(sc["metadata_embedded"], true, "{sc}");
        let audio = store.join(sc["file"].as_str().unwrap());
        let out = std::process::Command::new(fp)
            .args(["-v", "error", "-show_entries", "format_tags", "-of", "json"])
            .arg(&audio)
            .output()
            .unwrap();
        let tags: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            tags["format"]["tags"]["creation_time"], "2026-09-14T22:51:03.000000Z",
            "{tags}"
        );
        assert_eq!(
            tags["format"]["tags"]["LOCATION"], "+40.7128-074.0060/",
            "{tags}"
        );
        assert_eq!(mtime_ms(&audio), T0);
    }

    #[test]
    fn a_transcript_carries_the_recording_datetime_and_segment_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = meta("rText01");
        m.location = Some(Location {
            lat: 40.7128,
            lon: -74.006,
            accuracy_m: None,
        });
        let (sc, _) = store_upload(dir.path(), &m, b"x", None).unwrap();
        let whisper = json!({"result": {"language": "en"}, "transcription": [
            {"offsets": {"from": 0, "to": 4000}, "text": " Pick up the van keys."},
            {"offsets": {"from": 4000, "to": 5000}, "text": "  "},
            {"offsets": {"from": 65000, "to": 70000}, "text": " Then call the landlord."},
        ]});
        let segs = parse_whisper_json(&whisper);
        assert_eq!(segs.len(), 2, "blank segments are dropped");
        let md = render_transcript(&sc, &segs, "whisper.cpp", "ggml-base.en", "2026-09-14T19:00:00-04:00");
        assert!(md.starts_with("---\nrecorded_at: 2026-09-14T18:51:03-04:00\nduration: 12s\nlocation: 40.71280, -74.00600\n"), "{md}");
        assert!(
            md.contains("\n[00:00] Pick up the van keys.\n[01:05] Then call the landlord.\n"),
            "{md}"
        );
        assert_eq!(
            strip_front_matter(&md),
            "[00:00] Pick up the van keys.\n[01:05] Then call the landlord.\n"
        );
    }

    #[test]
    fn work_that_cannot_run_is_marked_unavailable_with_the_reason_and_retried_later() {
        let dir = tempfile::tempdir().unwrap();
        store_upload(dir.path(), &meta("rWait01"), b"x", None).unwrap();
        let owed = read_sidecars(dir.path());
        mark_unavailable(&owed, "no local model at /nowhere/ggml-base.en.bin");
        let (_, v) = find_sidecar(dir.path(), "rWait01").unwrap();
        assert_eq!(v["transcript"]["status"], "unavailable");
        assert_eq!(
            v["transcript"]["error"],
            "no local model at /nowhere/ggml-base.en.bin"
        );
        assert_eq!(v["started_at"], T0, "the rest of the sidecar is untouched");
        let now = now_ms();
        assert!(
            needs_transcription(&v["transcript"], now),
            "picked up again once a model exists"
        );
        assert!(!needs_transcription(&json!({"status": "done"}), now));
        assert!(!needs_transcription(
            &json!({"status": "failed", "attempts": 3}),
            now
        ));
        assert!(needs_transcription(
            &json!({"status": "failed", "attempts": 1}),
            now
        ));
        assert!(!needs_transcription(
            &json!({"status": "running", "running_since": now}),
            now
        ));
        assert!(needs_transcription(
            &json!({"status": "running", "running_since": now - RUNNING_STALE_MS - 1}),
            now
        ));
    }

    #[test]
    fn the_folder_setting_refuses_secret_and_executable_locations() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(validate_dir("~/.ssh").unwrap_err().0, StatusCode::FORBIDDEN);
        assert_eq!(
            validate_dir("~/Library/LaunchAgents").unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            validate_dir("relative/dir").unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(validate_dir("").unwrap_err().0, StatusCode::BAD_REQUEST);
        assert_eq!(
            validate_dir("~/Recordings").unwrap(),
            PathBuf::from(home).join("Recordings")
        );
    }

    fn app() -> (Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("recordings-test.db")).unwrap();
        let state = AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        (
            Router::new()
                .nest("/api/recordings", routes())
                .with_state(state),
            dir,
        )
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        ctype: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", ctype)
            .body(Body::from(body))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A screen recording streams into the chosen folder as a video, keeps its
    /// source, is deduped on retry, and its events are checked.
    #[tokio::test]
    async fn a_screen_recording_lands_in_the_folder_as_video_with_its_source() {
        if env_dir().is_some() {
            eprintln!("SKIPPED: {ENV_DIR} is set in this environment and would win over the test folder");
            return;
        }
        let (app, tmp) = app();
        let folder = tmp.path().join("Recordings");
        let body = json!({"dir": folder.display().to_string()}).to_string().into_bytes();
        let (st, _) = call(&app, "POST", "/api/recordings/config", "application/json", body).await;
        assert_eq!(st, StatusCode::OK);
        let video = b"not really an mp4, ffmpeg refuses it and the bytes are kept".repeat(500);
        let uri = format!("/api/recordings/upload?id=screen-test-1&started_at={T0}&dur_ms=10000&tz_offset_min=-240&source=mac-window");
        let (st, v) = call(&app, "POST", &uri, "video/mp4", video.clone()).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["media"], "video");
        assert_eq!(v["source"], "mac-window");
        assert_eq!(v["deduped"], false);
        let file = v["file"].as_str().unwrap();
        assert!(file.ends_with("_screen-test-1.mp4"), "{file}");
        assert_eq!(std::fs::read(folder.join(file)).unwrap(), video, "the bytes as uploaded");
        assert!(
            !std::fs::read_dir(&folder).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".stream.")),
            "no scratch file is left behind"
        );
        let (st, again) = call(&app, "POST", &uri, "video/mp4", video.clone()).await;
        assert_eq!(st, StatusCode::OK, "{again}");
        assert_eq!(again["deduped"], true);
        let (st, other) = call(&app, "POST", &uri, "video/mp4", b"different".to_vec()).await;
        assert_eq!(st, StatusCode::CONFLICT, "{other}");
        let (st, _) = call(&app, "POST", &uri.replace("mac-window", "webcam"), "video/mp4", video.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "an unknown source is refused");
        let (st, list) = call(&app, "GET", "/api/recordings", "", vec![]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(list["recordings"][0]["media"], "video");
        let (st, e) = call(&app, "POST", "/api/recordings/screen/events", "application/json",
            br#"{"event":"failed","source":"browser","reason":"permission denied"}"#.to_vec()).await;
        assert_eq!(st, StatusCode::OK, "{e}");
        assert_eq!(e["verdict"], "screen_recording_failed");
        // A capture that paused under a running recording is its own verdict.
        let (st, e) = call(&app, "POST", "/api/recordings/screen/events", "application/json",
            br#"{"event":"interrupted","source":"browser","reason":"video_muted hidden=1"}"#.to_vec()).await;
        assert_eq!(st, StatusCode::OK, "{e}");
        assert_eq!(e["verdict"], "screen_recording_interrupted");
        let (st, _) = call(&app, "POST", "/api/recordings/screen/events", "application/json",
            br#"{"event":"exploded","source":"browser"}"#.to_vec()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    /// Trim keeps a copy of the chosen part beside the original, which is never
    /// touched, and restore removes the copy. Uses the real ffmpeg when present.
    #[tokio::test]
    async fn a_trim_keeps_the_original_and_restore_removes_the_copy() {
        if env_dir().is_some() {
            eprintln!("SKIPPED: {ENV_DIR} is set in this environment and would win over the test folder");
            return;
        }
        let Some(ff) = super::super::file_viewer::find_bin("ffmpeg") else {
            eprintln!("SKIPPED: ffmpeg not installed, trim was not exercised");
            return;
        };
        let (app, tmp) = app();
        let folder = tmp.path().join("Recordings");
        let body = json!({"dir": folder.display().to_string()}).to_string().into_bytes();
        let (st, _) = call(&app, "POST", "/api/recordings/config", "application/json", body).await;
        assert_eq!(st, StatusCode::OK);
        let src = tmp.path().join("src.mp4");
        let made = std::process::Command::new(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=4:size=64x48:rate=10",
                   "-g", "5", "-pix_fmt", "yuv420p"])
            .arg(&src)
            .status()
            .unwrap();
        assert!(made.success());
        let video = std::fs::read(&src).unwrap();
        let uri = format!("/api/recordings/upload?id=trim-test-1&started_at={T0}&dur_ms=4000&tz_offset_min=0&source=mac-display");
        let (st, v) = call(&app, "POST", &uri, "video/mp4", video).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let original = folder.join(v["file"].as_str().unwrap());
        let before = std::fs::read(&original).unwrap();
        let (st, bad) = call(&app, "POST", "/api/recordings/trim-test-1/trim", "application/json", br#"{"from_ms":2000,"to_ms":1000}"#.to_vec()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}");
        let (st, t) = call(&app, "POST", "/api/recordings/trim-test-1/trim", "application/json", br#"{"from_ms":1000,"to_ms":3000}"#.to_vec()).await;
        assert_eq!(st, StatusCode::OK, "{t}");
        let copy = std::path::PathBuf::from(t["trim"]["path"].as_str().unwrap());
        assert!(copy.file_name().unwrap().to_string_lossy().ends_with("_trim-test-1.trim.mp4"), "{t}");
        assert!(copy.exists() && std::fs::metadata(&copy).unwrap().len() > 0);
        assert!(std::fs::metadata(&copy).unwrap().len() < before.len() as u64, "the copy holds less than the whole recording");
        assert_eq!(std::fs::read(&original).unwrap(), before, "the original is untouched");
        let (_, one) = call(&app, "GET", "/api/recordings/trim-test-1", "", vec![]).await;
        assert_eq!((one["trim"]["from_ms"].as_i64(), one["trim"]["to_ms"].as_i64()), (Some(1000), Some(3000)), "{one}");
        let (st, r) = call(&app, "POST", "/api/recordings/trim-test-1/trim", "application/json", br#"{"restore":true}"#.to_vec()).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert!(!copy.exists() && r["trim"].is_null(), "{r}");
        assert_eq!(std::fs::read(&original).unwrap(), before);
    }

    /// What was cut off is not in the file: red until 3 s, green until 6 s, then
    /// blue, with one keyframe at 0. Trimming 4 s to 5.5 s must leave only green,
    /// from every frame stored (the edit list ignored), whether the screen moved
    /// or stood still (frames only where the colour changes).
    #[test]
    fn a_trimmed_video_holds_nothing_from_outside_the_cut() {
        let Some(ff) = super::super::file_viewer::find_bin("ffmpeg") else {
            eprintln!("SKIPPED: ffmpeg not installed, trim was not exercised");
            return;
        };
        let run = |args: &[&str]| {
            let o = std::process::Command::new(&ff).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).output().unwrap();
            assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
            o.stdout
        };
        let tmp = tempfile::tempdir().unwrap();
        let at = |n: &str| tmp.path().join(n).display().to_string();
        let (moving, still, out) = (at("moving.mp4"), at("still.mp4"), at("out.mp4"));
        run(&["-f", "lavfi", "-i", "color=red:s=64x48:r=30:d=3[a];color=lime:s=64x48:r=30:d=3[b];color=blue:s=64x48:r=30:d=3[c];[a][b][c]concat=n=3",
              "-g", "600", "-keyint_min", "600", "-sc_threshold", "0", "-pix_fmt", "yuv420p", &moving]);
        run(&["-i", &moving, "-vf", "select='eq(n,0)+eq(n,90)+eq(n,180)+eq(n,269)'", "-fps_mode", "vfr", "-g", "600", &still]);
        for src in [&moving, &still] {
            let args = trim_args(Path::new(src), Path::new(&out), "mp4", true, 4000, 5500);
            run_bounded(&ff, &args, Duration::from_secs(60)).unwrap();
            let rgb = run(&["-ignore_editlist", "1", "-i", &out, "-vf", "scale=1:1,format=rgb24", "-f", "rawvideo", "-"]);
            let frames: Vec<&[u8]> = rgb.chunks(3).collect();
            assert!((40..=50).contains(&frames.len()), "1.5 s at 30 fps, got {} frames from {src}", frames.len());
            let outside = frames.iter().filter(|p| p[1] < 150 || p[0] > 100 || p[2] > 100).count();
            assert_eq!(outside, 0, "{outside} of {} frames of {src} are from outside the cut", frames.len());
        }
    }

    #[test]
    fn a_screen_recording_remux_keeps_the_video_stream() {
        let mut m = meta("screen-1");
        m.ext = "mp4";
        m.mime = "video/mp4".into();
        m.source = Some("mac-display");
        let args = metadata_args(&m, Path::new("/in.mp4"), Path::new("/out.mp4"));
        let i = args.iter().position(|a| a == "-map").unwrap();
        assert_eq!(args[i + 1], "0", "{args:?}");
        assert!(args.iter().any(|a| a.starts_with("title=Screen recording")), "{args:?}");
        assert!(args.iter().any(|a| a.contains("+faststart")), "{args:?}");
        let audio = metadata_args(&meta("audio-1"), Path::new("/in.m4a"), Path::new("/out.m4a"));
        let i = audio.iter().position(|a| a == "-map").unwrap();
        assert_eq!(audio[i + 1], "0:a");
    }

    /// The shipped routes end to end: choose a folder, upload twice, list, read one.
    #[tokio::test]
    async fn a_device_upload_lands_in_the_chosen_folder_once_and_is_listed() {
        if env_dir().is_some() {
            eprintln!(
                "SKIPPED: {ENV_DIR} is set in this environment and would win over the test folder"
            );
            return;
        }
        let (app, tmp) = app();
        let folder = tmp.path().join("Recordings");
        let body = json!({"dir": folder.display().to_string()})
            .to_string()
            .into_bytes();
        let (st, cfg) = call(
            &app,
            "POST",
            "/api/recordings/config",
            "application/json",
            body,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{cfg}");
        assert_eq!(cfg["dir_source"], "pref");
        assert!(folder.is_dir(), "saving the setting creates the folder");
        let (st, bad) = call(
            &app,
            "POST",
            "/api/recordings/config",
            "application/json",
            br#"{"dir":"~/.ssh"}"#.to_vec(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{bad}");

        let uri = "/api/recordings/upload?id=rRoute1&started_at=1789426263000&dur_ms=3000&tz_offset_min=-240";
        let (st, up) = call(&app, "POST", uri, "audio/mp4", b"fake m4a bytes".to_vec()).await;
        assert_eq!(st, StatusCode::OK, "{up}");
        assert_eq!(
            (up["deduped"].as_bool(), up["file"].as_str()),
            (Some(false), Some("2026-09-14_18-51-03_rRoute1.m4a"))
        );
        assert!(folder.join("2026-09-14_18-51-03_rRoute1.m4a").is_file());
        let (st, again) = call(&app, "POST", uri, "audio/mp4", b"fake m4a bytes".to_vec()).await;
        assert_eq!(
            (st, again["deduped"].as_bool()),
            (StatusCode::OK, Some(true)),
            "{again}"
        );
        let (st, clash) = call(&app, "POST", uri, "audio/mp4", b"other bytes".to_vec()).await;
        assert_eq!(
            (st, clash["kind"].as_str()),
            (StatusCode::CONFLICT, Some("id_conflict")),
            "{clash}"
        );

        let (st, listed) = call(&app, "GET", "/api/recordings", "application/json", vec![]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(listed["n"], 1, "{listed}");
        assert_eq!(listed["recordings"][0]["id"], "rRoute1");
        let (st, one) = call(
            &app,
            "GET",
            "/api/recordings/rRoute1",
            "application/json",
            vec![],
        )
        .await;
        assert_eq!(
            (st, one["recorded_at_local"].as_str()),
            (StatusCode::OK, Some("2026-09-14T18:51:03-04:00")),
            "{one}"
        );
        let (st, _) = call(
            &app,
            "GET",
            "/api/recordings/rMissing",
            "application/json",
            vec![],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    /// One second of 16 kHz mono silence as a WAV file.
    fn wav() -> Vec<u8> {
        let n: u32 = 16_000 * 2;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + n).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&16_000u32.to_le_bytes());
        b.extend_from_slice(&32_000u32.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&n.to_le_bytes());
        b.resize(b.len() + n as usize, 0);
        b
    }

    /// The sandbox case (2026-10-25): no whisper-cli, Dictate on Gemini. A
    /// recording under Gemini only (and under Automatic with no local engine)
    /// is transcribed by Gemini with Dictate's key, and Local only names the
    /// setting instead of a brew command.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recording_uses_the_shared_setting_and_dictates_gemini_key() {
        let _guard = super::super::dictation::tests::ENGINE_LOCK.lock().await;
        let (base, seen) = super::super::dictation::tests::fake_upstream(
            StatusCode::OK,
            r#"{"candidates":[{"content":{"parts":[{"text":"Pick up the van keys."}]}}]}"#,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut m = meta("rGem01");
        m.mime = "audio/wav".into();
        m.ext = "wav";
        store_upload(dir.path(), &m, &wav(), None).unwrap();
        let d = dir.path().to_path_buf();
        let gemini = Plan { pref: super::super::transcription::Pref::Gemini, cloud: vec![cloud(super::super::stt::Provider::Gemini, &base)], vocab: String::new() };
        let done = tokio::task::spawn_blocking(move || transcribe_pending_in(&d, TICK_BUDGET, &gemini)).await.unwrap();
        assert_eq!(done, 1);
        let (_, v) = find_sidecar(dir.path(), "rGem01").unwrap();
        assert_eq!(v["transcript"]["status"], "done", "{v}");
        assert_eq!(v["transcript"]["engine"], "gemini");
        let md = std::fs::read_to_string(dir.path().join(v["transcript"]["md"].as_str().unwrap())).unwrap();
        assert!(md.contains("engine: gemini\n") && md.contains("[00:00] Pick up the van keys.\n"), "{md}");
        {
            let req = seen.lock().unwrap();
            assert_eq!(req.len(), 1);
            assert!(req[0].headers.iter().any(|(k, v)| k == "x-goog-api-key" && v == "test-key"), "Dictate's key is the one used");
            assert!(!req[0].path_and_query.contains("test-key"), "the key is never in the URL");
            assert!(String::from_utf8_lossy(&req[0].body).contains("inline_data"), "the audio is sent inline");
        }

        // Local only, on a host whose local engine is missing: the reason names the setting.
        store_upload(dir.path(), &meta("rLoc01"), b"x", None).unwrap();
        let local = Plan { pref: super::super::transcription::Pref::Local, cloud: vec![], vocab: String::new() };
        if local_status().is_err() {
            let d = dir.path().to_path_buf();
            tokio::task::spawn_blocking(move || transcribe_pending_in(&d, TICK_BUDGET, &local)).await.unwrap();
            let (_, v) = find_sidecar(dir.path(), "rLoc01").unwrap();
            assert_eq!(v["transcript"]["status"], "unavailable");
            let why = v["transcript"]["error"].as_str().unwrap();
            assert!(why.contains(super::super::transcription::SETTING) && why.contains("Local model"), "{why}");
            assert_eq!(why.contains("brew "), cfg!(target_os = "macos"), "{why}");
        } else {
            eprintln!("SKIPPED the Local only half: this host has whisper.cpp");
        }
    }

    fn cloud(p: super::super::stt::Provider, base: &str) -> super::super::stt::Cloud {
        let model = match p {
            super::super::stt::Provider::Gemini => "gemini-2.5-flash",
            super::super::stt::Provider::ElevenLabs => "scribe_v1",
            _ => "gpt-4o-transcribe",
        };
        super::super::stt::Cloud { provider: p, model: model.into(), key: "test-key".into(), base: base.into() }
    }

    /// A recording (a voice note included) set to OpenAI, on an account out of
    /// credits: ElevenLabs transcribes it, and the transcript says so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recording_falls_back_from_an_empty_account_and_says_why() {
        let _g = super::super::stt::tests::LAST_LOCK.lock().await;
        use super::super::stt::{tests::stub, Provider};
        let (oa, oa_seen) = stub(StatusCode::TOO_MANY_REQUESTS,
            r#"{"error": {"message": "You exceeded your current quota", "code": "insufficient_quota"}}"#).await;
        let (el, el_seen) = stub(StatusCode::OK, r#"{"text": "Call the dentist at four."}"#).await;
        let dir = tempfile::tempdir().unwrap();
        let mut m = meta("rFb01");
        m.mime = "audio/wav".into();
        m.ext = "wav";
        store_upload(dir.path(), &m, &wav(), None).unwrap();
        let d = dir.path().to_path_buf();
        // OpenAI is chosen; a local engine must not take the recording first.
        let plan = Plan { pref: super::super::transcription::Pref::Gemini,
            cloud: vec![cloud(Provider::OpenAI, &oa), cloud(Provider::ElevenLabs, &el)], vocab: String::new() };
        let done = tokio::task::spawn_blocking(move || transcribe_pending_in(&d, TICK_BUDGET, &plan)).await.unwrap();
        super::super::stt::note(Provider::OpenAI, None);
        assert_eq!(done, 1);
        let (_, v) = find_sidecar(dir.path(), "rFb01").unwrap();
        let t = &v["transcript"];
        assert_eq!((t["status"].as_str(), t["engine"].as_str(), t["model"].as_str()), (Some("done"), Some("elevenlabs"), Some("scribe_v1")), "{v}");
        assert_eq!(t["fallback"][0]["engine"], "openai", "{v}");
        assert_eq!(t["note"], "ElevenLabs transcribed this because the OpenAI account is out of credits.", "{v}");
        assert_eq!((oa_seen.lock().unwrap().len(), el_seen.lock().unwrap().len()), (1, 1));
        let md = std::fs::read_to_string(dir.path().join(t["md"].as_str().unwrap())).unwrap();
        assert!(md.contains("Call the dentist at four."), "{md}");
    }

    #[test]
    fn a_crashed_transcription_is_retried_without_spending_an_attempt_and_crashes_are_bounded() {
        assert_eq!(next_attempt(&json!({"status": "pending", "attempts": 0})), (1, 0, false));
        assert_eq!(next_attempt(&json!({"status": "failed", "attempts": 1})), (2, 0, false));
        // Died mid-run at attempt 1: the retry is still attempt 1, and one crash is counted.
        assert_eq!(next_attempt(&json!({"status": "running", "attempts": 1, "running_since": 0})), (1, 1, true));
        assert_eq!(next_attempt(&json!({"status": "running", "attempts": 1, "crashes": 2})), (1, 3, true));
    }
}
