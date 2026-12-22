//! Work: a raw terminal for one piece of work (Home, the Work side).
//!
//! Owner, 2026-12-22: "spin up the terminal, do the work then never think about
//! it again and it doesnt use any resources ... no schedulers, directories tied
//! to it, descriptions, board, no coordination. but i can export it + context to
//! a worker (or promote it to a worker anytime)".
//!
//! No new primitive (A1): it is an isolated worker (the raw CLI, A9) carrying
//! `CC_WORK=1`. It runs in a scratch folder of its own, is left out of the
//! Workers list, and is archived once it has sat idle at a prompt
//! (`board_drive::retire_intent_workers`), which ends its processes and keeps
//! its conversation. The owner's next send wakes it (`session_verbs::send_post`).
//!
//! - `POST /api/work {text?, yolo?, dir?}`: start one, already working on `text`, in
//!   `dir` or a scratch folder of its own. A
//!   person, an MCP client or a worker may; a worker's is the owner's to read.
//! - `GET  /api/work`: every one, newest first.
//! - `GET  /api/work/{name}`: its state, its last answer and `tail` of the conversation.
//! - `PATCH /api/work/{name} {title}`: rename it (the owner's); its folder stays.
//! - `POST /api/work/{name}/send {text}`: say more; it wakes if it had shut down.
//! - `POST /api/work/{name}/promote`: make it an ordinary worker.
//! - `POST /api/work/{name}/export {worker?, note?}`: write its conversation to
//!   a file and, when a worker is named, send that worker the file.

use super::{outcome_plan, session_verbs as sv, AppState};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

pub(crate) const WORK_KEY: &str = "CC_WORK";
pub(crate) const TITLE_KEY: &str = "CC_WORK_TITLE";
/// Minutes a Work terminal sits idle before it shuts down; scoped, 0 keeps it up.
pub(crate) const IDLE_MINUTES_KEY: &str = "AMUX_WORK_IDLE_MINUTES";
pub(crate) const IDLE_MINUTES_DEFAULT: f64 = 10.0;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/work", get(list).post(start))
        .route("/api/work/{name}", get(read).patch(rename))
        .route("/api/work/{name}/send", post(send))
        .route("/api/work/{name}/promote", post(promote))
        .route("/api/work/{name}/export", post(export))
}

fn refuse(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

pub(crate) fn is_work(name: &str) -> bool {
    sv::env_flag_on(sv::parse_env(name).get(WORK_KEY))
}

/// The words of a request that say what it is about.
fn telling_words(text: &str) -> Vec<&str> {
    const SMALL: &[&str] = &["a", "an", "and", "are", "at", "be", "can", "could", "do", "for", "from", "go", "i", "if", "im", "in", "is", "it", "its", "me",
        "my", "of", "on", "or", "please", "should", "so", "tell", "that", "the", "their", "them", "this", "through", "thru", "to", "u", "up", "we", "what",
        "with", "you", "your", "all"];
    let words: Vec<&str> = text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let telling: Vec<&str> = words.iter().copied().filter(|w| !SMALL.contains(&w.to_lowercase().as_str())).collect();
    if telling.is_empty() { words } else { telling }
}

/// The worker and folder name: the title's words, two at most.
fn slug_of(title: &str) -> String {
    let s = title.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).take(2).collect::<Vec<_>>().join("-");
    if s.is_empty() { "terminal".into() } else { s.chars().take(40).collect() }
}

/// Four letters and digits that are not misread for each other, always starting with a letter.
fn short_code() -> String {
    const A: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let r = ulid::Ulid::new().random().to_le_bytes();
    r[..4].iter().enumerate().map(|(i, b)| A[*b as usize % if i == 0 { 23 } else { A.len() }] as char).collect()
}

fn title_of(text: &str) -> String {
    if text.trim().is_empty() {
        return BLANK_TITLE.into();
    }
    let words = telling_words(text);
    let mut c = words.iter().take(2).copied().collect::<Vec<_>>().join(" ");
    if c.is_empty() {
        return BLANK_TITLE.into();
    }
    c[..1].make_ascii_uppercase();
    c
}

/// A model's name for a task, held to two plain words; None when it is not a name.
pub(crate) fn two_words(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let words: Vec<String> = line.split_whitespace().map(|w| w.chars().filter(|c| c.is_alphanumeric() || *c == '-').collect::<String>())
        .filter(|w| !w.is_empty()).collect();
    if words.is_empty() || words.len() > 4 {
        return None;   // a sentence is an answer, not a name
    }
    Some(words[..words.len().min(2)].join(" ").chars().take(40).collect())
}

/// The model was slow or the terminal was blank: name it when it answers. Its
/// folder keeps the name it was made with.
fn name_later(name: &str, text: &str) {
    if cfg!(test) || text.trim().is_empty() {
        return;
    }
    let (name, text) = (name.to_string(), text.to_string());
    let given = sv::parse_env(&name).get(TITLE_KEY).unwrap_or("").to_string();
    tokio::spawn(async move {
        if let Some(title) = sv::name_for_task(&text, std::time::Duration::from_secs(60)).await {
            // Renamed meanwhile: what the owner typed stays.
            if is_work(&name) && sv::parse_env(&name).get(TITLE_KEY).unwrap_or("") == given {
                sv::set_work_title(&name, &title);
            }
        }
    });
}

const REQUEST_KEY: &str = "CC_WORK_REQUEST";

fn started_by_request(request: &str) -> Option<(String, String)> {
    if request.is_empty() {
        return None;
    }
    std::fs::read_dir(crate::config::amux_home().join("sessions")).ok()?.flatten().find_map(|e| {
        let file = e.file_name().to_string_lossy().into_owned();
        let name = file.strip_suffix(".env")?;
        let env = sv::parse_env(name);
        (env.get(REQUEST_KEY) == Some(request)).then(|| (name.to_string(), env.get(TITLE_KEY).unwrap_or("").to_string()))
    })
}

const BLANK_TITLE: &str = "Terminal";

/// The first message into a blank terminal is what it is about.
pub(crate) fn title_if_blank(name: &str, text: &str) {
    if is_work(name) && sv::parse_env(name).get(TITLE_KEY) == Some(BLANK_TITLE) {
        sv::set_work_title(name, &title_of(text));
        name_later(name, text);
    }
}

/// The engine picked for it; empty is the fleet default.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Engine {
    pub provider: String,
    pub model: String,
}

impl Engine {
    fn from_body(body: &Value) -> Self {
        let s = |k: &str| body[k].as_str().unwrap_or("").trim().to_string();
        Engine { provider: s("provider").to_ascii_lowercase(), model: s("model") }
    }
}

fn create_body(name: &str, title: &str, text: &str, yolo: bool, dir: &str, engine: &Engine) -> Value {
    let mut b = json!({"name": name, "dir": dir, "prompt": text, "isolated": true, "chat": false, "tags": [],
        "yolo": yolo, "worktree": false, "retire_when_done": true, "work_title": title});
    if !engine.provider.is_empty() {
        b["provider"] = json!(engine.provider);
    }
    if !engine.model.is_empty() {
        b["model"] = json!(engine.model);
    }
    b
}

/// The folder the owner picked for a new terminal or chat: absolute, there, and
/// one amux may open. `Ok(None)` when none was picked.
pub(crate) fn picked_dir(body: &Value) -> Result<Option<String>, String> {
    let raw = body["dir"].as_str().unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let p = super::fs::expanduser(raw);
    let why = if !p.is_absolute() {
        "is not a full path"
    } else if !super::fs::is_path_allowed(&p) {
        "is not a folder amux may open"
    } else if !p.is_dir() {
        "is not a folder on this machine"
    } else {
        return Ok(Some(p.to_string_lossy().into_owned()));
    };
    tracing::warn!(dir = raw, why, measured = true, n_considered = 1, verdict = "home_start_dir_refused", "a start named a folder it cannot run in");
    Err(format!("{raw} {why}"))
}

fn scratch_dir(name: &str) -> std::path::PathBuf {
    crate::config::amux_home().join("work").join(name)
}

async fn start(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let text = body["text"].as_str().unwrap_or("").trim().to_string();
    // A retry of a start whose answer was lost names the terminal it made.
    let request: String = body["request_id"].as_str().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(64).collect();
    static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one_at_a_time = STARTING.lock().await;
    if let Some((name, title)) = started_by_request(&request) {
        tracing::info!(session = %name, measured = true, n_considered = 1, verdict = "work_start_repeated", "a repeated start was answered with the terminal it already made");
        return Json(json!({"ok": true, "name": name, "title": title, "repeated": true})).into_response();
    }
    let picked = match picked_dir(&body) {
        Ok(d) => d,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, e),
    };
    let taken = outcome_plan::taken_names(&crate::config::amux_home());
    // Named from what it is about, folder and all: "u-go-thru" was the first
    // words of "Can u go thru all the wt- folders" (owner, 2026-12-22).
    // The words name it at once and the model's name follows: waiting for the
    // model cost 2.4 s before anything had started.
    let title = title_of(&text);
    let base = if text.is_empty() { "terminal".to_string() } else { slug_of(&title) };
    // The id, folder and tmux session are never reused: a short code follows the words
    // ("speech-to-7k2f"), so an old terminal's folder, conversation or history is never
    // taken for a new one's (owner, 2026-12-22). The title shows without it.
    let name = outcome_plan::unique(&format!("{base}-{}", short_code()), &taken);
    let in_picked = picked.is_some();
    let dir = picked.unwrap_or_else(|| scratch_dir(&name).to_string_lossy().into_owned());
    let engine = Engine::from_body(&body);
    let made = super::sessions_legacy::create_session_legacy(State(state), headers,
        Some(Json(create_body(&name, &title, &text, body["yolo"].as_bool().unwrap_or(false), &dir, &engine)))).await;
    if !made.status().is_success() {
        return made;
    }
    name_later(&name, &text);
    if !request.is_empty() {
        sv::set_env_key(&name, REQUEST_KEY, &request);
    }
    tracing::info!(session = %name, provider = %engine.provider, model = %engine.model, in_picked_dir = in_picked, measured = true, n_considered = 1, verdict = "work_started", "a Work terminal was started");
    (StatusCode::CREATED, Json(json!({"ok": true, "name": name, "title": title}))).into_response()
}

/// A worker reads only what it started: a Work terminal is isolated (A9). A
/// caller that gives no name reads only once the server has verified a person.
fn may_read(headers: &HeaderMap, env: &sv::EnvFile) -> bool {
    match headers.get("x-amux-session").and_then(|v| v.to_str().ok()) {
        Some(w) if !w.starts_with("member:") => env.get("CC_SPAWNED_BY") == Some(w),
        _ => is_person(headers),
    }
}

/// The owner or a member the server VERIFIED (`chat_worker::chat_caller`). A
/// missing session header proves nothing: any program on this Mac can leave its
/// name off, and these routes read the owner's work and speak as the owner.
fn is_person(headers: &HeaderMap) -> bool {
    super::chat_worker::chat_caller(headers, "work").is_person()
}

fn refuse_unless_person(headers: &HeaderMap, what: &'static str, why: &str) -> Option<Response> {
    if is_person(headers) {
        return None;
    }
    tracing::warn!(what, measured = true, n_considered = 1, verdict = "work_refused_not_a_person",
        "a Work request carried no proof that a person made it");
    Some(refuse(StatusCode::FORBIDDEN, why))
}

/// What the terminal's own lifecycle hook last said, and when (unix seconds):
/// a raw CLI sends no amux report, only this.
pub(crate) fn last_event(state: &AppState, name: &str) -> Option<(&'static str, f64)> {
    let conn = state.store.read().ok()?;
    let v = super::native_status::history(&conn, name).into_iter().next()?;
    Some((state_of(v["event"].as_str().unwrap_or("")), v["event_ts"].as_f64()?))
}

/// When a Work terminal's last turn ended, from its lifecycle events, newest
/// first: the newest `Stop`, not the exit that follows ten idle minutes later.
pub(crate) fn turn_ended_at(events: &[Value]) -> Option<f64> {
    let at = |v: &Value| v["event_ts"].as_f64();
    events.iter().find(|v| v["event"] == "Stop").and_then(at).or_else(|| {
        events.iter().find(|v| state_of(v["event"].as_str().unwrap_or("")) == "ready").and_then(at)
    })
}

fn state_of(event: &str) -> &'static str {
    match event {
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "SubagentStart" | "SubagentStop" | "PreCompact" => "working",
        "PermissionRequest" | "Notification" => "waiting",
        _ => "ready",
    }
}

/// The status Workers shows, from the same signals, in this API's words.
fn worker_status(status: &str, background: bool) -> Option<&'static str> {
    match status {
        "active" => Some("working"),
        "waiting" | "blocked" => Some("waiting"),
        "starting" => Some("starting"),
        "idle" if background => Some("working"),
        "idle" => Some("ready"),
        _ => None,
    }
}

/// This terminal's detached lands still on their way to main (owner,
/// 2026-12-23: "set and forget"; docs/design/set-and-forget-landing.md).
/// `amux land --detach` writes ~/.amux/locks/detached/<pid> with the lane on
/// line 1 and removes it when the land ends, landed or refused. A file whose
/// pid is gone is a land that died, so it is not counted.
pub(crate) fn landing_count(home: &std::path::Path, name: &str) -> usize {
    let Ok(rd) = std::fs::read_dir(home.join("locks").join("detached")) else { return 0 };
    rd.flatten()
        .filter(|e| {
            let Some(pid) = e.file_name().to_str().and_then(|f| f.parse::<i32>().ok()) else { return false };
            let lane = std::fs::read_to_string(e.path()).ok().and_then(|t| t.lines().next().map(|l| l.trim().to_string()));
            lane.as_deref() == Some(name) && crate::runtime_jobs::shell_detached::pid_alive(pid)
        })
        .count()
}

/// The row's status with its lands counted: a terminal that has nothing left
/// to do but whose work is still being landed reads `landing`, never
/// `finished` or `ready`, so `finished` means nothing of it is on its way.
fn with_landing(status: &'static str, landing: usize) -> &'static str {
    match status {
        "finished" | "ready" if landing > 0 => "landing",
        s => s,
    }
}

fn row(state: &AppState, name: &str, env: &sv::EnvFile, signals: Option<&super::sessions_legacy::FleetSignals>) -> Value {
    let event = last_event(state, name);
    let running = signals.map(|s| s.agent_running(&format!("amux-{name}")));
    let seen = signals.filter(|_| running == Some(true)).and_then(|s| {
        let (status, ex) = s.derive_status_explain(name, true);
        worker_status(&status, crate::runtime_jobs::board_drive::explain_has_background_work(&ex))
    });
    let asleep = running != Some(true) && sv::env_flag_on(env.get("CC_ARCHIVED"));
    // Only Claude Code sends the lifecycle events that say a new one is up.
    let claude = sv::provider_of(env) == "claude";
    let status = match event {
        _ if asleep => "finished",
        Some(e) => seen.unwrap_or(e.0),
        None if claude => "starting",
        None => seen.unwrap_or("starting"),
    };
    let landing = landing_count(&crate::config::amux_home(), name);
    let status = with_landing(status, landing);
    json!({"name": name, "title": env.get(TITLE_KEY).unwrap_or(""), "status": status, "asleep": asleep, "landing": landing,
        "started_by": env.get("CC_SPAWNED_BY"), "last_event_at": event.map(|e| e.1), "url": format!("/#peek={name}")})
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let dir = crate::config::amux_home().join("sessions");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Json(json!({"work": [], "measured": false, "n_considered": 0, "why_unmeasured": format!("cannot read {}", dir.display())})).into_response();
    };
    let signals = sv::boundary_signals(&state, None).await;
    let mut n = 0;
    let mut rows: Vec<(std::time::SystemTime, Value)> = vec![];
    for e in rd.flatten() {
        let file = e.file_name().to_string_lossy().into_owned();
        let Some(name) = file.strip_suffix(".env") else { continue };
        n += 1;
        let env = sv::parse_env(name);
        if sv::env_flag_on(env.get(WORK_KEY)) && may_read(&headers, &env) {
            rows.push((e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), row(&state, name, &env, signals.as_ref())));
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    let n_landing: u64 = rows.iter().map(|r| r.1["landing"].as_u64().unwrap_or(0)).sum();
    Json(json!({"work": rows.into_iter().map(|r| r.1).collect::<Vec<_>>(), "measured": true, "n_considered": n,
        "n_landing": n_landing})).into_response()
}

async fn read(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let env = sv::parse_env(&name);
    if !sv::env_flag_on(env.get(WORK_KEY)) || !may_read(&headers, &env) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let tail: usize = q.get("tail").and_then(|t| t.parse().ok()).unwrap_or(4000).min(200_000);
    let text = sv::plain_transcript(&name).await;
    let skip = text.chars().count().saturating_sub(tail);
    let signals = sv::boundary_signals(&state, Some(&name)).await;
    let mut v = row(&state, &name, &env, signals.as_ref());
    v["conversation"] = json!(text.chars().skip(skip).collect::<String>());
    v["truncated"] = json!(skip > 0);
    Json(v).into_response()
}

async fn send(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let text = body["text"].as_str().unwrap_or("").trim();
    if text.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "text is required");
    }
    // The ordinary send, with the caller's own headers: its gates decide.
    sv::send_post(&state, &name, &headers, &json!({"text": text, "record_history": true})).await
}

/// Make it an ordinary worker. Its conversation is kept: isolation is cleared
/// through the worker's own config route, which records the live conversation.
/// A title as typed, held to one line an env file can carry.
pub(crate) fn typed_title(raw: &str) -> String {
    raw.chars().map(|c| if c.is_control() || matches!(c, '"' | '`' | '$' | '\\') { ' ' } else { c }).collect::<String>()
        .split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect::<String>().trim_end().to_string()
}

async fn rename(headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    if headers.contains_key("x-amux-session") {
        return refuse(StatusCode::FORBIDDEN, "renaming a Work terminal is the owner's call");
    }
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let title = typed_title(body["title"].as_str().unwrap_or(""));
    if title.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "a title needs at least one letter");
    }
    if !sv::set_work_title(&name, &title) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the title could not be saved");
    }
    tracing::info!(session = %name, measured = true, n_considered = 1, verdict = "work_renamed", "the owner renamed a Work terminal");
    Json(json!({"ok": true, "name": name, "title": title})).into_response()
}

async fn promote(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    if let Some(r) = refuse_unless_person(&headers, "promote", "promoting a Work terminal is the owner's call") {
        return r;
    }
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let cleared = sv::config_patch(&state, &name, &json!({"isolated": false})).await;
    if !cleared.status().is_success() {
        return cleared;
    }
    if let Err(e) = sv::work_to_worker(&name) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let applied = sv::apply_promotion(&state, &name).await;
    tracing::info!(session = %name, applied, measured = true, n_considered = 1, verdict = "work_promoted",
        "a Work terminal became a worker");
    Json(json!({"ok": true, "name": name, "applied": applied, "message": match applied {
        "after_turn" => format!("{name} is a worker now. It is mid-turn, so it joins the others when you restart it."),
        "failed" => format!("{name} is a worker now, but it did not start. Start it from Workers."),
        _ => format!("{name} is a worker now."),
    }})).into_response()
}

async fn export(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    if let Some(r) = refuse_unless_person(&headers, "export", "exporting a Work terminal is the owner's call") {
        return r;
    }
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let text = sv::plain_transcript(&name).await;
    if text.trim().is_empty() {
        return refuse(StatusCode::CONFLICT, "there is no conversation to export yet");
    }
    let title = sv::parse_env(&name).get(TITLE_KEY).unwrap_or("Terminal").to_string();
    let dir = scratch_dir(&name);
    let path = dir.join(format!("{name}-context.md"));
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, format!("# {title}\n\n{text}\n"))) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("could not write {}: {e}", path.display()));
    }
    let shown = path.to_string_lossy().into_owned();
    let to = body["worker"].as_str().unwrap_or("").trim();
    if !to.is_empty() {
        if let Err(e) = super::conversations::owner_send_direct(&state, to, &export_message(&title, &shown, body["note"].as_str().unwrap_or(""))).await {
            return refuse(StatusCode::BAD_GATEWAY, format!("saved to {shown}, but {to} did not get it: {e}"));
        }
    }
    tracing::info!(session = %name, to, bytes = text.len(), measured = true, n_considered = 1, verdict = "work_exported",
        "a Work terminal's conversation was exported");
    Json(json!({"ok": true, "path": shown, "sent_to": to})).into_response()
}

fn export_message(title: &str, path: &str, note: &str) -> String {
    let note = note.trim();
    let ask = if note.is_empty() { "Take it from here." } else { note };
    format!("{ask}\n\nI started this in a terminal (\"{title}\"). The whole conversation is in @{path}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::human_proof::{test_override, Mode, OWNER_PROOF_HEADER};

    fn owner() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(OWNER_PROOF_HEADER, "1".parse().unwrap());
        h
    }

    #[tokio::test]
    async fn a_caller_that_proves_nobody_reads_promotes_and_exports_nothing() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        let _o = test_override::set(Mode::Report, true);
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("w.env"), "CC_WORK=\"1\"\nCC_ISOLATED=\"1\"\nCC_SPAWNED_BY=\"boss\"\n").unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let named = |n: &str| { let mut h = HeaderMap::new(); h.insert("x-amux-session", n.parse().unwrap()); h };
        let q = || Query(std::collections::HashMap::new());
        for h in [HeaderMap::new(), named("someone"), named("member:fake@x.com")] {
            assert_eq!(promote(State(st.clone()), h.clone(), Path("w".into())).await.status(), StatusCode::FORBIDDEN, "promote {h:?}");
            assert_eq!(export(State(st.clone()), h.clone(), Path("w".into()), Json(json!({"worker": "boss"}))).await.status(), StatusCode::FORBIDDEN, "export {h:?}");
            assert_eq!(read(State(st.clone()), h.clone(), Path("w".into()), q()).await.status(), StatusCode::NOT_FOUND, "read {h:?}");
            let l = list(State(st.clone()), h.clone()).await;
            let l: Value = serde_json::from_slice(&axum::body::to_bytes(l.into_body(), 1 << 20).await.unwrap()).unwrap();
            assert_eq!(l["work"], json!([]), "list {h:?}");
        }
        assert!(is_work("w"), "nothing was promoted");
        // The owner, and the worker that started it, still can.
        assert_eq!(read(State(st.clone()), owner(), Path("w".into()), q()).await.status(), StatusCode::OK);
        assert_eq!(read(State(st.clone()), named("boss"), Path("w".into()), q()).await.status(), StatusCode::OK);
    }

    #[test]
    fn a_work_terminal_is_a_raw_isolated_cli_with_nothing_tied_to_it() {
        let b = create_body("fix-nav", "Fix nav", "fix the nav", true, "/h/work/fix-nav", &Engine::default());
        assert_eq!(b["isolated"], true, "no harness, no coordination");
        assert_eq!(b["tags"], json!([]), "no groups");
        assert_eq!(b["retire_when_done"], true, "it ends by itself");
        assert_eq!(b["prompt"], "fix the nav", "what was typed, unchanged");
        assert!(b.get("desc").is_none(), "no description");
    }

    #[tokio::test]
    async fn a_start_in_a_missing_folder_is_refused_and_makes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let r = start(State(st), HeaderMap::new(), Json(json!({"text": "tidy up", "dir": "/no/such/folder/here"}))).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let n = std::fs::read_dir(home.path().join("sessions")).unwrap().count();
        assert_eq!(n, 0, "no terminal was made");
    }

    #[test]
    fn a_title_is_safe_in_an_env_file_and_a_blank_terminal_has_one() {
        assert_eq!(title_of("  "), "Terminal");
        assert_eq!(title_of("say \"hi\" to $USER"), "Say hi", "no quote or $ reaches the env file");
    }

    #[tokio::test]
    async fn a_start_repeated_after_a_lost_answer_makes_one_terminal() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let go = |id: &str| start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "tidy up", "request_id": id})));
        assert_eq!(go("r-1").await.status(), StatusCode::CREATED);
        assert_eq!(go("r-1").await.status(), StatusCode::OK, "the same request answers with the same terminal");
        assert_eq!(go("r-2").await.status(), StatusCode::CREATED, "the same words sent again are a new one");
        let n = std::fs::read_dir(home.path().join("sessions")).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "env")).count();
        assert_eq!(n, 2);
    }

    #[test]
    fn a_name_is_two_words_at_most_and_the_folder_has_the_same_ones() {
        assert_eq!(two_words("\"Worktree cleanup.\"\n").as_deref(), Some("Worktree cleanup"));
        assert_eq!(two_words("Old worktree cleanup").as_deref(), Some("Old worktree"));
        assert_eq!(two_words("Sure, I will look through the folders now"), None, "a sentence is not a name");
        assert_eq!(two_words(" \n"), None);
        assert_eq!(slug_of("Worktree cleanup"), "worktree-cleanup");
        assert_eq!(slug_of("日本語"), "terminal");
        assert_eq!(title_of("Can u go thru all the wt- folders in /Dev"), "Wt folders", "with no model, its telling words");
        assert_eq!(slug_of(&title_of("Can u go thru all the wt- folders")), "wt-folders");
        assert_eq!(title_of("do it"), "Do it");
    }

    #[test]
    fn a_terminal_with_a_land_in_flight_reads_landing_until_it_ends() {
        let home = tempfile::tempdir().unwrap();
        let d = home.path().join("locks").join("detached");
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(landing_count(home.path(), "fix-it-ab12"), 0, "no detached dir entries: nothing landing");
        let me = std::process::id();
        std::fs::write(d.join(me.to_string()), "fix-it-ab12\n/tmp/log\n/tmp/tree\n").unwrap();
        std::fs::write(d.join(format!("{me}.requeue")), "fix-it-ab12\n").unwrap();
        std::fs::write(d.join("2147483000"), "fix-it-ab12\n").unwrap(); // a land whose process is gone
        std::fs::write(d.join("1"), "someone-else\n").unwrap();
        assert_eq!(landing_count(home.path(), "fix-it-ab12"), 1, "only the live land of this terminal counts");
        assert_eq!(with_landing("finished", 1), "landing", "a retired terminal with a land in flight is not finished");
        assert_eq!(with_landing("ready", 1), "landing");
        assert_eq!(with_landing("working", 1), "working", "a terminal still working says so");
        assert_eq!(with_landing("finished", 0), "finished", "finished once nothing is on its way");
        std::fs::remove_file(d.join(me.to_string())).unwrap();
        assert_eq!(landing_count(home.path(), "fix-it-ab12"), 0, "the land ended: nothing landing");
    }

    #[test]
    fn a_raw_terminals_state_is_read_from_its_own_events() {
        assert_eq!(state_of("SessionStart"), "ready");
        assert_eq!(state_of("UserPromptSubmit"), "working");
        assert_eq!(state_of("PostToolUse"), "working", "between tools it is still working");
        assert_eq!(state_of("PermissionRequest"), "waiting");
        assert_eq!(state_of("Stop"), "ready");
    }

    #[test]
    fn a_turn_ended_at_its_stop_not_at_the_exit_after_it() {
        let ev = |e: &str, t: f64| json!({"event": e, "event_ts": t});
        assert_eq!(turn_ended_at(&[ev("SessionEnd", 900.0), ev("Stop", 300.0), ev("UserPromptSubmit", 100.0), ev("Stop", 50.0)]), Some(300.0));
        assert_eq!(turn_ended_at(&[ev("SessionEnd", 900.0), ev("PostToolUse", 300.0)]), Some(900.0), "killed mid-turn: when it exited");
        assert_eq!(turn_ended_at(&[ev("PreToolUse", 300.0)]), None);
    }

    #[test]
    fn the_first_message_names_a_blank_terminal_and_only_that() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("b.env"), "CC_WORK=\"1\"\nCC_WORK_TITLE=\"Terminal\"\n").unwrap();
        title_if_blank("b", "convert the video");
        assert_eq!(sv::parse_env("b").get(TITLE_KEY), Some("Convert video"));
        title_if_blank("b", "now something else");
        assert_eq!(sv::parse_env("b").get(TITLE_KEY), Some("Convert video"));
    }

    #[test]
    fn the_picked_engine_reaches_the_create_and_none_means_the_default() {
        let b = create_body("x", "X", "", false, "/h/work/x", &Engine::default());
        assert!(b.get("provider").is_none() && b.get("model").is_none());
        let e = Engine::from_body(&json!({"provider": " Codex ", "model": " gpt-6.3-astra "}));
        let b = create_body("x", "X", "", false, "/h/work/x", &e);
        assert_eq!((b["provider"].as_str(), b["model"].as_str()), (Some("codex"), Some("gpt-6.3-astra")));
    }

    #[tokio::test]
    async fn a_terminal_starts_in_the_folder_picked_and_a_bad_one_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path().to_string_lossy().into_owned();
        let st = super::super::standing_approvals::tests::test_state();
        let r = start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "rename the photos", "dir": dir}))).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(sv::parse_env(v["name"].as_str().unwrap()).get("CC_DIR"), Some(dir.as_str()));
        let envs = || std::fs::read_dir(home.path().join("sessions")).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "env")).count();
        let before = envs();
        for bad in ["not/absolute", "/no/such/folder/here", "~/.ssh"] {
            let r = start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "sort the notes", "dir": bad}))).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
        }
        assert_eq!(envs(), before, "a refused start makes nothing");
        assert_eq!(picked_dir(&json!({"dir": "  "})), Ok(None));
    }

    #[test]
    fn an_export_leads_with_the_owners_note_and_names_the_file() {
        let m = export_message("Fix nav", "/h/x.md", "Land this");
        assert!(m.starts_with("Land this\n"), "{m}");
        assert!(m.contains("@/h/x.md"), "{m}");
        assert!(export_message("Fix nav", "/h/x.md", " ").starts_with("Take it from here."));
    }

    #[tokio::test]
    async fn starting_work_writes_an_isolated_flagged_worker_and_promoting_clears_it() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let r = start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "rename the photos"}))).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        let name = v["name"].as_str().unwrap().to_string();
        assert!(is_work(&name) && sv::session_is_isolated(&name));
        assert_eq!(sv::parse_env(&name).get(TITLE_KEY), Some("Rename photos"));
        let code = name.strip_prefix("rename-photos-").expect("the id is the words and a code");
        assert!(code.len() == 4 && code.starts_with(|c: char| c.is_ascii_lowercase()), "{name}");
        assert!(sv::parse_env(&name).get_or("CC_DIR", "").ends_with(&name), "the folder is the id");
        let again = start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "rename the photos"}))).await;
        let again: Value = serde_json::from_slice(&axum::body::to_bytes(again.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_ne!(again["name"], v["name"], "the same words never share an id or a folder");
        assert_eq!(sv::parse_env(&name).get("CC_TAGS"), None);

        let mut peer = HeaderMap::new();
        peer.insert("x-amux-session", "someone".parse().unwrap());
        let body = |r: Response| async { serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap() };
        let mine = body(list(State(st.clone()), owner()).await).await;
        assert!(mine["work"].as_array().unwrap().iter().any(|w| w["name"] == name.as_str()), "{mine}");
        assert_eq!(mine["measured"], true);
        let theirs = body(list(State(st.clone()), peer.clone()).await).await;
        assert_eq!(theirs["work"], json!([]), "a worker does not see terminals it did not start");
        assert_eq!(read(State(st.clone()), peer.clone(), Path(name.clone()), Query(Default::default())).await.status(), StatusCode::NOT_FOUND);
        let r = rename(peer.clone(), Path(name.clone()), Json(json!({"title": "Mine"}))).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert_eq!(rename(HeaderMap::new(), Path(name.clone()), Json(json!({"title": " \n"}))).await.status(), StatusCode::BAD_REQUEST);
        let r = body(rename(HeaderMap::new(), Path(name.clone()), Json(json!({"title": " Trip \"photos\"\n2026 $(x) "}))).await).await;
        assert_eq!(r["title"], "Trip photos 2026 (x)");
        assert_eq!(sv::parse_env(&name).get(TITLE_KEY), Some("Trip photos 2026 (x)"), "saved, and safe in an env file");
        assert_eq!(rename(HeaderMap::new(), Path("nobody".into()), Json(json!({"title": "x"}))).await.status(), StatusCode::NOT_FOUND);
        sv::set_work_title(&name, "Rename photos");
        let r = promote(State(st.clone()), peer, Path(name.clone())).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert!(is_work(&name));

        let r = promote(State(st), owner(), Path(name.clone())).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(!is_work(&name) && !sv::session_is_isolated(&name));
        let env = sv::parse_env(&name);
        assert_eq!(env.get(crate::runtime_jobs::board_drive::RETIRE_WHEN_DONE_KEY), None, "a worker is not shut down on idle");
        assert_eq!(env.get("CC_DESC"), Some("Rename photos"), "routing can tell what it is for");
    }

    #[tokio::test]
    async fn shutting_down_keeps_it_wakeable_and_an_empty_one_exports_nothing() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let wd = home.path().join("work/zz-w");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::write(sessions.join("zz-w.env"), format!(
            "CC_DIR=\"{}\"\nCC_ISOLATED=\"1\"\nCC_WORK=\"1\"\nCC_WORK_TITLE=\"Fix nav\"\n",
            wd.display())).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let (ok, why) = sv::archive_session(&st, "zz-w").await;
        assert!(ok, "{why}");
        assert_eq!(sv::parse_env("zz-w").get("CC_ARCHIVED"), Some("1"));
        assert!(is_work("zz-w"), "still a Work terminal, so the next send wakes it");
        let r = export(State(st), owner(), Path("zz-w".into()), Json(json!({}))).await;
        assert_eq!(r.status(), StatusCode::CONFLICT, "nothing was said, so there is nothing to export");
    }
}
