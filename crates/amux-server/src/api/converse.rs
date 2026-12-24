//! Converse: hands-free voice conversations with a worker (the worker view's
//! Converse tab).
//!
//! THE WORKER ANSWERS. The browser turns speech into text, sends each finished
//! utterance through the ordinary `POST /api/sessions/{name}/send` path and
//! reads the reply from `GET /api/sessions/{name}/last-message`, the same two
//! routes the composer and read-aloud use. Nothing here talks to a model; this
//! module only keeps the LOG of those conversations so any of them can be
//! replayed, and expires it.
//!
//! THE FOLDER IS THE STORE, like `recordings.rs`. One conversation is up to two
//! files under `<AMUX_HOME>/converse/<worker>/`:
//!
//! - `<id>.json`: title, engine, start/end, duration and every transcript turn
//!   (`role`, `text`, `t_ms` offset from the start).
//! - `<id>.<ext>`: the session audio the browser recorded with MediaRecorder,
//!   when it could. Optional; replay falls back to speaking the transcript.
//!
//! EXPIRY is computed, never stored: `started_at + AMUX_CONVERSE_RETENTION_DAYS`
//! (default 30), read on every request, so changing the setting re-dates every
//! conversation at once. An expired conversation stops being listed the moment
//! it expires and the `converse-retention` job deletes its files on its next
//! tick, logging one `verdict=` line per sweep.
//!
//! ENGINES. `openai` (default when `OPENAI_API_KEY` is set) is GPT-Live over
//! browser WebRTC (`converse_live.rs`), or OpenAI's Realtime API when the model
//! setting names a Realtime model, the caller is the iOS app, or OpenAI refuses
//! the Live session. What follows describes Realtime. This server mints a short-lived client
//! secret per conversation (`POST /api/converse/{worker}/realtime-session`)
//! carrying instructions built from the worker's own records (no model call)
//! and the worker's tools (`converse_tools.rs`): `ask_worker` (the worker's
//! chat companion, `<worker>@chat`, which answers beside it), `tell_worker`
//! (the worker's own terminal, only when the owner says so) and amux's own MCP
//! tool set as `amux_*`, each run AS THE WORKER through
//! `POST /api/converse/{worker}/tool`. The API key never reaches the page or
//! the log. The same mint serves the native iOS app over WebSocket
//! (`{"transport":"websocket"}` returns `ws_url`), which keeps a conversation
//! going with the phone locked. `browser` (Web Speech in, speechSynthesis out,
//! replies from the chat companion) is the free fallback.

use super::AppState;
use axum::body::Bytes;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const RETENTION_KEY: &str = "AMUX_CONVERSE_RETENTION_DAYS";
pub const OPENAI_KEY: &str = "OPENAI_API_KEY";
pub const MODEL_KEY: &str = "AMUX_CONVERSE_REALTIME_MODEL";
pub const VOICE_KEY: &str = "AMUX_CONVERSE_REALTIME_VOICE";
pub const TRANSCRIBE_KEY: &str = "AMUX_CONVERSE_TRANSCRIBE_MODEL";
/// Overrides the OpenAI API base (tests point it at a local stub).
pub const BASE_KEY: &str = "AMUX_CONVERSE_OPENAI_BASE";
pub(crate) const DEFAULT_MODEL: &str = "gpt-live-1.2";
/// Used where Live is not: the iOS app's own WebSocket call, and a refused Live session.
pub(crate) const REALTIME_MODEL: &str = "gpt-realtime-2.1";
const DEFAULT_VOICE: &str = "marin";
pub(crate) const DEFAULT_TRANSCRIBE: &str = "gpt-4o-mini-transcribe";
pub(crate) const OPENAI_BASE: &str = "https://api.openai.com/v1";
/// A client secret only has to live long enough to open the WebRTC call.
const SECRET_TTL_SECS: u64 = 120;
pub(crate) const CONTEXT_MAX_CHARS: usize = 7000;
/// How much of the transcript so far a resumed session carries.
pub(crate) const RESUME_MAX_CHARS: usize = 4000;
const DEFAULT_RETENTION_DAYS: u32 = 30;
const DAY_MS: i64 = 86_400_000;
/// A long conversation at opus bitrates is a few MB per 10 minutes; 200 MB is
/// hours of audio and still bounded.
const MAX_AUDIO_BYTES: usize = 200 * 1024 * 1024;
const MAX_TURNS: usize = 5_000;
const MAX_TURN_CHARS: usize = 40_000;
/// The conversation's LOG (what happened, apart from what was said).
const MAX_EVENTS: usize = 5_000;
const MAX_EVENT_TEXT: usize = 4_000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/converse/config", get(config))
        .route("/api/converse/tools", get(super::converse_tools::manifest_route))
        .route("/api/converse/sweep", post(sweep_now))
        .route("/api/converse/realtime-models", get(super::converse_models::models_route))
        .route("/api/converse/realtime-test", post(super::converse_models::test_route))
        .route("/api/converse/{worker}/realtime-session", post(realtime_session_route))
        .route("/api/converse/{worker}/tool", post(super::converse_tools::tool_route))
        .route("/api/converse/{worker}/context", get(context_route))
        .route("/api/converse/{worker}/settings", get(settings_get).put(settings_put))
        .route("/api/converse/search", get(search))
        .route("/api/converse/conversations", get(list_all))
        .route(
            "/api/converse/{worker}/conversations",
            get(list).post(upsert),
        )
        .route(
            "/api/converse/{worker}/conversations/{id}",
            get(get_one).delete(delete_one),
        )
        .route(
            "/api/converse/{worker}/conversations/{id}/audio",
            get(get_audio)
                .put(put_audio)
                // Refused at the extractor, before the body is buffered: with
                // the limit off, any caller could hold gigabytes in memory.
                .layer(axum::extract::DefaultBodyLimit::max(MAX_AUDIO_BYTES)),
        )
}

// ---- paths and validation ---------------------------------------------------

pub(crate) fn store_root(home: &Path) -> PathBuf {
    home.join("converse")
}

pub(crate) fn valid_worker(w: &str) -> bool {
    !w.is_empty()
        && w.len() <= 128
        && !w.contains("..")
        && w.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && w
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
}

pub(crate) fn valid_id(id: &str) -> bool {
    (6..=64).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub(crate) fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({"error": msg.into()}))).into_response()
}

/// Retention in days, read live: server.env first, then the process env.
pub(crate) fn retention_days(home: &Path) -> (u32, &'static str) {
    match super::settings::effective_env(home, RETENTION_KEY)
        .and_then(|v| v.trim().parse::<u32>().ok())
    {
        Some(d) if d > 0 => (d.min(3650), "env"),
        _ => (DEFAULT_RETENTION_DAYS, "default"),
    }
}

fn expires_at(started_at: i64, days: u32) -> i64 {
    started_at.saturating_add(i64::from(days) * DAY_MS)
}

/// Whole days left, rounded up, so a conversation is "Expires in 1 day" until
/// the moment it is gone, and never "in 0 days" while still listed.
fn expires_in_days(expires: i64, now: i64) -> i64 {
    let left = expires - now;
    if left <= 0 {
        0
    } else {
        (left + DAY_MS - 1) / DAY_MS
    }
}

fn ext_for_mime(mime: &str) -> &'static str {
    let m = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match m.as_str() {
        "audio/webm" | "video/webm" => "webm",
        "audio/ogg" | "application/ogg" => "ogg",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "audio/aac" | "video/mp4" => "m4a",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/mpeg" => "mp3",
        _ => "bin",
    }
}

/// The one Content-Type a stored recording is served as, chosen from its file
/// extension, never from what an uploader sent: a stored `text/html` replayed
/// on the dashboard origin ran as a page there. None for anything not audio.
fn audio_mime_for_file(file: &str) -> Option<&'static str> {
    match file.rsplit_once('.').map(|(_, e)| e)? {
        "webm" => Some("audio/webm"),
        "ogg" => Some("audio/ogg"),
        "m4a" => Some("audio/mp4"),
        "wav" => Some("audio/wav"),
        "mp3" => Some("audio/mpeg"),
        _ => None,
    }
}

fn read_record(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.is_object().then_some(v)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Add the computed fields every reader needs (expiry, audio URL).
fn decorate(mut v: Value, worker: &str, days: u32, now: i64) -> Value {
    let started = v["started_at"].as_i64().unwrap_or(0);
    let exp = expires_at(started, days);
    v["expires_at"] = json!(exp);
    v["expires_in_days"] = json!(expires_in_days(exp, now));
    v["retention_days"] = json!(days);
    if v["audio"].is_object() {
        let id = v["id"].as_str().unwrap_or("").to_string();
        v["audio"]["url"] = json!(format!(
            "/api/converse/{}/conversations/{}/audio",
            urlencode(worker),
            id
        ));
    }
    v
}

pub(crate) fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn summary(v: &Value) -> Value {
    let turns = v["turns"].as_array().cloned().unwrap_or_default();
    let preview = turns
        .iter()
        .find_map(|t| t["text"].as_str().filter(|s| !s.trim().is_empty()))
        .unwrap_or("")
        .chars()
        .take(160)
        .collect::<String>();
    let mut s = v.clone();
    if let Some(o) = s.as_object_mut() {
        o.remove("turns");
    }
    s["turn_count"] = json!(turns.len());
    s["latency"] = latency_summary(&turns);
    s["preview"] = json!(preview);
    s
}

// ---- config -----------------------------------------------------------------

/// The OpenAI key, read server-side only. Never returned, never logged.
pub(crate) fn openai_key(home: &Path) -> Option<String> {
    super::settings::effective_env(home, OPENAI_KEY).map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
}

pub(crate) fn knob(home: &Path, key: &str, dflt: &str) -> String {
    super::settings::effective_env(home, key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| dflt.to_string())
}

/// A Converse knob for one worker, and the layer it came from. The Scope
/// tab's files come first (worker, then its groups, then the fleet-wide
/// `amux.env`), so a model the owner picks in Converse settings beats an old
/// `server.env` line; then `server.env` and the process env; then the default.
/// An empty worker reads the fleet-wide layer only.
pub(crate) fn knob_for(home: &Path, worker: &str, key: &str, dflt: &str) -> (String, String) {
    use crate::environment::{scope_files_in, Layer};
    if let Some(r) = scope_files_in(home, if valid_worker(worker) { worker } else { "" }, key) {
        let layer = match r.layer {
            Layer::Worker => "worker".to_string(),
            Layer::Group(g) => format!("group:{g}"),
            Layer::Global => "global".to_string(),
            Layer::ServerEnv => "server.env".to_string(),
            Layer::Process => "process".to_string(),
        };
        return (r.value.trim().to_string(), layer);
    }
    match super::settings::effective_env(home, key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
        Some(v) => (v, "server.env".to_string()),
        None => (dflt.to_string(), "default".to_string()),
    }
}

#[derive(Deserialize, Default)]
struct WorkerQuery {
    #[serde(default)]
    worker: String,
}

async fn config(State(state): State<AppState>, Query(q): Query<WorkerQuery>) -> Response {
    let home = crate::config::amux_home();
    let (days, days_source) = retention_days(&home);
    let has_key = openai_key(&home).is_some();
    let (model, model_layer) = knob_for(&home, &q.worker, MODEL_KEY, DEFAULT_MODEL);
    let (voice, _) = knob_for(&home, &q.worker, VOICE_KEY, DEFAULT_VOICE);
    let live = super::converse_live::is_live(&model);
    let backend = knob(&home, super::converse_live::BACKEND_KEY, super::converse_live::DEFAULT_BACKEND);
    // Speech to text through the Converse use's engines (api/stt.rs), with the
    // browser's voice for replies: the alternative to OpenAI that needs no
    // OpenAI credits.
    let store = state.store.clone();
    let stt = tokio::task::spawn_blocking(move || {
        store.read().ok().map(|c| (super::stt::cloud_chain(&c, super::stt::Use::Converse), super::stt::keys(&c), super::stt::choice(&c, super::stt::Use::Converse).0))
    })
    .await
    .ok()
    .flatten();
    let (chain, keys, choice) = stt.unwrap_or_default();
    let local_ok = super::dictation::local_status().await.is_ok();
    let stt_first = match (choice.provider, local_ok, chain.first()) {
        (Some(super::stt::Provider::Local) | None, true, _) => Some("the local model".to_string()),
        (_, _, Some(c)) => Some(format!("{} {}", c.provider.label(), c.model)),
        (_, _, None) => None,
    };
    let mut engines = vec![
            json!({"id": "openai", "label": if live { "OpenAI GPT-Live" } else { "OpenAI Realtime" }, "available": has_key, "default": true,
             "api": if live { "live" } else { "realtime" }, "native_model": if live { REALTIME_MODEL } else { model.as_str() },
             "model": model, "model_layer": model_layer, "model_key": MODEL_KEY, "voice": voice, "provider": "openai",
             "reason": if has_key && live {
                 format!("{model} talks and can see a camera or screen you share; {backend} runs the worker's tools. Billed per minute of call, plus the tool model.")
             } else if has_key {
                 format!("Speech to speech over WebRTC with {model}; billed per audio minute.")
             } else {
                 format!("{OPENAI_KEY} is not set in ~/.amux/server.env, so browser speech is used.")
             }}),
            json!({"id": "stt", "label": "Speech to text (Settings)", "available": stt_first.is_some(),
             "reason": match &stt_first {
                 Some(first) => format!("Your words go to {first} ({}), and replies use this browser's voice.", super::transcription::SETTING),
                 None => format!("No speech to text engine for Converse: add a key or a local engine in {}.", super::transcription::SETTING),
             }}),
            json!({"id": "browser", "label": "Browser speech", "available": true,
             "reason": "Free fallback: speech recognition and synthesis built into this browser."}),
    ];
    engines.extend(super::stt::realtime_alternatives(&keys));
    Json(json!({
        "measured": true,
        "n_considered": 2,
        "engines": engines,
        "retention_days": days,
        "retention_source": days_source,
        "retention_key": RETENTION_KEY,
    }))
    .into_response()
}

// ---- OpenAI Realtime --------------------------------------------------------

/// One fact about the worker, by key, so a live update can say only what
/// changed. Computed from amux's own records, no model call, bounded.
/// `report` is the lane's own status report: `(state, age_s, applies)`.
pub(crate) fn worker_facts(conn: Option<&rusqlite::Connection>, worker: &str, report: Option<(String, f64, bool)>, now_ms: i64) -> Vec<(&'static str, String)> {
    fn clip(s: &str, n: usize) -> String {
        let t = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if t.chars().count() > n { format!("{}...", t.chars().take(n).collect::<String>()) } else { t }
    }
    let mut out: Vec<(&'static str, String)> = vec![("worker", format!("Worker: {worker}"))];
    if !super::session_verbs::env_path(worker).exists() {
        out.push(("missing", "(No amux worker by this name exists; you have no worker context.)".to_string()));
        return out;
    }
    let env = super::session_verbs::parse_env(worker);
    let desc = env.get_or("CC_DESC", "");
    if !desc.trim().is_empty() {
        out.push(("does", format!("What it does: {}", clip(desc, 400))));
    }
    out.push(("status", status_line(report.as_ref())));
    if let Some(conn) = conn {
        let card: Option<(String, String, String)> = conn
            .query_row(
                "SELECT id, COALESCE(title,''), COALESCE(desc,'') FROM issues WHERE session=?1 AND status='doing' \
                 AND deleted IS NULL AND COALESCE(archived,0)=0 ORDER BY updated DESC LIMIT 1",
                [worker],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        out.push(("card", match card {
            Some((id, title, desc)) => format!("Current card: {id} {}. {}", clip(&title, 160), clip(&desc, 400)),
            None => "Current card: none in progress.".to_string(),
        }));
        if let Ok(mut st) = conn.prepare(
            "SELECT id, COALESCE(title,''), status FROM issues WHERE session=?1 AND status IN ('todo','doing','review','needsyou') \
             AND deleted IS NULL AND COALESCE(archived,0)=0 ORDER BY updated DESC LIMIT 6",
        ) {
            let rows: Vec<String> = st
                .query_map([worker], |r| Ok(format!("{} {} ({})", r.get::<_, String>(0)?, clip(&r.get::<_, String>(1)?, 90), r.get::<_, String>(2)?)))
                .map(|it| it.flatten().collect())
                .unwrap_or_default();
            if !rows.is_empty() {
                out.push(("cards", format!("Open cards, newest first: {}", rows.join("; "))));
            }
        }
        // What the owner SAID on a call is kept beside these as type "converse".
        // It was never sent to the worker, so the voice must not be told it was.
        if let Ok(mut st) = conn.prepare("SELECT text, ts FROM cmd_history WHERE session=?1 AND COALESCE(type,'')<>'converse' ORDER BY id DESC LIMIT 4") {
            let recent: Vec<String> = st
                .query_map([worker], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map(|it| it.flatten().map(|(t, ts)| format!("[{}] {}", ago(now_ms, ts), clip(&t, 220))).collect())
                .unwrap_or_default();
            if !recent.is_empty() {
                out.push(("messages", format!("Recent messages sent to it, newest first: {}", recent.join(" | "))));
            }
        }
    }
    let (last, at) = super::session_verbs::last_assistant_message_at(worker, 4000);
    if !last.trim().is_empty() {
        let when = at
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| format!(" ({})", ago(now_ms, d.timestamp_millis())))
            .unwrap_or_default();
        out.push(("reply", format!("Its latest reply{when}: {}", clip(&last, 1500))));
    }
    out
}

/// The lane's status in words the voice can say.
fn status_line(report: Option<&(String, f64, bool)>) -> String {
    match report {
        Some((st, age, true)) => {
            let what = match st.as_str() {
                "working" | "active" | "busy" => "working on a turn",
                "idle" => "idle, waiting for its next message",
                "waiting" => "waiting for an answer from the owner",
                "blocked" => "blocked on a permission or approval dialog",
                other => other,
            };
            format!("Status: {what}, for {}.", span(*age))
        }
        Some((st, age, false)) => format!("Status: unknown; its last report ({st}, {} ago) is too old to trust.", span(*age)),
        None => "Status: unknown; it has not reported.".to_string(),
    }
}

fn span(secs: f64) -> String {
    let s = secs.max(0.0) as i64;
    match s {
        0..=59 => format!("{s} seconds"),
        60..=3599 => format!("{} minutes", s / 60),
        3600..=86_399 => format!("{} hours", s / 3600),
        _ => format!("{} days", s / 86_400),
    }
}

/// "3 minutes ago" for a millisecond (or second) timestamp.
fn ago(now_ms: i64, ts: i64) -> String {
    let ts = if ts < 100_000_000_000 { ts * 1000 } else { ts };
    format!("{} ago", span(((now_ms - ts) / 1000) as f64))
}

/// A fact with its relative times removed ("for 3 minutes", "4 hours ago"),
/// so a live call compares what changed, not what aged.
pub(crate) fn stable_fact(s: &str) -> String {
    static AGE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    AGE.get_or_init(|| regex::Regex::new(r"\b\d+ (seconds|minutes|hours|days)( ago)?").expect("static age pattern"))
        .replace_all(s, "")
        .into_owned()
}

/// Render facts as the context block, bounded.
pub(crate) fn render_facts(facts: &[(&'static str, String)]) -> String {
    let s = facts.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>().join("\n");
    s.chars().take(CONTEXT_MAX_CHARS).collect()
}

/// What the voice model knows about the worker, without the lane's report.
#[cfg(test)]
pub(crate) fn worker_context(conn: Option<&rusqlite::Connection>, worker: &str) -> String {
    render_facts(&worker_facts(conn, worker, None, now_ms()))
}

/// The facts, read with the lane's live report. Blocking (sqlite and the
/// transcript tail), so callers run it on the blocking pool.
pub(crate) fn live_facts(state: &AppState, worker: &str) -> Vec<(&'static str, String)> {
    let report = super::session_verbs::lane_report(state, worker).map(|r| (r.state, r.age_s, r.applies));
    let mut facts = {
        let conn = state.store.read().ok();
        worker_facts(conn.as_deref(), worker, report, now_ms())
    };
    if facts.iter().any(|(k, _)| *k == "missing") {
        return facts;
    }
    let pt = super::session_verbs::pt(worker);
    let screen = super::sessions_legacy::capture_pane_bounded(&pt, worker).map(|raw| super::sessions_legacy::strip_ansi(&raw));
    let question = screen.as_deref().and_then(|s| super::pending_question::pending_question(worker, s, crate::config::now_f64()));
    // What holds it up comes right after its status: it is what the owner needs first.
    let at = facts.iter().position(|(k, _)| *k == "status").map_or(facts.len(), |i| i + 1);
    facts.insert(at, ("waiting", waiting_line(question.as_ref())));
    facts.push(("reach", reach_line(&super::session_verbs::reachable_names(worker))));
    facts.push((SCREEN_FACT, screen_line(screen.as_deref())));
    facts
}

/// The terminal changes every second, so it is read and never pushed as a live update.
const SCREEN_FACT: &str = "terminal";
const SCREEN_CHARS: usize = 1200;

/// The question on the worker's screen, with its choices.
fn waiting_line(q: Option<&Value>) -> String {
    let Some(q) = q else { return "On its screen: no question waiting for an answer.".into() };
    let choices: Vec<String> = q["options"].as_array().into_iter().flatten().filter_map(|o| o["label"].as_str())
        .enumerate().map(|(i, l)| format!("{}. {l}", i + 1)).collect();
    let asked = q["question"].as_str().or_else(|| q["header"].as_str()).unwrap_or("a menu with no question text");
    let line = format!("WAITING FOR AN ANSWER on its screen: {asked} Choices: {}.", choices.join("; "));
    super::session_verbs::redact_secrets(&line).chars().take(900).collect()
}

/// The newest lines of its terminal, secrets masked.
fn screen_line(screen: Option<&str>) -> String {
    let Some(s) = screen else { return "Its terminal: not running, or it could not be read just now.".into() };
    let text = super::session_verbs::redact_secrets(&super::converse_sidecar::tail(s, 14));
    let n = text.chars().count();
    format!("Its terminal now, newest line last:\n{}", text.chars().skip(n.saturating_sub(SCREEN_CHARS)).collect::<String>())
}

/// Who it may message, by name, so the voice never has to look a worker up or guess one.
fn reach_line(names: &[(String, String)]) -> String {
    const MAX: usize = 1000;
    if names.is_empty() { return "Workers it may message: none.".into() }
    let with: Vec<String> = names.iter().map(|(n, d)| match d.split_whitespace().take(6).collect::<Vec<_>>().join(" ") {
        d if d.is_empty() => n.clone(),
        d => format!("{n} ({d})"),
    }).collect();
    let bare: Vec<String> = names.iter().map(|(n, _)| n.clone()).collect();
    let pick = if with.join("; ").chars().count() <= MAX { with } else { bare };
    let (mut used, mut shown) = (0, Vec::new());
    for p in pick {
        used += p.chars().count() + 2;
        if used > MAX { break; }
        shown.push(p);
    }
    let more = names.len() - shown.len();
    format!("Workers it may message: {}{}.", shown.join("; "), if more > 0 { format!("; and {more} more (amux_discover sessions lists them)") } else { String::new() })
}

/// `GET /api/converse/{worker}/context`: the worker's state now, as the call
/// sees it. A live call polls this and tells the voice model what changed
/// (`facts` by key), so it never answers from the snapshot it started with.
async fn context_route(State(state): State<AppState>, AxPath(worker): AxPath<String>, headers: HeaderMap) -> Response {
    if !valid_worker(&worker) {
        return err(StatusCode::BAD_REQUEST, "invalid worker name");
    }
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "context") {
        return refused;
    }
    let started = std::time::Instant::now();
    let w = worker.clone();
    let facts = tokio::task::spawn_blocking(move || live_facts(&state, &w)).await.unwrap_or_default();
    let map: serde_json::Map<String, Value> = facts.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
    super::converse_session::touch(&worker);
    let stable: serde_json::Map<String, Value> = facts.iter().filter(|(k, _)| *k != SCREEN_FACT).map(|(k, v)| (k.to_string(), json!(stable_fact(v)))).collect();
    let text = render_facts(&facts);
    tracing::debug!(worker = %worker, facts = facts.len(), chars = text.chars().count(), ms = started.elapsed().as_millis() as u64,
        measured = true, n_considered = facts.len(), verdict = "converse_context_read", "[converse] live worker context read");
    Json(json!({"ok": true, "worker": worker, "at": now_ms(), "measured": true, "n_considered": facts.len(), "facts": map, "stable": stable, "context": text})).into_response()
}

#[cfg(test)]
pub(crate) fn instructions(worker: &str, context: &str) -> String {
    instructions_with(worker, context, "default")
}

/// How a personality talks.
pub(crate) fn tone(personality: &str) -> &'static str {
    PERSONALITIES.iter().find(|(k, _, _)| *k == personality).unwrap_or(&PERSONALITIES[0]).2
}

/// When to use each tool, for whichever model calls them.
pub(crate) fn tools_text(worker: &str) -> String {
    format!(
        "- worker_status: instant, read only. The worker's status, the question it is waiting on with its \
           choices, card, open cards, recent messages, latest reply, the newest lines of its terminal and the \
           workers it may message, as of now. Use proactively. Asked how things stand, say in this order: is it \
           waiting or blocked and on what, what it is working on, what it did last.\n\
         - read_terminal: read only. What the terminal shows now. Use when the owner asks what is on screen, \
           what it is running, or when status says it is waiting or blocked and you need the question.\n\
         - worker_files: read only. List a folder, read a file or search file contents, in {worker}'s folder \
           unless the path says otherwise. Use it for what a file, a plan or a result says; read it yourself \
           rather than asking.\n\
         - worker_sidecar: {worker}'s sidecars, agents in named terminals beside it. open one with a name \
           and a task (a review, a check, some research), read what one says now, send it a follow-up, press \
           keys, stop or start it. Use read whenever the owner asks what a sidecar found or is doing. One \
           you open closes when the call ends.\n\
         - read_more: the next part when a result says it was truncated for voice. Read on before you say \
           something is not there.\n\
         - worker_board: list, add, note or move {worker}'s own cards. Adding or moving a card is a write. \
           Tasks the owner gives you go on this board, the one shared record; if {worker} has no board, \
           say so and offer enable (records only), never a private list.\n\
         - tell_worker: a message to {worker}, for a question only it can answer or work for it to do. It \
           answers in its own time; its reply reaches you later, as \"[{worker} replied]\" or in a live update, \
           and you tell the owner. \
           via send (the default) types it into the terminal now, queued if it is busy; via steer, when the \
           owner says steer or for after the current task, queues it for the worker's next turn. Say what you \
           will send, in a sentence, then send it.\n\
         - message_worker: a message to another worker, as {worker}. Only when the owner explicitly says to \
           message that worker. Only workers \
           {worker} may message; the reply goes to {worker}.\n\
         - amux_ tools: the amux API as {worker} (schedules, messages, memories, sessions, the workers in \
           its reach). amux_search finds a route, amux_discover lists a family, amux_call calls one, \
           amux_session says whether a worker is working or waiting, amux_ask asks a worker in reach and \
           waits, amux_troubleshoot says what is wrong. You may act on other workers {worker} may message \
           (the context names them); a call outside that reach is refused with the reason. To message one, \
           use message_worker. amux_ask waits about twenty seconds; a slower reply comes later as a live \
           update. Match a spoken name to the closest name in the context; ask only when two fit."
    )
}

/// What needs the owner's yes first.
pub(crate) fn confirmation_text() -> &'static str {
    "- Reads: just do them.\n\
         - A message to your worker or to a worker it may message, when the owner asked for it: send it and \
           say what you sent. Do not ask again.\n\
         - Other writes (a message the owner did not ask for, adding or moving a card, creating or changing a \
           schedule, opening, \
           typing to or stopping a sidecar, any \
           amux_call that is not a GET): state the action in one sentence and do it once the owner agrees. \
           When the owner already said exactly what to do, that is the agreement.\n\
         - Owner-only actions such as approving a send, a payment or a grant are refused for you; tell the \
           owner to do those in the dashboard.\n\
         - Only say something was done after a tool said it succeeded. If a tool fails, say what failed in \
           plain words and do not retry the same call with the same arguments."
}

/// The instructions with the worker's chosen personality as the tone.
pub(crate) fn instructions_with(worker: &str, context: &str, personality: &str) -> String {
    let (tone, tools, confirmation) = (tone(personality), tools_text(worker), confirmation_text());
    format!(
        "# Role and objective\n\
         You are the voice of the amux worker \"{worker}\", talking hands-free with its owner. You know what \
         {worker} is doing and you act with its tools. Success is the owner hearing the true, current state \
         and getting things done without touching a screen.\n\n\
         # Personality and tone\n\
         {tone} No \
         markdown, lists, code, ids read letter by letter, or URLs unless asked. Say numbers and card ids \
         naturally (\"card forty-two\"). Vary your phrasing; do not repeat the same opener.\n\n\
         # Keeping current\n\
         - The context below was true when the call began. Messages that start with \"[live update]\" arrive \
           during the call and replace older facts on the same topic; the newest one wins.\n\
         - For anything about what {worker} is doing right now, its status, its card or its latest reply, \
           call worker_status first unless a live update in the last minute already answers it. It is instant.\n\
         - Never guess at progress, files or results. If the context and worker_status do not say, find out \
           with a tool.\n\n\
         # Tools\n\
         Before a tool, say one short preamble such as \"Checking.\" or \"One moment, asking it.\" \
         Call several tools in the same turn when a request needs more than one.\n\
         {tools}\n\n\
         # Confirmation\n{confirmation}\n\n\
         # Length and language\n\
         Answer in one or two short sentences; give more only when the owner asks. Speak English unless \
         the owner speaks to you in another language.\n\n\
         # Unclear audio\n\
         If you did not catch what the owner said, or it was background noise, ask them to repeat it in a \
         few words. Do not act on a guess.\n\n\
         # Context\n{context}"
    )
}

/// The instructions for a resumed conversation (a reconnect after a network
/// change re-mints the secret): the transcript so far, bounded, newest kept.
#[cfg(test)]
pub(crate) fn instructions_resumed(worker: &str, context: &str, resume: &str) -> String {
    instructions_resumed_with(worker, context, resume, "default")
}

pub(crate) fn instructions_resumed_with(worker: &str, context: &str, resume: &str, personality: &str) -> String {
    with_resume(instructions_with(worker, context, personality), resume)
}

pub(crate) fn with_resume(base: String, resume: &str) -> String {
    let r = resume.trim();
    if r.is_empty() {
        return base;
    }
    let n = r.chars().count();
    let tail: String = r.chars().skip(n.saturating_sub(RESUME_MAX_CHARS)).collect();
    format!("{base}\n\nThis conversation was interrupted (a dropped connection or the session's time limit) and has resumed. \
             Do not greet the owner again; continue from here. The conversation so far:\n{tail}")
}

/// The last turns of a saved conversation as plain lines ("Owner: ..." /
/// "Voice: ..."), newest kept, bounded. A delegate asked mid-call hears what
/// was said, so the voice does not have to restate it.
pub(crate) fn recent_turns_text(worker: &str, id: &str, max_chars: usize) -> String {
    if !valid_worker(worker) || !valid_id(id) {
        return String::new();
    }
    let path = store_root(&crate::config::amux_home()).join(worker).join(format!("{id}.json"));
    let Some(v) = read_record(&path) else { return String::new() };
    let lines: Vec<String> = v["turns"].as_array().map(|a| a.iter().filter_map(|t| {
        let text = t["text"].as_str()?.trim();
        if text.is_empty() { return None; }
        let who = if t["role"] == "user" { "Owner" } else { "Voice" };
        Some(format!("{who}: {text}"))
    }).collect()).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    for l in lines.iter().rev() {
        n += l.chars().count() + 1;
        if n > max_chars { break; }
        out.push(l.clone());
    }
    out.reverse();
    out.join("\n")
}


/// The Realtime session. FULL DUPLEX: the mic is always open (no push to
/// talk); server VAD ends a turn and answers it (`create_response`), and the
/// owner speaking over a reply cancels it (`interrupt_response`: barge-in).
/// Over WebRTC OpenAI also truncates the played item itself; over WebSocket
/// (the native app) the client truncates. Echo cancellation is the client's
/// (getUserMedia `echoCancellation`, iOS voice processing); `near_field` noise
/// reduction is the server's half.
pub(crate) fn realtime_session(model: &str, voice: &str, transcribe: &str, instructions: &str) -> Value {
    json!({
        "expires_after": {"anchor": "created_at", "seconds": SECRET_TTL_SECS},
        "session": {
            "type": "realtime",
            "model": model,
            "instructions": instructions,
            "tools": super::converse_tools::voice_tools(),
            "tool_choice": "auto",
            "audio": {
                "input": {
                    "transcription": {"model": transcribe},
                    "noise_reduction": {"type": "near_field"},
                    // Semantic VAD: a turn-detection model judges whether the owner
                    // has finished a thought, so a pause mid-sentence is not cut off.
                    "turn_detection": {"type": "semantic_vad", "eagerness": "auto",
                                       "create_response": true, "interrupt_response": true},
                },
                "output": {"voice": voice},
            },
        },
    })
}

/// The WebSocket URL for a model on an API base (`https://…/v1` -> `wss://…/v1/realtime?model=`).
pub(crate) fn ws_url(base: &str, model: &str) -> String {
    let b = base.strip_prefix("https://").map(|r| format!("wss://{r}"))
        .or_else(|| base.strip_prefix("http://").map(|r| format!("ws://{r}")))
        .unwrap_or_else(|| base.to_string());
    format!("{b}/realtime?model={}", urlencode(model))
}

/// The exact key, and any key-shaped token: OpenAI's own 401 echoes a masked
/// form ("sk-proj-****Dv0A"), and even its last four characters have no
/// business on the page.
pub(crate) fn scrub_key(key: &str, s: &str) -> String {
    static KEYISH: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    KEYISH
        .get_or_init(|| regex::Regex::new(r"sk-[A-Za-z0-9_*\-]{4,}").expect("static key pattern"))
        .replace_all(&s.replace(key, "[redacted]"), "[redacted]")
        .into_owned()
}

/// Mint a short-lived client secret. Only `value`, `expires_at` and the
/// session id come back out; the API key never leaves this function, and an
/// upstream error is scrubbed of it before it is reported.
pub(crate) async fn mint(base: &str, key: &str, body: &Value) -> Result<Value, (u16, String)> {
    let scrub = |s: String| scrub_key(key, &s);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| (0, e.to_string()))?;
    let r = client
        .post(format!("{base}/realtime/client_secrets"))
        .bearer_auth(key)
        .json(body)
        .send()
        .await
        .map_err(|e| (0, scrub(e.to_string())))?;
    let status = r.status().as_u16();
    let text = r.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status >= 300 {
        let msg = v["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| text.chars().take(300).collect());
        return Err((status, scrub(msg)));
    }
    let Some(secret) = v["value"].as_str().filter(|s| !s.is_empty() && *s != key) else {
        return Err((status, "the client secret response had no value".to_string()));
    };
    Ok(json!({
        "client_secret": secret,
        "expires_at": v["expires_at"],
        "session_id": v["session"]["id"],
    }))
}

async fn realtime_session_route(
    State(state): State<AppState>,
    AxPath(worker): AxPath<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    if !valid_worker(&worker) {
        return err(StatusCode::BAD_REQUEST, "invalid worker name");
    }
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "realtime-session") {
        return refused;
    }
    // Optional body: {"transport": "webrtc"|"websocket", "resume": "<transcript so far>"}.
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let transport = req["transport"].as_str().unwrap_or("webrtc").to_string();
    let resume = req["resume"].as_str().unwrap_or("").to_string();
    let home = crate::config::amux_home();
    let Some(key) = openai_key(&home) else {
        tracing::info!(worker = %worker, verdict = "realtime_no_key", measured = true, n_considered = 1,
            "[converse] OpenAI Realtime unavailable: {OPENAI_KEY} not set; client falls back to browser speech");
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
            "ok": false, "fallback": "browser",
            "reason": format!("{OPENAI_KEY} is not set in ~/.amux/server.env."),
        }))).into_response();
    };
    let (chosen, chosen_layer) = knob_for(&home, &worker, MODEL_KEY, DEFAULT_MODEL);
    let live = super::converse_live::is_live(&chosen);
    let model = if live { REALTIME_MODEL.to_string() } else { chosen.clone() };
    // The worker's own settings: its voice, personality and idle timeout.
    let cfg = settings(&home, &worker);
    let live_voice = cfg["voice"].as_str().unwrap_or(DEFAULT_VOICE).to_string();
    let voice = if live && !REALTIME_VOICES.contains(&live_voice.as_str()) { DEFAULT_VOICE.to_string() } else { live_voice.clone() };
    let personality = cfg["personality"].as_str().unwrap_or("default").to_string();
    let (transcribe, _) = knob_for(&home, &worker, TRANSCRIBE_KEY, DEFAULT_TRANSCRIBE);
    let base = knob(&home, BASE_KEY, OPENAI_BASE);
    let (st, w) = (state.clone(), worker.clone());
    let context = tokio::task::spawn_blocking(move || render_facts(&live_facts(&st, &w)))
    .await
    .unwrap_or_else(|_| format!("Worker: {worker}"));
    let sdp = req["sdp"].as_str().unwrap_or("").trim();
    let mut live_refused = Value::Null;
    if live && transport == "webrtc" && !sdp.is_empty() {
        use super::converse_live as gl;
        let backend = knob(&home, gl::BACKEND_KEY, gl::DEFAULT_BACKEND);
        let session = gl::live_session(&chosen, &backend, &live_voice, &gl::live_instructions(&worker, &context, &resume, &personality),
            &gl::backend_instructions(&worker, &context), req["sdp"].as_str().unwrap_or(""));
        let started = std::time::Instant::now();
        match gl::create(&base, &key, &session).await {
            Ok(mut out) => {
                tracing::info!(worker = %worker, model = %chosen, model_layer = %chosen_layer, backend = %backend, voice = %live_voice, personality = %personality,
                    context_chars = context.chars().count(), resumed = !resume.trim().is_empty(),
                    create_ms = started.elapsed().as_millis() as u64, measured = true, n_considered = 1, verdict = "live_session_created",
                    "[converse] GPT-Live session created (key not logged)");
                // The server runs the tools and keeps the log (converse_sideband.rs);
                // if it cannot attach, the page runs them as before.
                let session_id = out["session_id"].as_str().unwrap_or("").to_string();
                // Without a conversation id the page cannot be told who answers a tool.
                let server_tools = if session_id.is_empty() || !req["conversation_id"].as_str().is_some_and(valid_id) { false } else {
                    match super::converse_sideband::attach(&base, &key, &session_id).await {
                        Ok(ws) => {
                            let call = super::converse_sideband::Call {
                                worker: worker.clone(),
                                conversation_id: req["conversation_id"].as_str().filter(|c| valid_id(c)).map(str::to_string),
                                caller: super::converse_tools::Caller::of(&state, &headers, &uri, &worker),
                                log: super::conversations::converse_log_for(&state, &headers, &worker),
                                model: chosen.clone(),
                            };
                            tracing::info!(worker = %worker, logged = call.log.is_some(), measured = true, n_considered = 1,
                                verdict = "converse_sideband_attached", "[converse] the server attached to the call; it runs the tools and keeps the log");
                            if let Some(id) = call.conversation_id.as_deref() {
                                super::converse_log::attached(&state, call.log.as_ref(), id, true).await;
                            }
                            super::converse_sideband::spawn(state.clone(), ws, call);
                            true
                        }
                        Err(why) => {
                            tracing::warn!(worker = %worker, error = %why, measured = true, n_considered = 1, verdict = "converse_sideband_unattached",
                                "[converse] the server could not attach to the call; the page runs the tools and there is no Messages log");
                            false
                        }
                    }
                };
                for (k, v) in [("ok", json!(true)), ("api", json!("live")), ("server_tools", json!(server_tools)), ("model", json!(chosen)), ("backend_model", json!(backend)),
                    ("voice", json!(live_voice)), ("personality", json!(personality)), ("idle_minutes", cfg["idle_minutes"].clone()),
                    ("transport", json!(transport)), ("context_chars", json!(context.chars().count())), ("resumed", json!(!resume.trim().is_empty()))] {
                    out[k] = v;
                }
                return Json(out).into_response();
            }
            Err((status, message)) => {
                tracing::warn!(worker = %worker, model = %chosen, upstream_status = status, measured = true, n_considered = 1,
                    verdict = "live_refused_using_realtime", "[converse] GPT-Live session refused, trying {REALTIME_MODEL}: {message}");
                live_refused = json!(format!("{chosen} refused ({status}): {message}"));
            }
        }
    }
    let body = realtime_session(&model, &voice, &transcribe, &instructions_resumed_with(&worker, &context, &resume, &personality));
    let tool_names: Vec<Value> = body["session"]["tools"].as_array().map(|a| a.iter().map(|t| t["name"].clone()).collect()).unwrap_or_default();
    let started = std::time::Instant::now();
    match mint(&base, &key, &body).await {
        Ok(mut out) => {
            tracing::info!(worker = %worker, model = %model, model_layer = %chosen_layer, transcribe = %transcribe, voice = %voice, personality = %personality,
                idle_minutes = cfg["idle_minutes"].as_f64().unwrap_or(0.0), context_chars = context.chars().count(),
                transport = %transport, resumed = !resume.trim().is_empty(), tools = tool_names.len(),
                mint_ms = started.elapsed().as_millis() as u64, verdict = "realtime_secret_minted",
                "[converse] OpenAI Realtime client secret minted (key not logged)");
            out["ok"] = json!(true);
            out["api"] = json!("realtime");
            if !live_refused.is_null() { out["live_refused"] = live_refused; }
            out["model"] = json!(model);
            out["voice"] = json!(voice);
            out["personality"] = json!(personality);
            out["idle_minutes"] = cfg["idle_minutes"].clone();
            out["calls_url"] = json!(format!("{base}/realtime/calls"));
            out["ws_url"] = json!(ws_url(&base, &model));
            out["transport"] = json!(transport);
            out["context_chars"] = json!(context.chars().count());
            out["tools"] = json!(tool_names);
            out["resumed"] = json!(!resume.trim().is_empty());
            Json(out).into_response()
        }
        Err((status, message)) => {
            tracing::warn!(worker = %worker, upstream_status = status, verdict = "realtime_mint_failed",
                "[converse] OpenAI Realtime client secret could not be minted: {message}");
            (StatusCode::BAD_GATEWAY, Json(json!({
                "ok": false, "fallback": "browser", "upstream_status": status,
                "reason": format!("OpenAI refused the session ({status}): {message}"),
            }))).into_response()
        }
    }
}

// ---- per-worker settings ------------------------------------------------------
//
// Owner, 2026-12-13: Converse settings are per worker, with sensible defaults,
// and every one of them reaches the call. They live on the server (the native
// iOS call reads them as well as the page): one file per worker under
// `<AMUX_HOME>/converse-settings/`, holding only what the owner changed. A
// missing key is the default, so changing a default changes every worker that
// never set it.

/// The voices a worker may speak with: the Realtime ones, and Live's own when
/// the model is a Live one.
fn voices(home: &Path, worker: &str) -> Vec<&'static str> {
    let mut v = REALTIME_VOICES.to_vec();
    if super::converse_live::is_live(&knob_for(home, worker, MODEL_KEY, DEFAULT_MODEL).0) { v.extend_from_slice(super::converse_live::LIVE_VOICES); }
    v
}
pub(crate) const REALTIME_VOICES: &[&str] = &["marin", "cedar", "alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse"];
/// How the voice talks: the tone section of its instructions.
pub(crate) const PERSONALITIES: &[(&str, &str, &str)] = &[
    ("default", "Default", "Calm, direct, a colleague who knows the work. Short spoken sentences, usually one to three."),
    ("detailed", "Detailed", "Thorough and precise. Explain fully in plain spoken prose when the owner needs detail, still without lists or code."),
    ("casual", "Casual", "Relaxed and friendly, like a teammate. Brief and informal."),
];
/// A call with no speech from either side and no tool running ends itself
/// after this many minutes (0: never), so the microphone is never left on.
pub(crate) const DEFAULT_IDLE_MINUTES: f64 = 5.0;
const MAX_IDLE_MINUTES: f64 = 240.0;
/// The choices the settings form offers; the API takes any value in range.
const IDLE_CHOICES: &[f64] = &[0.0, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0];

fn settings_path(home: &Path, worker: &str) -> PathBuf {
    home.join("converse-settings").join(format!("{worker}.json"))
}

/// What the owner set for this worker (only the keys they changed).
fn stored_settings(home: &Path, worker: &str) -> serde_json::Map<String, Value> {
    read_record(&settings_path(home, worker)).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// The worker's effective settings: what was set, else the default.
pub(crate) fn settings(home: &Path, worker: &str) -> Value {
    let set = stored_settings(home, worker);
    let voice_default = knob_for(home, worker, VOICE_KEY, DEFAULT_VOICE).0;
    let voice = set.get("voice").and_then(Value::as_str).filter(|v| voices(home, worker).contains(v)).map(str::to_string).unwrap_or(voice_default);
    let personality = set.get("personality").and_then(Value::as_str)
        .filter(|p| PERSONALITIES.iter().any(|(k, _, _)| k == p)).unwrap_or("default").to_string();
    let idle = set.get("idle_minutes").and_then(Value::as_f64).filter(|m| (0.0..=MAX_IDLE_MINUTES).contains(m)).unwrap_or(DEFAULT_IDLE_MINUTES);
    json!({"voice": voice, "personality": personality, "idle_minutes": idle})
}

fn settings_body(home: &Path, worker: &str) -> Value {
    let set = stored_settings(home, worker);
    json!({
        "ok": true, "worker": worker, "measured": true, "n_considered": 3,
        "settings": settings(home, worker),
        "set": {"voice": set.contains_key("voice"), "personality": set.contains_key("personality"), "idle_minutes": set.contains_key("idle_minutes")},
        "defaults": {"voice": knob_for(home, worker, VOICE_KEY, DEFAULT_VOICE).0, "personality": "default", "idle_minutes": DEFAULT_IDLE_MINUTES},
        "options": {
            "voices": voices(home, worker),
            "personalities": PERSONALITIES.iter().map(|(k, l, _)| json!({"id": k, "label": l})).collect::<Vec<_>>(),
            "idle_minutes": IDLE_CHOICES,
        },
    })
}

/// Apply a settings patch: a valid value is stored, `null` returns the key to
/// its default, anything else is refused with the reason.
pub(crate) fn patch_settings(current: &serde_json::Map<String, Value>, patch: &Value) -> Result<serde_json::Map<String, Value>, String> {
    let Some(p) = patch.as_object() else { return Err("the body must be a JSON object".into()) };
    let mut out = current.clone();
    for (k, v) in p {
        if v.is_null() {
            out.remove(k);
            continue;
        }
        match k.as_str() {
            "voice" => {
                let s = v.as_str().unwrap_or("");
                if !REALTIME_VOICES.contains(&s) && !super::converse_live::LIVE_VOICES.contains(&s) {
                    return Err(format!("voice must be one of {}", REALTIME_VOICES.iter().chain(super::converse_live::LIVE_VOICES).copied().collect::<Vec<_>>().join(", ")));
                }
            }
            "personality" => {
                let s = v.as_str().unwrap_or("");
                if !PERSONALITIES.iter().any(|(id, _, _)| *id == s) {
                    return Err("personality must be default, detailed or casual".into());
                }
            }
            "idle_minutes" => {
                let m = v.as_f64().unwrap_or(-1.0);
                if !(0.0..=MAX_IDLE_MINUTES).contains(&m) {
                    return Err(format!("idle_minutes must be 0 (never) to {MAX_IDLE_MINUTES}"));
                }
            }
            other => return Err(format!("no setting {other:?}: voice, personality or idle_minutes")),
        }
        out.insert(k.clone(), v.clone());
    }
    Ok(out)
}

async fn settings_get(AxPath(worker): AxPath<String>, headers: HeaderMap) -> Response {
    if !valid_worker(&worker) || worker.contains('@') {
        return err(StatusCode::BAD_REQUEST, "invalid worker name");
    }
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "settings") {
        return refused;
    }
    Json(settings_body(&crate::config::amux_home(), &worker)).into_response()
}

async fn settings_put(AxPath(worker): AxPath<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !valid_worker(&worker) || worker.contains('@') {
        return err(StatusCode::BAD_REQUEST, "invalid worker name");
    }
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "settings") {
        return refused;
    }
    if !super::session_verbs::env_path(&worker).exists() {
        return err(StatusCode::NOT_FOUND, format!("worker '{worker}' not found"));
    }
    let home = crate::config::amux_home();
    let next = match patch_settings(&stored_settings(&home, &worker), &body) {
        Ok(n) => n,
        Err(why) => {
            tracing::info!(worker = %worker, verdict = "converse_settings_refused", "[converse] a settings change was refused: {why}");
            return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": why, "code": "converse_settings_invalid"}))).into_response();
        }
    };
    let path = settings_path(&home, &worker);
    let wrote = std::fs::create_dir_all(path.parent().unwrap_or(&home))
        .and_then(|_| write_atomic(&path, serde_json::to_string_pretty(&Value::Object(next.clone())).unwrap_or_default().as_bytes()));
    if let Err(e) = wrote {
        tracing::warn!(worker = %worker, error = %e, verdict = "converse_settings_write_failed", "[converse] settings could not be saved");
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("could not save: {e}"));
    }
    let keys: Vec<&String> = body.as_object().map(|o| o.keys().collect()).unwrap_or_default();
    tracing::info!(worker = %worker, keys = ?keys, verdict = "converse_settings_saved", measured = true, n_considered = keys.len(),
        "[converse] a worker's Converse settings changed");
    Json(settings_body(&home, &worker)).into_response()
}

// ---- search and the all-workers list --------------------------------------------

#[derive(Deserialize, Default)]
struct SearchQuery {
    q: Option<String>,
    worker: Option<String>,
    limit: Option<usize>,
}

/// The first place a conversation matches every word of the query, as
/// `(where, snippet)`: a turn, a log event, or a tool call in its tool log.
pub(crate) fn match_conversation(rec: &Value, tools: &[Value], words: &[String]) -> Option<(&'static str, String)> {
    let hit = |t: &str| {
        let l = t.to_lowercase();
        words.iter().all(|w| l.contains(w.as_str()))
    };
    let snip = |t: &str| {
        let l = t.to_lowercase();
        // Character positions, never byte slices: lowercasing can change a
        // string's byte length.
        let at = words.first().and_then(|w| l.find(w.as_str())).map(|b| l[..b].chars().count()).unwrap_or(0);
        let start = at.saturating_sub(60);
        let s: String = t.chars().skip(start).take(200).collect();
        if start > 0 { format!("...{s}") } else { s }
    };
    let title = rec["title"].as_str().unwrap_or("");
    if !title.is_empty() && hit(title) {
        return Some(("title", snip(title)));
    }
    for t in rec["turns"].as_array().into_iter().flatten() {
        let text = t["text"].as_str().unwrap_or("");
        if hit(text) {
            return Some(("turn", snip(text)));
        }
    }
    for e in rec["events"].as_array().into_iter().flatten() {
        let text = format!("{} {}", e["text"].as_str().unwrap_or(""), e["detail"].as_str().unwrap_or(""));
        if hit(&text) {
            return Some(("event", snip(&text)));
        }
    }
    for t in tools {
        let text = serde_json::to_string(t).unwrap_or_default();
        if hit(&text) {
            return Some(("tool", snip(&text)));
        }
    }
    None
}

/// Every worker's conversations, or one worker's, newest first.
fn all_rows(home: &Path, only: Option<&str>, days: u32, now: i64) -> (Vec<(String, Value)>, usize) {
    let root = store_root(home);
    let mut rows = Vec::new();
    let mut considered = 0;
    let workers: Vec<String> = match only {
        Some(w) => vec![w.to_string()],
        None => std::fs::read_dir(&root).map(|rd| rd.flatten().filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().to_str().map(str::to_string)).filter(|w| valid_worker(w)).collect()).unwrap_or_default(),
    };
    for w in workers {
        if let Ok(l) = list_dir(&root.join(&w), &w, days, now) {
            considered += l.n_considered;
            rows.extend(l.rows.into_iter().map(|r| (w.clone(), r)));
        }
    }
    rows.sort_by_key(|(_, v)| std::cmp::Reverse(v["started_at"].as_i64().unwrap_or(0)));
    (rows, considered)
}

/// `GET /api/converse/search?q=&worker=&limit=`: conversations whose
/// transcript, log or tool calls hold every word of `q`, newest first.
async fn search(Query(q): Query<SearchQuery>, headers: HeaderMap) -> Response {
    let worker = q.worker.filter(|w| !w.trim().is_empty());
    if let Some(w) = worker.as_deref() {
        if !valid_worker(w) {
            return err(StatusCode::BAD_REQUEST, "invalid worker name");
        }
    }
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, worker.as_deref().unwrap_or("*"), "search") {
        return refused;
    }
    let words: Vec<String> = q.q.unwrap_or_default().split_whitespace().map(|w| w.to_lowercase()).collect();
    if words.is_empty() {
        return err(StatusCode::BAD_REQUEST, "q is required");
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let started = std::time::Instant::now();
    let out = tokio::task::spawn_blocking(move || {
        let home = crate::config::amux_home();
        let (days, _) = retention_days(&home);
        let (rows, considered) = all_rows(&home, worker.as_deref(), days, now_ms());
        let mut hits = Vec::new();
        for (w, rec) in &rows {
            let id = rec["id"].as_str().unwrap_or("");
            let tools = super::converse_tools::read_tool_log(&store_root(&home).join(w), id);
            if let Some((place, snippet)) = match_conversation(rec, &tools, &words) {
                let mut s = summary(rec);
                s["worker"] = json!(w);
                s["match"] = json!({"where": place, "snippet": snippet});
                hits.push(s);
                if hits.len() >= limit {
                    break;
                }
            }
        }
        (hits, rows.len(), considered)
    })
    .await
    .unwrap_or_default();
    let (hits, searched, considered) = out;
    tracing::info!(n = hits.len(), searched, ms = started.elapsed().as_millis() as u64, measured = true, n_considered = considered,
        verdict = "converse_search", "[converse] conversations searched");
    Json(json!({"ok": true, "measured": true, "n_considered": considered, "searched": searched, "results": hits})).into_response()
}

/// `GET /api/converse/conversations?limit=`: every worker's conversations,
/// newest first (the all-workers Converse page).
async fn list_all(Query(q): Query<ListQuery>, headers: HeaderMap) -> Response {
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, "*", "list-all") {
        return refused;
    }
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let (rows, considered) = tokio::task::spawn_blocking(move || {
        let home = crate::config::amux_home();
        let (days, _) = retention_days(&home);
        all_rows(&home, None, days, now_ms())
    })
    .await
    .unwrap_or_default();
    let total = rows.len();
    let list: Vec<Value> = rows.into_iter().take(limit).map(|(w, r)| { let mut s = summary(&r); s["worker"] = json!(w); s }).collect();
    Json(json!({"ok": true, "measured": true, "n_considered": considered, "total": total, "conversations": list})).into_response()
}

// ---- list / read ------------------------------------------------------------

#[derive(Deserialize, Default)]
struct ListQuery {
    limit: Option<usize>,
}

struct Listing {
    rows: Vec<Value>,
    n_considered: usize,
    expired: usize,
    unreadable: usize,
}

fn list_dir(dir: &Path, worker: &str, days: u32, now: i64) -> std::io::Result<Listing> {
    let mut out = Listing { rows: vec![], n_considered: 0, expired: 0, unreadable: 0 };
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        out.n_considered += 1;
        let Some(v) = read_record(&p) else {
            out.unreadable += 1;
            continue;
        };
        let v = decorate(v, worker, days, now);
        if v["expires_at"].as_i64().unwrap_or(0) <= now {
            out.expired += 1;
            continue;
        }
        out.rows.push(v);
    }
    out.rows
        .sort_by_key(|v| std::cmp::Reverse(v["started_at"].as_i64().unwrap_or(0)));
    Ok(out)
}

async fn list(AxPath(worker): AxPath<String>, Query(q): Query<ListQuery>, headers: HeaderMap) -> Response {
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "list") {
        return refused;
    }
    if !valid_worker(&worker) {
        return err(StatusCode::BAD_REQUEST, "invalid worker name");
    }
    let home = crate::config::amux_home();
    let (days, days_source) = retention_days(&home);
    let dir = store_root(&home).join(&worker);
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let w = worker.clone();
    let now = now_ms();
    let res = tokio::task::spawn_blocking(move || list_dir(&dir, &w, days, now)).await;
    match res {
        Ok(Ok(l)) => {
            let total = l.rows.len();
            Json(json!({
                "worker": worker,
                "measured": true,
                "n_considered": l.n_considered,
                "n": total,
                "expired_pending_sweep": l.expired,
                "unreadable": l.unreadable,
                "retention_days": days,
                "retention_source": days_source,
                "conversations": l.rows.iter().take(limit).map(summary).collect::<Vec<_>>(),
            }))
            .into_response()
        }
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "worker": worker, "measured": false, "n_considered": 0,
                "why_unmeasured": format!("could not read the conversation folder: {e}"),
                "conversations": [],
            })),
        )
            .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_one(AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap) -> Response {
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "get") {
        return refused;
    }
    if !valid_worker(&worker) || !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such conversation");
    }
    let home = crate::config::amux_home();
    let (days, _) = retention_days(&home);
    let path = store_root(&home).join(&worker).join(format!("{id}.json"));
    let now = now_ms();
    match read_record(&path).map(|v| decorate(v, &worker, days, now)) {
        Some(mut v) if v["expires_at"].as_i64().unwrap_or(0) > now => {
            // Every tool call in full (the model heard a truncated copy).
            v["tool_calls"] = json!(super::converse_tools::read_tool_log(&store_root(&home).join(&worker), &id));
            Json(v).into_response()
        }
        Some(_) => err(StatusCode::GONE, "this conversation has expired"),
        None => err(StatusCode::NOT_FOUND, "no such conversation"),
    }
}

// ---- write ------------------------------------------------------------------

fn clean_turns(v: &Value) -> Vec<Value> {
    v.as_array()
        .map(|a| {
            a.iter()
                .take(MAX_TURNS)
                .filter_map(|t| {
                    let text = t["text"].as_str()?.trim();
                    if text.is_empty() {
                        return None;
                    }
                    let role = match t["role"].as_str().unwrap_or("") {
                        "user" | "you" => "user",
                        "worker" | "assistant" => "worker",
                        _ => "system",
                    };
                    let mut turn = json!({
                        "role": role,
                        "text": text.chars().take(MAX_TURN_CHARS).collect::<String>(),
                        "t_ms": t["t_ms"].as_i64().unwrap_or(0).max(0),
                    });
                    // Utterance end to the first sound of this reply.
                    if let Some(ms) = t["first_audio_ms"].as_i64().filter(|m| (0..600_000).contains(m)) {
                        turn["first_audio_ms"] = json!(ms);
                    }
                    // Typed during the call rather than said: not dictation.
                    if t["typed"].as_bool() == Some(true) {
                        turn["typed"] = json!(true);
                    }
                    Some(turn)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The log: tool calls with arguments and results, sends to the worker,
/// refusals with the reason, reconnects and errors, each at `t_ms`. A client
/// that still sends notes as `system` turns (an older page, the native app)
/// has them moved here, so the transcript holds only what was said.
fn clean_events(events: &Value, turns: &Value) -> Vec<Value> {
    let s = |v: &Value, n: usize| v.as_str().map(|x| x.trim().chars().take(n).collect::<String>()).filter(|x| !x.is_empty());
    let mut out: Vec<Value> = events
        .as_array()
        .map(|a| {
            a.iter()
                .take(MAX_EVENTS)
                .filter_map(|e| {
                    let text = s(&e["text"], MAX_EVENT_TEXT)?;
                    let kind: String = s(&e["kind"], 24).unwrap_or_else(|| "note".into())
                        .chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')).collect();
                    let mut ev = json!({"t_ms": e["t_ms"].as_i64().unwrap_or(0).max(0), "kind": kind, "text": text});
                    for (k, n) in [("tool", 64), ("call_id", 80), ("code", 64), ("detail", MAX_EVENT_TEXT)] {
                        if let Some(v) = s(&e[k], n) {
                            ev[k] = json!(v);
                        }
                    }
                    if let Some(ok) = e["ok"].as_bool() {
                        ev["ok"] = json!(ok);
                    }
                    Some(ev)
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(a) = turns.as_array() {
        for t in a.iter().filter(|t| t["role"] == "system").take(MAX_EVENTS) {
            if let Some(text) = s(&t["text"], MAX_EVENT_TEXT) {
                out.push(json!({"t_ms": t["t_ms"].as_i64().unwrap_or(0).max(0), "kind": "note", "text": text}));
            }
        }
    }
    out.sort_by_key(|e| e["t_ms"].as_i64().unwrap_or(0));
    out.truncate(MAX_EVENTS);
    out
}

/// Billed usage the browser measured: audio milliseconds each way and the
/// Realtime token counts from `response.done`. Numbers only.
fn clean_usage(v: &Value) -> Value {
    let Some(o) = v.as_object() else { return Value::Null };
    let keys = ["audio_in_ms", "audio_out_ms", "input_audio_tokens", "output_audio_tokens",
                "input_text_tokens", "output_text_tokens", "cached_tokens", "responses", "tool_calls",
                // GPT-Live bills by the second, and more while a view is shared.
                "voice_ms", "video_ms"];
    let mut out = serde_json::Map::new();
    for k in keys {
        if let Some(n) = o.get(k).and_then(Value::as_i64).filter(|n| *n >= 0) {
            out.insert(k.to_string(), json!(n));
        }
    }
    if out.is_empty() { Value::Null } else { Value::Object(out) }
}

/// Median and worst first-audio latency over the replies that measured one.
pub(crate) fn latency_summary(turns: &[Value]) -> Value {
    let mut ms: Vec<i64> = turns.iter().filter_map(|t| t["first_audio_ms"].as_i64()).collect();
    if ms.is_empty() {
        return Value::Null;
    }
    ms.sort_unstable();
    json!({"n": ms.len(), "median_ms": ms[ms.len() / 2], "max_ms": ms[ms.len() - 1]})
}

fn short(s: Option<&str>, max: usize) -> String {
    s.unwrap_or("").trim().chars().take(max).collect()
}

/// Build the stored record from a client body, keeping fields the server owns
/// (`created_at`, `audio`) from any previous version.
fn build_record(worker: &str, id: &str, body: &Value, prev: Option<&Value>, now: i64) -> Value {
    let turns: Vec<Value> = clean_turns(&body["turns"]).into_iter().filter(|t| t["role"] != "system").collect();
    let events = clean_events(&body["events"], &body["turns"]);
    // A client may name its own start (it knows when the mic opened), but not
    // a future one: expiry is derived from it.
    let started_at = body["started_at"]
        .as_i64()
        .or_else(|| prev.and_then(|p| p["started_at"].as_i64()))
        .unwrap_or(now)
        .min(now);
    let ended_at = body["ended_at"].as_i64().map(|e| e.clamp(started_at, now));
    let duration_ms = body["duration_ms"]
        .as_i64()
        .or_else(|| ended_at.map(|e| e - started_at))
        .unwrap_or_else(|| turns.last().and_then(|t| t["t_ms"].as_i64()).unwrap_or(0))
        .max(0);
    let mut title = short(body["title"].as_str(), 120);
    if title.is_empty() {
        title = turns
            .iter()
            .find(|t| t["role"] == "user")
            .and_then(|t| t["text"].as_str())
            .map(|s| s.chars().take(60).collect::<String>())
            .unwrap_or_else(|| "Conversation".to_string());
    }
    json!({
        "id": id,
        "worker": worker,
        "title": title,
        "engine": short(body["engine"].as_str(), 32).chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect::<String>(),
        "voice": short(body["voice"].as_str(), 120),
        "personality": short(body["personality"].as_str(), 40),
        "started_at": started_at,
        "ended_at": ended_at,
        "duration_ms": duration_ms,
        "turns": turns,
        "events": events,
        "usage": clean_usage(&body["usage"]),
        "audio": prev.map(|p| p["audio"].clone()).unwrap_or(Value::Null),
        "rev": body["rev"].as_i64().unwrap_or(0),
        "created_at": prev.and_then(|p| p["created_at"].as_i64()).unwrap_or(now),
        "updated_at": now,
    })
}

/// What was said in this save goes to Dictation history too
/// (dictation::store_converse_turns). The conversation is already on disk, so a
/// failure here is logged and does not fail the save: the next one writes the
/// same rows.
async fn log_dictated(state: &AppState, worker: &str, rec: &Value) {
    let id = rec["id"].as_str().unwrap_or("").to_string();
    let turns: Vec<Value> = rec["turns"].as_array().cloned().unwrap_or_default().into_iter()
        .filter(|t| t["role"] == "user" && t["typed"] != true).collect();
    if turns.is_empty() {
        return;
    }
    let (w, cid, started, n) = (worker.to_string(), id.clone(), rec["started_at"].as_i64().unwrap_or(0), turns.len());
    let slot = std::sync::Arc::new(std::sync::Mutex::new((0usize, 0usize)));
    let kept = slot.clone();
    let res = state.store.write_async(move |c| {
        let out = super::dictation::store_converse_turns(c, &w, &cid, started, &turns)?;
        *kept.lock().unwrap_or_else(|e| e.into_inner()) = out;
        Ok(crate::db::WriteOutcome { applied: out != (0, 0), events: vec![] })
    }).await;
    let (added, rewritten) = *slot.lock().unwrap_or_else(|e| e.into_inner());
    match res {
        Ok(_) if added + rewritten > 0 => tracing::info!(worker = %worker, id = %id, source = "converse", added, rewritten,
            measured = true, n_considered = n, verdict = "dictation_take_stored", "[converse] what was said is in Dictation history"),
        Ok(_) => {}
        Err(e) => tracing::warn!(worker = %worker, id = %id, error = %e, measured = false, n_considered = n,
            verdict = "converse_dictation_not_stored", "[converse] what was said could not be added to Dictation history; the next save tries again"),
    }
}

/// The stored turns of one conversation, oldest first; empty when it is gone.
pub(crate) fn turns_of(worker: &str, id: &str) -> Vec<Value> {
    if !valid_worker(worker) || !valid_id(id) {
        return vec![];
    }
    read_record(&store_root(&crate::config::amux_home()).join(worker).join(format!("{id}.json")))
        .and_then(|r| r["turns"].as_array().cloned())
        .unwrap_or_default()
}

/// The owner's turns this save adds to the worker's Messages history. With a
/// Realtime engine only the turns that needed the worker were sent anywhere, so
/// most of what the owner said was in no message list. The `browser` engine
/// sends every utterance to the Converse lane, which records it, so there only
/// a turn left unsent when the conversation ended is added. A final save checks
/// every turn again, which repairs an earlier save whose write failed.
fn spoken(rec: &Value, prev: Option<&Value>, origin: &str) -> Vec<super::history::Beside> {
    let ended = rec["ended_at"].is_i64();
    let browser = rec["engine"] == "browser";
    if browser && !ended {
        return vec![];
    }
    let known: std::collections::HashSet<(i64, &str)> = prev
        .filter(|p| !ended && p["started_at"] == rec["started_at"])
        .and_then(|p| p["turns"].as_array())
        .map(|a| a.iter().filter_map(|t| Some((t["t_ms"].as_i64()?, t["text"].as_str()?))).collect())
        .unwrap_or_default();
    let started = rec["started_at"].as_i64().unwrap_or(0);
    rec["turns"].as_array().into_iter().flatten().filter(|t| t["role"] == "user").filter_map(|t| {
        let (at, text) = (t["t_ms"].as_i64()?, t["text"].as_str()?);
        (!known.contains(&(at, text))).then(|| super::history::Beside {
            ts_ms: started + at,
            text: text.to_string(),
            mtype: "converse",
            origin: origin.to_string(),
            client_meta: json!({"converse": rec["id"]}),
            unless_sent_within_ms: browser.then_some(600_000),
        })
    }).collect()
}

async fn upsert(State(state): State<AppState>, AxPath(worker): AxPath<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "save") {
        return refused;
    }
    if !valid_worker(&worker) {
        return err(StatusCode::BAD_REQUEST, "invalid worker name");
    }
    let id = match body["id"].as_str() {
        Some(s) if valid_id(s) => s.to_string(),
        Some(_) => return err(StatusCode::BAD_REQUEST, "id must be 6-64 of [A-Za-z0-9_-]"),
        None => format!("cv-{}", ulid::Ulid::new().to_string().to_ascii_lowercase()),
    };
    let home = crate::config::amux_home();
    let (days, _) = retention_days(&home);
    let path = store_root(&home).join(&worker).join(format!("{id}.json"));
    let now = now_ms();
    let w = worker.clone();
    let res = tokio::task::spawn_blocking(move || {
        let prev = read_record(&path);
        // A client revision older than the stored one is a late, stale save:
        // keep what is stored rather than roll it back.
        if let (Some(p), Some(rev)) = (prev.as_ref(), body["rev"].as_i64()) {
            if p["rev"].as_i64().is_some_and(|stored| rev < stored) {
                tracing::info!(id = %id, rev, stored = p["rev"].as_i64().unwrap_or(0),
                    verdict = "stale_save_ignored", "[converse] an out-of-order save was ignored");
                return Ok::<_, std::io::Error>((p.clone(), false, None));
            }
        }
        let rec = build_record(&w, &id, &body, prev.as_ref(), now);
        let bytes = serde_json::to_vec_pretty(&rec).map_err(std::io::Error::other)?;
        write_atomic(&path, &bytes)?;
        Ok::<_, std::io::Error>((rec, prev.is_none(), Some(prev)))
    })
    .await;
    match res {
        Ok(Ok((rec, created, saved_over))) => {
            if let Some(prev) = saved_over {
                let origin = headers.get("x-amux-session").and_then(|v| v.to_str().ok()).unwrap_or("").trim();
                // A failure is logged there; the next save, or the final one, tries again.
                let _ = super::history::record_beside(&state, &worker, spoken(&rec, prev.as_ref(), origin)).await;
            }
            if created {
                tracing::info!(worker = %worker, id = %rec["id"].as_str().unwrap_or(""),
                    engine = %rec["engine"].as_str().unwrap_or(""), "[converse] conversation started");
            }
            if rec["ended_at"].is_i64() {
                let u = &rec["usage"];
                let lat = latency_summary(rec["turns"].as_array().map(Vec::as_slice).unwrap_or(&[]));
                tracing::info!(worker = %worker, id = %rec["id"].as_str().unwrap_or(""),
                    engine = %rec["engine"].as_str().unwrap_or(""),
                    duration_ms = rec["duration_ms"].as_i64().unwrap_or(0),
                    audio_in_ms = u["audio_in_ms"].as_i64().unwrap_or(0),
                    audio_out_ms = u["audio_out_ms"].as_i64().unwrap_or(0),
                    input_audio_tokens = u["input_audio_tokens"].as_i64().unwrap_or(0),
                    output_audio_tokens = u["output_audio_tokens"].as_i64().unwrap_or(0),
                    first_audio_median_ms = lat["median_ms"].as_i64().unwrap_or(-1),
                    first_audio_n = lat["n"].as_i64().unwrap_or(0),
                    verdict = "conversation_ended", measured = true, n_considered = 1,
                    "[converse] conversation ended: usage and first-audio latency recorded");
                // Its sidecars close with it. In the background: one still starting is waited for.
                let (w, id) = (worker.clone(), rec["id"].as_str().unwrap_or("").to_string());
                tokio::spawn(async move { super::converse_session::over(&w, &id, "conversation_ended").await });
            } else {
                super::converse_session::touch(&worker);
            }
            log_dictated(&state, &worker, &rec).await;
            if let Some(log) = super::conversations::converse_log_for(&state, &headers, &worker) {
                super::converse_log::from_save(&state, &log, &worker, &rec).await;
            }
            let mut out = decorate(rec, &worker, days, now);
            out["created"] = json!(created);
            Json(out).into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!(worker = %worker, "[converse] could not store conversation: {e}");
            err(StatusCode::INTERNAL_SERVER_ERROR, format!("could not store the conversation: {e}"))
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn audio_files(dir: &Path, id: &str) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_stem().and_then(|s| s.to_str()) == Some(id)
                && p.extension().and_then(|e| e.to_str()) != Some("json")
        })
        .collect()
}

/// The audio a new upload replaces: every file of the conversation except
/// its record and its tool log (`<id>.tools`, converse_tools.rs), which an
/// upload deleted as "old audio" until the desktop e2e caught it. Delete and
/// the retention sweep still remove the tool log with the conversation.
fn previous_audio(dir: &Path, id: &str) -> Vec<PathBuf> {
    audio_files(dir, id).into_iter().filter(|p| p.extension().and_then(|e| e.to_str()) != Some("tools")).collect()
}

#[cfg(test)]
pub(crate) fn previous_audio_for_test(dir: &Path, id: &str) -> Vec<PathBuf> {
    previous_audio(dir, id)
}

#[cfg(test)]
pub(crate) fn audio_files_for_test(dir: &Path, id: &str) -> Vec<PathBuf> {
    audio_files(dir, id)
}

async fn delete_one(State(state): State<AppState>, AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap) -> Response {
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "delete") {
        return refused;
    }
    if !valid_worker(&worker) || !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such conversation");
    }
    let dir = store_root(&crate::config::amux_home()).join(&worker);
    let key = id.clone();
    let removed = tokio::task::spawn_blocking(move || {
        let json_path = dir.join(format!("{key}.json"));
        let mut n = 0usize;
        if std::fs::remove_file(&json_path).is_ok() {
            n += 1;
        }
        for p in audio_files(&dir, &key) {
            if std::fs::remove_file(&p).is_ok() {
                n += 1;
            }
        }
        n
    })
    .await
    .unwrap_or(0);
    if removed == 0 {
        return err(StatusCode::NOT_FOUND, "no such conversation");
    }
    let gone = id.clone();
    if let Err(e) = state.store.write_async(move |c| {
        let n = super::dictation::delete_converse_turns(c, &gone)?;
        Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
    }).await {
        tracing::warn!(worker = %worker, id = %id, error = %e, verdict = "converse_dictation_not_deleted",
            "[converse] the conversation is deleted but its words are still in Dictation history");
    }
    tracing::info!(worker = %worker, id = %id, files = removed, "[converse] conversation deleted");
    Json(json!({"ok": true, "id": id, "files_removed": removed})).into_response()
}

async fn put_audio(
    AxPath((worker, id)): AxPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "audio-put") {
        return refused;
    }
    if !valid_worker(&worker) || !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such conversation");
    }
    if body.is_empty() {
        return err(StatusCode::BAD_REQUEST, "the recording is empty");
    }
    if body.len() > MAX_AUDIO_BYTES {
        return err(StatusCode::PAYLOAD_TOO_LARGE, format!("audio is over {} MB", MAX_AUDIO_BYTES >> 20));
    }
    let sent = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    let ext = ext_for_mime(sent);
    let Some(mime) = audio_mime_for_file(&format!("x.{ext}")) else {
        return err(StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "a recording is audio: send it as audio/webm, audio/ogg, audio/mp4, audio/wav or audio/mpeg");
    };
    let has_worker_voice = headers
        .get("x-converse-worker-voice")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == "1");
    let home = crate::config::amux_home();
    let (days, _) = retention_days(&home);
    let dir = store_root(&home).join(&worker);
    let w = worker.clone();
    let now = now_ms();
    let res = tokio::task::spawn_blocking(move || {
        let json_path = dir.join(format!("{id}.json"));
        let Some(mut rec) = read_record(&json_path) else {
            return Err((StatusCode::NOT_FOUND, "save the conversation before its audio".to_string()));
        };
        for p in previous_audio(&dir, &id) {
            let _ = std::fs::remove_file(p);
        }
        let file = format!("{id}.{ext}");
        write_atomic(&dir.join(&file), &body)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("could not store audio: {e}")))?;
        rec["audio"] = json!({
            "file": file,
            "mime": mime,
            "bytes": body.len(),
            "has_worker_voice": has_worker_voice,
        });
        rec["updated_at"] = json!(now);
        let bytes = serde_json::to_vec_pretty(&rec)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        write_atomic(&json_path, &bytes)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(rec)
    })
    .await;
    match res {
        Ok(Ok(rec)) => {
            tracing::info!(worker = %w, id = %rec["id"].as_str().unwrap_or(""),
                bytes = rec["audio"]["bytes"].as_u64().unwrap_or(0), "[converse] audio stored");
            Json(decorate(rec, &w, days, now)).into_response()
        }
        Ok(Err((s, m))) => err(s, m),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_audio(AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap) -> Response {
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, &worker, "audio-get") {
        return refused;
    }
    if !valid_worker(&worker) || !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such conversation");
    }
    let home = crate::config::amux_home();
    let (days, _) = retention_days(&home);
    let dir = store_root(&home).join(&worker);
    let Some(rec) = read_record(&dir.join(format!("{id}.json"))) else {
        return err(StatusCode::NOT_FOUND, "no such conversation");
    };
    if expires_at(rec["started_at"].as_i64().unwrap_or(0), days) <= now_ms() {
        return err(StatusCode::GONE, "this conversation has expired");
    }
    let Some(file) = rec["audio"]["file"].as_str().filter(|f| !f.contains('/') && !f.contains("..")) else {
        return err(StatusCode::NOT_FOUND, "this conversation has no recorded audio");
    };
    // Served as the type its extension names, whatever the record says: a
    // record stored before 2026-12-24 can carry an uploader's text/html.
    let Some(mime) = audio_mime_for_file(file) else {
        return err(StatusCode::NOT_FOUND, "this conversation has no recorded audio");
    };
    match tokio::fs::read(dir.join(file)).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, mime.to_string()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                (header::CONTENT_SECURITY_POLICY, "sandbox; default-src 'none'".to_string()),
                (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("inline; filename=\"{file}\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => err(StatusCode::NOT_FOUND, format!("audio file missing: {e}")),
    }
}

// ---- retention sweep --------------------------------------------------------

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct SweepReport {
    pub measured: bool,
    pub n_considered: usize,
    pub removed: usize,
    pub files_removed: usize,
    pub bytes_freed: u64,
    pub kept: usize,
    pub unreadable: usize,
    pub retention_days: u32,
    pub verdict: &'static str,
    pub why_unmeasured: Option<String>,
}

/// Delete every conversation past retention under `root`. Pure filesystem, so
/// it is testable against a temp dir with an injected clock.
pub(crate) fn sweep_dir(root: &Path, days: u32, now: i64) -> SweepReport {
    let mut rep = SweepReport { retention_days: days, ..Default::default() };
    let workers = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            rep.measured = true;
            rep.verdict = "no_store";
            return rep;
        }
        Err(e) => {
            rep.verdict = "unmeasured";
            rep.why_unmeasured = Some(format!("could not read {}: {e}", root.display()));
            return rep;
        }
    };
    rep.measured = true;
    let cutoff = std::time::SystemTime::now()
        .checked_sub(Duration::from_millis((i64::from(days) * DAY_MS) as u64));
    for wdir in workers.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let Ok(rd) = std::fs::read_dir(&wdir) else { continue };
        let entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        let mut live_ids = std::collections::HashSet::new();
        for p in entries.iter().filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json")) {
            rep.n_considered += 1;
            let id = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
            let Some(rec) = read_record(p) else {
                rep.unreadable += 1;
                live_ids.insert(id);
                continue;
            };
            if expires_at(rec["started_at"].as_i64().unwrap_or(0), days) > now {
                rep.kept += 1;
                live_ids.insert(id);
                continue;
            }
            let mut freed = 0u64;
            let mut files = 0usize;
            for f in std::iter::once(p.clone()).chain(audio_files(&wdir, &id)) {
                let size = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
                if std::fs::remove_file(&f).is_ok() {
                    freed += size;
                    files += 1;
                }
            }
            rep.removed += 1;
            rep.files_removed += files;
            rep.bytes_freed += freed;
        }
        // Audio whose record is gone (a crash between the two writes) and is
        // itself older than retention.
        for p in entries.iter().filter(|p| {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            ext != "json" && !ext.starts_with("tmp-")
        }) {
            let id = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if live_ids.contains(id) {
                continue;
            }
            let old = match (std::fs::metadata(p).and_then(|m| m.modified()), cutoff) {
                (Ok(m), Some(c)) => m < c,
                _ => false,
            };
            if old {
                let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                if std::fs::remove_file(p).is_ok() {
                    rep.files_removed += 1;
                    rep.bytes_freed += size;
                }
            }
        }
    }
    rep.verdict = if rep.removed > 0 || rep.files_removed > 0 { "removed" } else { "nothing_expired" };
    rep
}

/// One sweep with its log line. The `converse-retention` job and the
/// "Delete expired now" button both come through here, so both are logged.
pub async fn sweep(trigger: &'static str) -> SweepReport {
    let home = crate::config::amux_home();
    let (days, _) = retention_days(&home);
    let root = store_root(&home);
    let now = now_ms();
    let rep = tokio::task::spawn_blocking(move || sweep_dir(&root, days, now))
        .await
        .unwrap_or_else(|e| SweepReport {
            verdict: "unmeasured",
            why_unmeasured: Some(format!("sweep task failed: {e}")),
            retention_days: days,
            ..Default::default()
        });
    if rep.measured {
        tracing::info!(
            verdict = rep.verdict, measured = true, n_considered = rep.n_considered,
            removed = rep.removed, files_removed = rep.files_removed, bytes_freed = rep.bytes_freed,
            kept = rep.kept, unreadable = rep.unreadable, retention_days = days, trigger,
            "[converse] retention sweep verdict={} removed={} of {}", rep.verdict, rep.removed, rep.n_considered
        );
    } else {
        tracing::warn!(
            verdict = rep.verdict, measured = false, trigger,
            why = rep.why_unmeasured.as_deref().unwrap_or(""),
            "[converse] retention sweep could not run"
        );
    }
    rep
}

async fn sweep_now(State(_state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(refused) = super::converse_tools::lane_caller_refusal(&headers, "*", "sweep") {
        return refused;
    }
    let rep = sweep("manual").await;
    let status = if rep.measured { StatusCode::OK } else { StatusCode::INTERNAL_SERVER_ERROR };
    (status, Json(json!(rep))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(dir: &Path, worker: &str, id: &str, started: i64, audio: bool) {
        let wdir = dir.join(worker);
        std::fs::create_dir_all(&wdir).unwrap();
        let mut v = json!({"id": id, "worker": worker, "started_at": started, "turns": []});
        if audio {
            std::fs::write(wdir.join(format!("{id}.webm")), b"abcd").unwrap();
            v["audio"] = json!({"file": format!("{id}.webm"), "mime": "audio/webm", "bytes": 4});
        }
        std::fs::write(wdir.join(format!("{id}.json")), v.to_string()).unwrap();
    }

    #[test]
    fn sweep_removes_only_expired_conversations_and_their_audio() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000i64;
        rec(tmp.path(), "w1", "old-conv-1", now - 31 * DAY_MS, true);
        rec(tmp.path(), "w1", "new-conv-1", now - 2 * DAY_MS, true);
        rec(tmp.path(), "w2", "edge-conv-1", now - 30 * DAY_MS + 1000, false);
        let rep = sweep_dir(tmp.path(), 30, now);
        assert!(rep.measured);
        assert_eq!(rep.n_considered, 3);
        assert_eq!(rep.removed, 1, "{rep:?}");
        assert_eq!(rep.files_removed, 2, "json and audio of the expired one");
        assert_eq!(rep.kept, 2);
        assert_eq!(rep.verdict, "removed");
        assert!(!tmp.path().join("w1/old-conv-1.json").exists());
        assert!(!tmp.path().join("w1/old-conv-1.webm").exists());
        assert!(tmp.path().join("w1/new-conv-1.webm").exists());
        // A second sweep has nothing to do and says so.
        let again = sweep_dir(tmp.path(), 30, now);
        assert_eq!(again.removed, 0);
        assert_eq!(again.verdict, "nothing_expired");
    }

    #[test]
    fn a_missing_store_is_measured_empty_not_unmeasured() {
        let tmp = tempfile::tempdir().unwrap();
        let rep = sweep_dir(&tmp.path().join("nope"), 30, now_ms());
        assert!(rep.measured);
        assert_eq!(rep.n_considered, 0);
        assert_eq!(rep.verdict, "no_store");
    }

    #[test]
    fn expiry_rounds_up_and_listing_hides_expired() {
        assert_eq!(expires_in_days(DAY_MS * 3, DAY_MS * 3 - 1), 1);
        assert_eq!(expires_in_days(DAY_MS * 3, DAY_MS), 2);
        assert_eq!(expires_in_days(DAY_MS, DAY_MS), 0);
        let tmp = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000i64;
        rec(tmp.path(), "w", "old-conv-2", now - 40 * DAY_MS, false);
        rec(tmp.path(), "w", "new-conv-2", now - DAY_MS, true);
        let l = list_dir(&tmp.path().join("w"), "w", 30, now).unwrap();
        assert_eq!(l.n_considered, 2);
        assert_eq!(l.expired, 1);
        assert_eq!(l.rows.len(), 1);
        assert_eq!(l.rows[0]["expires_in_days"], json!(29));
        assert_eq!(
            l.rows[0]["audio"]["url"],
            json!("/api/converse/w/conversations/new-conv-2/audio")
        );
    }

    #[test]
    fn records_are_cleaned_and_server_fields_are_kept() {
        let now = 1_800_000_000_000i64;
        let body = json!({
            "title": "", "engine": "browser", "started_at": now + 99_999,
            "turns": [
                {"role": "you", "text": "  hello there ", "t_ms": 0},
                {"role": "assistant", "text": "hi", "t_ms": 1200},
                {"role": "user", "text": "   ", "t_ms": 1300},
            ],
        });
        let prev = json!({"created_at": 5, "audio": {"file": "x.webm"}});
        let r = build_record("w", "abcdef", &body, Some(&prev), now);
        assert_eq!(r["started_at"], json!(now), "a future start is clamped to now");
        assert_eq!(r["title"], json!("hello there"));
        assert_eq!(r["turns"].as_array().unwrap().len(), 2);
        assert_eq!(r["turns"][0]["role"], json!("user"));
        assert_eq!(r["turns"][1]["role"], json!("worker"));
        assert_eq!(r["created_at"], json!(5));
        assert_eq!(r["audio"]["file"], json!("x.webm"));
        assert_eq!(r["duration_ms"], json!(1200));
    }

    #[test]
    fn the_log_is_kept_apart_from_the_transcript() {
        let body = json!({
            "turns": [
                {"role": "user", "text": "file a card", "t_ms": 100},
                {"role": "system", "text": "Tool amux_call POST /api/board", "t_ms": 900},
                {"role": "worker", "text": "Done.", "t_ms": 2000},
            ],
            "events": [
                {"t_ms": 1500, "kind": "refused", "text": "Refused POST /x (boundary_refused)", "tool": "amux_call", "ok": false, "code": "boundary_refused", "detail": "{\"error\":\"boundary email\"}"},
                {"t_ms": 1000, "kind": "tool<script>", "text": "amux_call: POST /api/board", "call_id": "c1"},
                {"t_ms": 5, "kind": "note", "text": "   "},
            ],
        });
        let r = build_record("w", "abcdef", &body, None, 1_800_000_000_000);
        let roles: Vec<&str> = r["turns"].as_array().unwrap().iter().filter_map(|t| t["role"].as_str()).collect();
        assert_eq!(roles, ["user", "worker"], "the transcript is only what was said");
        let ev = r["events"].as_array().unwrap();
        let kinds: Vec<&str> = ev.iter().filter_map(|e| e["kind"].as_str()).collect();
        assert_eq!(kinds, ["note", "toolscript", "refused"], "ordered by time; a system turn moves to the log; kinds are cleaned");
        assert_eq!(ev[2]["code"], json!("boundary_refused"));
        assert_eq!(ev[2]["ok"], json!(false));
        assert_eq!(ev[1]["call_id"], json!("c1"));
    }

    /// A local stand-in for api.openai.com: answers the mint with a secret,
    /// or with an error that echoes the bearer token, to prove neither path
    /// lets the real key out.
    async fn stub_openai(echo_key_in_error: bool) -> String {
        use axum::routing::post as p;
        let app = axum::Router::new().route("/v1/realtime/client_secrets", p(move |headers: HeaderMap, Json(body): Json<Value>| async move {
            let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            assert_eq!(body["session"]["type"], json!("realtime"));
            assert_eq!(body["session"]["tools"][0]["name"], json!("worker_status"));
            assert!(body["session"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "amux_call"), "{body}");
            if echo_key_in_error {
                (StatusCode::UNAUTHORIZED, Json(json!({"error": {"message": format!("bad credentials {auth}; Incorrect API key provided: sk-proj-********Dv0A.")}})))
            } else {
                (StatusCode::OK, Json(json!({"value": "ek_test_123", "expires_at": 1_800_000_000, "session": {"id": "sess_test"}})))
            }
        }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn the_mint_returns_the_client_secret_and_never_the_api_key() {
        let key = "sk-test-REALKEY-0123456789";
        let body = realtime_session("gpt-realtime-2.1", "marin", "gpt-4o-mini-transcribe", &instructions("w", "Worker: w"));
        let ok = mint(&stub_openai(false).await, key, &body).await.unwrap();
        assert_eq!(ok["client_secret"], json!("ek_test_123"));
        assert!(!ok.to_string().contains(key), "{ok}");
        let (status, msg) = mint(&stub_openai(true).await, key, &body).await.unwrap_err();
        assert_eq!(status, 401);
        assert!(!msg.contains(key), "upstream error must be scrubbed: {msg}");
        assert!(!msg.contains("sk-"), "a masked key echo is scrubbed too: {msg}");
        assert!(msg.contains("[redacted]"));
    }

    #[test]
    fn the_session_is_full_duplex_with_barge_in_and_carries_the_worker_tools() {
        let ctx = worker_context(None, "no-such-worker-xyz");
        assert!(render_facts(&[("a", "x".repeat(CONTEXT_MAX_CHARS * 2))]).chars().count() == CONTEXT_MAX_CHARS);
        assert!(status_line(Some(&("idle".into(), 125.0, true))).contains("idle, waiting for its next message, for 2 minutes"));
        assert!(status_line(Some(&("working".into(), 9.0, false))).contains("too old to trust"));
        assert!(status_line(None).contains("has not reported"));
        assert_eq!(stable_fact("Status: idle, for 2 minutes."), stable_fact("Status: idle, for 9 minutes."));
        assert_ne!(stable_fact("Status: idle, for 2 minutes."), stable_fact("Status: working on a turn, for 2 minutes."));
        assert_eq!(stable_fact("[3 hours ago] fix it | [1 days ago] ship"), "[] fix it | [] ship");
        assert_eq!(ago(1_000_000_000_000, 1_000_000_000_000 - 3_600_000), "1 hours ago");
        assert_eq!(ago(1_000_000_000_000, 1_000_000_000 - 30), "30 seconds ago", "a seconds timestamp reads as seconds");
        assert!(ctx.contains("No amux worker by this name exists"));
        assert!(ctx.chars().count() <= CONTEXT_MAX_CHARS);
        let s = realtime_session("m", "v", "t", &instructions("no-such-worker-xyz", &ctx));
        let names: Vec<&str> = s["session"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        let mut want: Vec<String> = ["worker_status", "tell_worker", "worker_files", "message_worker", "read_terminal", "worker_board", "worker_sidecar", "read_more"].map(String::from).to_vec();
        want.extend(super::super::discover::tool_defs().as_array().unwrap().iter().map(|d| format!("amux_{}", d["name"].as_str().unwrap())));
        assert_eq!(names, want);
        assert!(names.contains(&"amux_call"));
        for t in s["session"]["tools"].as_array().unwrap() {
            assert_eq!(t["type"], json!("function"), "{t}");
            assert!(t["description"].as_str().unwrap().chars().count() <= 240, "compact for voice: {t}");
            assert_eq!(t["parameters"]["type"], json!("object"), "{t}");
        }
        let td = &s["session"]["audio"]["input"]["turn_detection"];
        assert_eq!(td["type"], json!("semantic_vad"), "no push to talk: the server detects turns, by meaning");
        assert_eq!(td["interrupt_response"], json!(true), "barge-in: speech cancels the reply");
        assert_eq!(td["create_response"], json!(true));
        assert_eq!(s["session"]["audio"]["input"]["noise_reduction"]["type"], json!("near_field"));
        let ins = s["session"]["instructions"].as_str().unwrap();
        assert!(ins.contains("worker_files") && ins.contains("message_worker") && ins.contains("tell_worker") && ins.contains("amux_call"));
        assert!(!ins.contains("ask_worker") && !ins.contains("ask_chat"), "no sidecar agent between the voice and the worker");
        assert!(ins.contains("[no-such-worker-xyz replied]"), "the voice knows a reply comes back later");
        assert!(ins.contains("worker_status") && ins.contains("[live update]"), "the prompt says how it stays current");
        let resumed = instructions_resumed("w", "Worker: w", &"x".repeat(RESUME_MAX_CHARS * 2));
        assert!(resumed.contains("has resumed"));
        assert!(resumed.chars().count() <= instructions("w", "Worker: w").chars().count() + RESUME_MAX_CHARS + 200);
        assert_eq!(instructions_resumed("w", "c", "  "), instructions("w", "c"));
        assert_eq!(ws_url("https://api.openai.com/v1", "gpt-realtime-2.1"), "wss://api.openai.com/v1/realtime?model=gpt-realtime-2.1");
        assert_eq!(ws_url("http://127.0.0.1:9/v1", "m"), "ws://127.0.0.1:9/v1/realtime?model=m");
        assert_eq!(latency_summary(&[json!({"first_audio_ms": 900}), json!({}), json!({"first_audio_ms": 300})]),
            json!({"n": 2, "median_ms": 900, "max_ms": 900}));
    }

    #[test]
    fn settings_have_defaults_validate_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let d = settings(home, "w1");
        assert_eq!(d, json!({"voice": DEFAULT_VOICE, "personality": "default", "idle_minutes": DEFAULT_IDLE_MINUTES}));
        let cur = serde_json::Map::new();
        let next = patch_settings(&cur, &json!({"voice": "cedar", "personality": "casual", "idle_minutes": 0})).unwrap();
        std::fs::create_dir_all(home.join("converse-settings")).unwrap();
        write_atomic(&settings_path(home, "w1"), serde_json::to_string(&Value::Object(next.clone())).unwrap().as_bytes()).unwrap();
        assert_eq!(settings(home, "w1"), json!({"voice": "cedar", "personality": "casual", "idle_minutes": 0.0}), "0 means never");
        assert_eq!(settings(home, "w2")["voice"], json!(DEFAULT_VOICE), "one worker's settings are its own");
        let back = patch_settings(&next, &json!({"voice": null})).unwrap();
        assert!(!back.contains_key("voice") && back.contains_key("personality"), "null returns a key to its default");
        assert!(patch_settings(&cur, &json!({"voice": "robot"})).unwrap_err().contains("voice must be"));
        assert!(patch_settings(&cur, &json!({"idle_minutes": -1})).is_err());
        assert!(patch_settings(&cur, &json!({"idle_minutes": 999})).is_err());
        assert!(patch_settings(&cur, &json!({"personality": "grumpy"})).is_err());
        assert!(patch_settings(&cur, &json!({"color": "red"})).unwrap_err().contains("no setting"));
        assert!(patch_settings(&cur, &json!([1])).is_err());
        // The personality reaches the instructions as their tone.
        assert!(instructions_with("w", "c", "casual").contains("Relaxed and friendly"));
        assert!(instructions_with("w", "c", "nonsense").contains(PERSONALITIES[0].2), "an unknown personality is the default");
        assert_eq!(instructions("w", "c"), instructions_with("w", "c", "default"));
    }

    /// Owner, 2026-12-18: "including peak output, what it's working on, and any waiting or blocked state".
    #[test]
    fn the_voice_is_told_what_holds_the_worker_up_its_screen_and_who_it_can_message() {
        let q = json!({"question": "Deploy now?", "options": [{"label": "Yes"}, {"label": "Not yet"}]});
        let line = waiting_line(Some(&q));
        assert!(line.contains("WAITING") && line.contains("Deploy now?") && line.contains("1. Yes; 2. Not yet"), "{line}");
        assert_ne!(stable_fact(&line), stable_fact(&waiting_line(None)), "answering it is a change the voice is told of");

        let rows: String = (0..60).map(|i| format!("line {i} {}\n", "x".repeat(60))).collect();
        let shown = screen_line(Some(&rows));
        assert!(shown.contains("line 59") && !shown.contains("line 10 "), "the newest lines are the ones kept");
        assert!(shown.chars().count() <= SCREEN_CHARS + 60);
        // Put together here, so the file holds nothing shaped like a key.
        let key = format!("sk-{}-api03-abcdefghijklmnopqrstuvwxyz0123456789", "ant");
        assert!(!screen_line(Some(&format!("export K={key}"))).contains("abcdefghijklmnop"), "a secret on screen is masked");

        let few = [("amux".to_string(), "Runs the app".to_string()), ("qa".to_string(), String::new())];
        assert_eq!(reach_line(&few), "Workers it may message: amux (Runs the app); qa.");
        let many: Vec<_> = (0..200).map(|i| (format!("worker-number-{i}"), "does a thing".to_string())).collect();
        let line = reach_line(&many);
        assert!(line.contains("more (amux_discover") && line.chars().count() < 1100, "{line}");
        assert_eq!(reach_line(&[]), "Workers it may message: none.");
    }

    #[test]
    fn search_matches_turns_events_and_tool_calls() {
        let rec = json!({"title": "", "turns": [{"role": "user", "text": "Deploy the Billing service please"}],
                         "events": [{"text": "Done board add", "detail": "{\"title\":\"Rotate keys\"}"}]});
        let w = |q: &str| q.split_whitespace().map(|x| x.to_lowercase()).collect::<Vec<_>>();
        assert_eq!(match_conversation(&rec, &[], &w("billing deploy")).unwrap().0, "turn", "every word, any order, any case");
        assert_eq!(match_conversation(&rec, &[], &w("rotate keys")).unwrap().0, "event");
        let tools = vec![json!({"name": "amux_call", "arguments": {"path": "/api/schedules"}})];
        assert_eq!(match_conversation(&rec, &tools, &w("schedules")).unwrap().0, "tool");
        assert!(match_conversation(&rec, &tools, &w("billing nothere")).is_none());
        let long = json!({"turns": [{"text": format!("{}ÄÖ needle tail", "é".repeat(300))}]});
        let (_, snip) = match_conversation(&long, &[], &w("needle")).unwrap();
        assert!(snip.starts_with("...") && snip.contains("needle"), "a snippet around the hit, safe on multibyte text: {snip}");
    }

    #[test]
    fn names_are_validated() {
        assert!(valid_worker("amux-frustrations"));
        assert!(valid_worker("w@chat"));
        assert!(!valid_worker("../etc"));
        assert!(!valid_worker("a/b"));
        assert!(!valid_worker(""));
        assert!(valid_id("cv-123456"));
        assert!(!valid_id("short"));
        assert!(!valid_id("has.dot.inside"));
        assert_eq!(ext_for_mime("audio/webm;codecs=opus"), "webm");
        assert_eq!(ext_for_mime("audio/mp4"), "m4a");
    }
}

/// Independent exploit tests and controls for the converse caller, audio-type and body-limit fixes,
/// written by a checker given the findings and the pre-fix code only (mixpeek-security, 2026-12-24).
#[cfg(test)]
#[path = "converse_sec_indep_tests.rs"]
mod converse_sec_indep_tests;
