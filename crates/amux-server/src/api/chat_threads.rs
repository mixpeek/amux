//! Chat sessions: the Chat tab's conversations, which are not workers
//! (owner, 2026-12-20, MSG-159186; design in docs/design/chat-sessions.md).
//!
//! A chat session is a lane of the chat turn engine (`chat_worker.rs`) keyed
//! `<id>@thread`. `@` is refused in a worker name, so the key can never be a
//! worker, and nothing that lists workers reads the folder these live in. Its
//! turns, queue, streaming, interrupt and restart recovery are the engine's;
//! this module owns the record (title, pin, archive, provider, model, where it
//! was pushed), the routes the Chat tab uses, and who may use them.
//!
//! Store: one JSON file per chat, `<amux home>/chat/threads/<id>.json`, holding
//! the record and the engine's own `chat_*` keys (its `load_meta`/`update_meta`
//! for a thread key read and write this file). Messages are `session_events`
//! rows of type `chat.message` under the key, like every chat lane.
//!
//! Routes (owner only; a lane caller is refused unless the chat is shared, and
//! then it may only read):
//!   GET    /api/chats                 list; `?q=` keeps chats whose title or messages hold every word,
//!                                     `?archived=1` lists archived ones
//!   POST   /api/chats                 {title?, provider?, model?, dir?} -> create; `dir` is the folder its
//!                                     turns run in, fixed for its life (default: the neutral chat folder)
//!   GET    /api/chats/{id}            one record
//!   PATCH  /api/chats/{id}            {title?, pinned?, archived?, shared?, provider?, model?}
//!   DELETE /api/chats/{id}            the record, its messages and its transcript file
//!   POST   /api/chats/{id}/push       {worker} | {new_worker: {name, dir?}}, with an optional note
//! and, through the engine, `/api/sessions/<id>@thread/{send,chat,chat/stream,chat/interrupt}`.
//!
//! Verdicts: chat_thread_created, chat_thread_updated, chat_thread_deleted,
//! chat_thread_send, chat_thread_turn_completed, chat_thread_turn_failed,
//! chat_thread_pushed, chat_thread_push_failed, chat_thread_refused,
//! chat_thread_write_failed.

use super::chat_worker::{thread_id, thread_key, CHAT_EVENT};
use super::session_verbs::{self as sv, home, meta_str, SendOrigin};
use super::worker_exec::Dispatch;
use super::AppState;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Mutex;

/// One writer at a time for every chat record (the engine and the routes both write).
static LOCK: Mutex<()> = Mutex::new(());

/// The record keys a reader sees. Everything else in the file is the engine's.
const RECORD_KEYS: &[&str] = &["title", "pinned", "archived", "shared", "provider", "model", "dir", "created", "updated", "preview", "turns", "pushes"];

fn dir() -> PathBuf {
    home().join("chat").join("threads")
}
fn record_path(id: &str) -> PathBuf {
    dir().join(format!("{id}.json"))
}
fn transcript_path(id: &str) -> PathBuf {
    dir().join(format!("{id}.md"))
}

/// Where a chat's turns run unless the owner picked a folder for it: one neutral
/// folder, never a checkout.
pub(crate) fn work_dir() -> PathBuf {
    home().join("chat").join("home")
}

/// A chat id: a lowercase ULID.
pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 26 && id.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}

pub(crate) fn exists(id: &str) -> bool {
    valid_id(id) && record_path(id).is_file()
}

/// The whole file: record and engine state.
pub(crate) fn load(id: &str) -> Map<String, Value> {
    if !valid_id(id) {
        return Map::new();
    }
    std::fs::read_to_string(record_path(id))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Remove a file that may not exist; any other failure is logged.
fn remove_quietly(path: &std::path::Path, what: &str) {
    if let Err(e) = std::fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), error = %e, what, measured = true, n_considered = 1,
                verdict = "chat_thread_remove_failed", "a chat file could not be removed");
        }
    }
}

fn write(id: &str, m: &Map<String, Value>) -> bool {
    let path = record_path(id);
    let tmp = path.with_extension(format!("json.{}.tmp", ulid::Ulid::new()));
    let body = serde_json::to_string_pretty(&Value::Object(m.clone())).unwrap_or_default();
    let wrote = std::fs::create_dir_all(dir()).and_then(|_| std::fs::write(&tmp, body)).and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(e) = wrote {
        remove_quietly(&tmp, "record temp file");
        tracing::warn!(chat = id, error = %e, measured = true, n_considered = 1, verdict = "chat_thread_write_failed",
            "a chat's record could not be written");
        return false;
    }
    true
}

/// Merge `updates` into a chat's file. A deleted chat is not brought back by
/// a late engine write (a turn that finishes after the delete).
pub(crate) fn update(id: &str, updates: &[(&str, Value)]) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !exists(id) {
        return;
    }
    let mut m = load(id);
    for (k, v) in updates {
        m.insert((*k).to_string(), v.clone());
    }
    write(id, &m);
}

fn seen_ids(m: &Map<String, Value>) -> Vec<String> {
    m.get("chat_seen_msg_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// Record `msg_id` as delivered before the send, under the lock, so two
/// concurrent sends (an outbox retry overlapping a new send) neither drop
/// each other's id nor both deliver the same one. False: already recorded.
fn claim_msg_id(id: &str, msg_id: &str) -> bool {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = load(id);
    let mut keep = seen_ids(&m);
    if keep.iter().any(|x| x == msg_id) {
        return false;
    }
    keep.push(msg_id.to_string());
    let start = keep.len().saturating_sub(64);
    m.insert("chat_seen_msg_ids".into(), json!(keep[start..]));
    write(id, &m);
    true
}

/// Undo a claim whose send failed, so a retry of that message can go through.
fn release_msg_id(id: &str, msg_id: &str) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !exists(id) {
        return;
    }
    let mut m = load(id);
    let keep: Vec<String> = seen_ids(&m).into_iter().filter(|x| x != msg_id).collect();
    m.insert("chat_seen_msg_ids".into(), json!(keep));
    write(id, &m);
}

/// Every chat's lane key, for boot recovery.
pub(crate) fn keys() -> Vec<String> {
    std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(str::to_string))
        .filter(|id| valid_id(id))
        .map(|id| thread_key(&id))
        .collect()
}

fn provider_of(m: &Map<String, Value>) -> String {
    let p = meta_str(m, "provider").trim().to_lowercase();
    if p == "codex" { p } else { "claude".into() }
}

/// The model a chat answers on: its own, or the owner's default for its provider.
fn model_of(m: &Map<String, Value>) -> String {
    let own = meta_str(m, "model").trim().to_string();
    if own.is_empty() { sv::default_model_for_provider(&provider_of(m)) } else { own }
}

/// The folder the owner picked when the chat started; empty for the neutral one.
fn picked_dir_of(m: &Map<String, Value>) -> String {
    meta_str(m, "dir").trim().to_string()
}

/// A chat's engine settings: its folder, its provider and model, and
/// any flags the owner set for every chat (`AMUX_CHAT_THREAD_FLAGS`, global scope).
pub(crate) fn thread_env(id: &str) -> sv::EnvFile {
    let m = load(id);
    let mut env = sv::EnvFile::default();
    let picked = picked_dir_of(&m);
    if picked.is_empty() {
        env.set("CC_DIR", &work_dir().to_string_lossy());
    } else {
        env.set("CC_DIR", &picked);
    }
    env.set("CC_PROVIDER", &provider_of(&m));
    let extra = sv::scoped_setting_in(&home(), "", "AMUX_CHAT_THREAD_FLAGS").unwrap_or_default();
    let model = model_of(&m);
    let flags = format!("{} --model {}", extra.trim(), model.trim()).trim().to_string();
    env.set("CC_FLAGS", &flags);
    env.set("CC_WORKER_TYPE", amux_core::worker_type::WorkerTypeId::CHAT);
    env
}

/// A chat's launch flags with its tool access. Nobody can answer a permission
/// prompt in a headless turn, so a tool that would ask is refused: a chat could not
/// search the web while the owner's workers did (owner, 2026-12-22: "Chat should be
/// able to do tool calls"). It follows the same default new workers do; looking
/// something up on the web is allowed either way, like Read. A permission mode set
/// in `AMUX_CHAT_THREAD_FLAGS` wins over the default.
pub(crate) fn tool_flags(flags: &str, yolo_default: bool) -> String {
    let set = |f: &str| flags.split_whitespace().any(|t| t == f || t.starts_with(&format!("{f}=")));
    let mut out = format!("{flags} --allowedTools WebSearch,WebFetch");
    if yolo_default && !set("--permission-mode") {
        // One for each CLI; each turn's builder takes its own.
        for f in ["--dangerously-skip-permissions", "--yolo"] {
            if !set(f) {
                out.push(' ');
                out.push_str(f);
            }
        }
    }
    out.trim().to_string()
}

/// How an answer looks to the owner, said to every chat: the page draws the rest
/// from plain Markdown (docs/design/chat-rich-answers.md).
pub(crate) const RICH_ANSWERS: &str = "the owner sees Markdown drawn richly. Compare things in a table. \
Link what you cite with its title as the words (GitHub, Gmail, Drive and web links show their source). \
Name a file you made or found by its full path: it becomes a card that opens. Give code its language; a mermaid block is drawn as a diagram.";

/// What a chat is told on a fresh conversation, before the owner's words.
pub(crate) fn turn_prompt(id: &str, fresh: bool, text: &str) -> String {
    if !fresh {
        return text.to_string();
    }
    let picked = picked_dir_of(&load(id));
    let place = if picked.is_empty() { "you run in a neutral folder".to_string() } else { format!("you run in {picked}, the folder the owner picked for this chat") };
    let uploads = home().join("uploads");
    format!(
        "[amux chat] You are a conversation in amux's Chat tab, talking with the owner. You are not a worker: \
no board of your own, no schedule; {place}.\n\
- amux: the `amux` CLI is on your PATH and reaches the owner's board, files, memory (`amux memory`), schedules, \
messages, calendar, CRM, groups and environment. `amux help` lists its verbs.\n\
- workers: `@name` in the owner's message names an amux worker. Read it with `amux peek name` (`amux workers` lists \
them). Send to a worker only when the owner asks you to.\n\
- files: files the owner attaches are saved under {} and their paths appear in the message; read them.\n\
- accuracy: state a fact only from something you read this turn and name its source.\n\
- form: {RICH_ANSWERS}\n\n{text}",
        uploads.display()
    )
}

/// A turn ended: keep the list's order, preview and title current.
pub(crate) fn turn_finished(id: &str, msg: &Value, error: Option<&str>) {
    let m = load(id);
    let text = msg["text"].as_str().unwrap_or("");
    let preview: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
    let turns = m.get("turns").and_then(Value::as_i64).unwrap_or(0) + 1;
    let mut up = vec![("updated", json!(crate::config::now_f64())), ("turns", json!(turns))];
    if !preview.is_empty() {
        up.push(("preview", json!(preview)));
    }
    update(id, &up);
    match error {
        None => tracing::info!(chat = id, turns, chars = text.len(), measured = true, n_considered = 1,
            verdict = "chat_thread_turn_completed", "a chat's turn completed"),
        Some(e) => tracing::warn!(chat = id, turns, error = %e, measured = true, n_considered = 1,
            verdict = "chat_thread_turn_failed", "a chat's turn failed"),
    }
}

// ---------------------------------------------------------------------------
// Who may use a chat.
// ---------------------------------------------------------------------------

fn caller(headers: &HeaderMap) -> String {
    headers
        .get("x-amux-session")
        .or_else(|| headers.get("x-amux-worker"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// The owner, as the server verified it (security review unit 59): the owner
/// bearer or the sign-in door's proof, or a verified member. A request with no
/// session header is NOT the owner: a chat runs commands, so absence proves nothing.
fn is_owner(headers: &HeaderMap) -> bool {
    super::chat_worker::chat_caller(headers, "chat_thread").is_person()
}

fn refused(headers: &HeaderMap, chat: &str, what: &str) -> Response {
    let c = caller(headers);
    tracing::warn!(chat, caller = %c, what, measured = true, n_considered = 1, verdict = "chat_thread_refused",
        "a lane tried to use the owner's chat");
    (StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "chat_owner_only",
        "error": "chats are the owner's; a worker may read one only when the owner shares it"}))).into_response()
}

/// Whether `name` is a Chat-tab chat the owner shared with workers to read.
pub(crate) fn shared_thread(name: &str) -> bool {
    thread_id(name).is_some_and(|id| load(id).get("shared").and_then(Value::as_bool).unwrap_or(false))
}

/// The engine's lane routes ask this for a thread key. `write` is a send or an
/// interrupt, which only the owner makes; a read is allowed for a shared chat.
pub(crate) fn refuse_lane(name: &str, headers: &HeaderMap, write: bool) -> Option<Response> {
    let id = thread_id(name)?;
    // Sharing is with workers, so a shared read still has to prove which one is
    // reading (security review unit 59): no proof reads nothing, shared or not.
    match super::chat_worker::chat_caller(headers, "chat_thread") {
        c if c.is_person() => return None,
        super::chat_worker::ChatCaller::Lane(_) if !write && shared_thread(name) => return None,
        _ => {}
    }
    Some(refused(headers, id, if write { "write" } else { "read" }))
}

// ---------------------------------------------------------------------------
// The record a reader sees.
// ---------------------------------------------------------------------------

fn view(id: &str, m: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    out.insert("key".into(), json!(thread_key(id)));
    for k in RECORD_KEYS {
        if let Some(v) = m.get(*k) {
            out.insert((*k).to_string(), v.clone());
        }
    }
    out.insert("provider".into(), json!(provider_of(m)));
    out.insert("model".into(), json!(model_of(m)));
    out.insert("created_by".into(), super::attribution::made_by(m.get("created_by").unwrap_or(&Value::Null), "", ""));
    out.insert("model_is_default".into(), json!(meta_str(m, "model").trim().is_empty()));
    out.insert("dir".into(), json!(Some(picked_dir_of(m)).filter(|d| !d.is_empty()).unwrap_or_else(|| work_dir().to_string_lossy().into_owned())));
    out.insert("dir_is_default".into(), json!(picked_dir_of(m).is_empty()));
    for k in ["pinned", "archived", "shared"] {
        out.entry(k).or_insert(json!(false));
    }
    out.entry("pushes").or_insert(json!([]));
    out.insert("busy".into(), json!(super::chat_worker::lane_busy(&thread_key(id))));
    Value::Object(out)
}

fn all() -> Vec<(String, Map<String, Value>)> {
    keys().into_iter().filter_map(|k| thread_id(&k).map(str::to_string)).map(|id| {
        let m = load(&id);
        (id, m)
    }).collect()
}

fn ts(m: &Map<String, Value>, k: &str) -> f64 {
    m.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

fn bad(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({"ok": false, "error": msg}))).into_response()
}

#[derive(serde::Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    archived: Option<String>,
}

/// Chats whose messages hold every word, with the first matching line.
fn message_hits(state: &AppState, words: &[String]) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Ok(conn) = state.store.read() else { return out };
    let Ok(mut st) = conn.prepare(
        "SELECT session, data FROM session_events WHERE type=?1 AND session LIKE '%@thread' ORDER BY id DESC LIMIT 20000",
    ) else {
        return out;
    };
    let rows = st.query_map(rusqlite::params![CHAT_EVENT], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)));
    let Ok(rows) = rows else { return out };
    let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (session, data) in rows.flatten() {
        let Some(id) = thread_id(&session).map(str::to_string) else { continue };
        let text = data.and_then(|d| serde_json::from_str::<Value>(&d).ok())
            .and_then(|v| v["text"].as_str().map(str::to_string)).unwrap_or_default();
        let e = seen.entry(id).or_default();
        e.push('\n');
        e.push_str(&text);
    }
    for (id, text) in seen {
        let low = text.to_lowercase();
        if words.iter().all(|w| low.contains(w.as_str())) {
            let line = text.lines().find(|l| l.to_lowercase().contains(words[0].as_str())).unwrap_or("");
            out.insert(id, line.trim().chars().take(160).collect());
        }
    }
    out
}

pub async fn list(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<ListQuery>) -> Response {
    if !is_owner(&headers) {
        return refused(&headers, "", "list");
    }
    let archived = matches!(q.archived.as_deref(), Some("1" | "true"));
    let words: Vec<String> = q.q.as_deref().unwrap_or("").split_whitespace().map(str::to_lowercase).collect();
    let hits = if words.is_empty() {
        Default::default()
    } else {
        let st = state.clone();
        let w = words.clone();
        tokio::task::spawn_blocking(move || message_hits(&st, &w)).await.unwrap_or_default()
    };
    let rows = all();
    let n_considered = rows.len();
    let mut keep: Vec<(String, Map<String, Value>, Option<String>)> = rows
        .into_iter()
        .filter(|(_, m)| m.get("archived").and_then(Value::as_bool).unwrap_or(false) == archived)
        .filter_map(|(id, m)| {
            if words.is_empty() {
                return Some((id, m, None));
            }
            let title = meta_str(&m, "title").to_lowercase();
            if words.iter().all(|w| title.contains(w.as_str())) {
                return Some((id, m, Some("title".to_string())));
            }
            hits.get(&id).map(|line| (id.clone(), m, Some(line.clone())))
        })
        .collect();
    // Pinned first, then the most recently active.
    keep.sort_by(|a, b| {
        let pa = a.1.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        let pb = b.1.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        pb.cmp(&pa).then(ts(&b.1, "updated").partial_cmp(&ts(&a.1, "updated")).unwrap_or(std::cmp::Ordering::Equal))
    });
    let chats: Vec<Value> = keep
        .iter()
        .map(|(id, m, hit)| {
            let mut v = view(id, m);
            if let Some(h) = hit {
                v["match"] = json!(h);
            }
            v
        })
        .collect();
    Json(json!({"chats": chats, "measured": true, "n_considered": n_considered, "q": q.q.unwrap_or_default()})).into_response()
}

fn clean_title(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect()
}

pub async fn create(headers: HeaderMap, body: Option<Json<Value>>) -> Response {
    if !is_owner(&headers) {
        return refused(&headers, "", "create");
    }
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let id = ulid::Ulid::new().to_string().to_lowercase();
    let now = crate::config::now_f64();
    let mut m = Map::new();
    m.insert("title".into(), json!(clean_title(body["title"].as_str().unwrap_or(""))));
    let provider = body["provider"].as_str().unwrap_or("").trim().to_lowercase();
    if provider == "codex" {
        m.insert("provider".into(), json!("codex"));
    }
    if let Some(model) = body["model"].as_str().map(str::trim).filter(|s| !s.is_empty() && valid_model(s)) {
        m.insert("model".into(), json!(model));
    }
    match super::work::picked_dir(&body) {
        Ok(Some(d)) => {
            m.insert("dir".into(), json!(d));
        }
        Ok(None) => {}
        Err(e) => return bad(StatusCode::BAD_REQUEST, &e),
    }
    m.insert("created".into(), json!(now));
    m.insert("updated".into(), json!(now));
    let made = super::attribution::origin();
    m.insert("created_by".into(), made.clone());
    {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !write(&id, &m) {
            return bad(StatusCode::INTERNAL_SERVER_ERROR, "could not save the chat");
        }
    }
    if let Some(store) = super::crm_email::store() {
        super::attribution::note(&store, "chat", &id, "created", made["by"].as_str().unwrap_or(""), None).await;
    }
    if let Err(e) = std::fs::create_dir_all(work_dir()) {
        // The turn creates it again before it runs; say so here in case it cannot.
        tracing::warn!(chat = %id, error = %e, measured = true, n_considered = 1, verdict = "chat_thread_workdir_failed",
            "the chats' working folder could not be created");
    }
    tracing::info!(chat = %id, provider = %provider_of(&m), model = %model_of(&m), measured = true, n_considered = 1,
        verdict = "chat_thread_created", "a chat was created");
    (StatusCode::CREATED, Json(view(&id, &m))).into_response()
}

/// A model name a turn can carry as one argument.
fn valid_model(s: &str) -> bool {
    s.len() <= 80 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'[' | b']' | b':' | b'/'))
}

pub async fn get_one(AxPath(id): AxPath<String>, headers: HeaderMap) -> Response {
    if !exists(&id) {
        return bad(StatusCode::NOT_FOUND, "no such chat");
    }
    if let Some(r) = refuse_lane(&thread_key(&id), &headers, false) {
        return r;
    }
    Json(view(&id, &load(&id))).into_response()
}

pub async fn patch(AxPath(id): AxPath<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !exists(&id) {
        return bad(StatusCode::NOT_FOUND, "no such chat");
    }
    if !is_owner(&headers) {
        return refused(&headers, &id, "patch");
    }
    let mut up: Vec<(&str, Value)> = Vec::new();
    if let Some(t) = body["title"].as_str() {
        up.push(("title", json!(clean_title(t))));
    }
    for k in ["pinned", "archived", "shared"] {
        if let Some(b) = body[k].as_bool() {
            up.push((k, json!(b)));
        }
    }
    if let Some(p) = body["provider"].as_str() {
        // A new provider starts a new conversation: the other CLI cannot resume it.
        up.push(("provider", json!(if p.trim().eq_ignore_ascii_case("codex") { "codex" } else { "claude" })));
        up.push(("chat_conversation_id", json!("")));
        up.push(("cc_conversation_id", json!("")));
        up.push(("chat_codex_thread", json!("")));
    }
    if let Some(model) = body["model"].as_str() {
        let model = model.trim();
        if !model.is_empty() && !valid_model(model) {
            return bad(StatusCode::BAD_REQUEST, "not a model name");
        }
        up.push(("model", json!(model)));
    }
    if up.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "nothing to change");
    }
    let fields: Vec<&str> = up.iter().map(|(k, _)| *k).collect();
    tracing::info!(chat = %id, fields = %fields.join(","), measured = true, n_considered = 1,
        verdict = "chat_thread_updated", "a chat was changed");
    update(&id, &up);
    Json(view(&id, &load(&id))).into_response()
}

pub async fn delete(State(state): State<AppState>, AxPath(id): AxPath<String>, headers: HeaderMap) -> Response {
    if !exists(&id) {
        return bad(StatusCode::NOT_FOUND, "no such chat");
    }
    if !is_owner(&headers) {
        return refused(&headers, &id, "delete");
    }
    let key = thread_key(&id);
    super::chat_worker::stop_lane(&key);
    {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        remove_quietly(&record_path(&id), "record");
        remove_quietly(&transcript_path(&id), "transcript");
    }
    let k = key.clone();
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = count.clone();
    let wrote = state
        .store
        .write_async(move |c| {
            let gone = c.execute("DELETE FROM session_events WHERE session=?1", rusqlite::params![k])?;
            n.store(gone, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::db::WriteOutcome { applied: gone > 0, events: vec![] })
        })
        .await;
    if let Err(e) = &wrote {
        tracing::warn!(chat = %id, error = %e, measured = false, n_considered = 0, verdict = "chat_thread_write_failed",
            "a deleted chat's messages could not be removed");
    }
    let removed = count.load(std::sync::atomic::Ordering::SeqCst);
    tracing::info!(chat = %id, removed, measured = true, n_considered = removed, verdict = "chat_thread_deleted",
        "a chat and its messages were deleted");
    Json(json!({"ok": true, "removed_messages": removed})).into_response()
}

// ---------------------------------------------------------------------------
// @worker mentions: inject worker context into chat thread messages.
// ---------------------------------------------------------------------------

async fn expand_worker_mentions(state: &AppState, text: &str) -> String {
    let workers = super::mention_grants::mentioned_workers(text, "", |n| {
        sv::valid_session_name(n) && sv::env_path(n).is_file()
    });
    if workers.is_empty() {
        return text.to_string();
    }
    let mut blocks = Vec::new();
    for name in &workers {
        let block = worker_context_block(state, name).await;
        if !block.is_empty() {
            blocks.push(block);
        }
    }
    if blocks.is_empty() {
        return text.to_string();
    }
    let n = workers.len();
    tracing::info!(workers = ?workers, n, measured = true, n_considered = n,
        verdict = "chat_thread_mention_expanded",
        "expanded worker mentions in a chat thread message");
    format!("{text}\n\n[amux: the owner mentioned {n} worker(s) in this message. \
Their current state follows so you can reference it.]\n\n{}", blocks.join("\n\n"))
}

async fn worker_context_block(state: &AppState, name: &str) -> String {
    let meta = sv::load_meta(name);
    let status = sv::meta_str(&meta, "status");
    let desc = sv::meta_str(&meta, "desc");
    let dir = sv::meta_str(&meta, "dir");
    let model = sv::meta_str(&meta, "active_model");

    let mut parts = vec![format!("### @{name}")];

    let mut info = vec![format!("Status: {}", if status.is_empty() { "unknown" } else { &status })];
    if !desc.is_empty() {
        info.push(format!("Description: {desc}"));
    }
    if !model.is_empty() {
        info.push(format!("Model: {model}"));
    }
    if !dir.is_empty() {
        info.push(format!("Directory: {dir}"));
    }
    parts.push(info.join("\n"));

    let st = state.clone();
    let n = name.to_string();
    if let Ok(board_items) = tokio::task::spawn_blocking(move || {
        worker_board_items(&st, &n)
    }).await {
        if !board_items.is_empty() {
            parts.push(format!("Board cards (doing/todo):\n{board_items}"));
        }
    }

    let peek = sv::tmux_capture(name, 30).await;
    let trimmed = peek.lines()
        .rev()
        .skip_while(|l| l.trim().is_empty())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    if !trimmed.is_empty() {
        let capped = if trimmed.len() > 3000 {
            let mut end = 3000;
            while end > 0 && !trimmed.is_char_boundary(end) { end -= 1; }
            &trimmed[..end]
        } else {
            &trimmed
        };
        parts.push(format!("Recent output (last 30 lines):\n```\n{capped}\n```"));
    }

    parts.join("\n")
}

fn worker_board_items(state: &AppState, name: &str) -> String {
    let Ok(conn) = state.store.read() else { return String::new() };
    let mut st = match conn.prepare(
        "SELECT id, title, status FROM board WHERE session=?1 AND status IN ('doing','todo') AND archived=0 ORDER BY CASE status WHEN 'doing' THEN 0 ELSE 1 END, updated DESC LIMIT 5"
    ) {
        Ok(s) => s,
        Err(_) => return String::new(),
    };
    let rows: Vec<(String, String, String)> = st.query_map(rusqlite::params![name], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    }).ok().into_iter().flatten().flatten().collect();
    rows.iter().map(|(id, title, status)| format!("- [{status}] {id}: {title}")).collect::<Vec<_>>().join("\n")
}

// ---------------------------------------------------------------------------
// Send: `/api/sessions/<id>@thread/send`, the composer's normal outbox path.
// ---------------------------------------------------------------------------

pub(crate) async fn session_route(
    state: &AppState,
    key: &str,
    is_post: bool,
    action: &str,
    receipt_msg_id: Option<&str>,
    body: &Value,
    headers: &HeaderMap,
) -> Response {
    let Some(id) = thread_id(key).map(str::to_string) else {
        return bad(StatusCode::BAD_REQUEST, "not a chat");
    };
    if !exists(&id) {
        return bad(StatusCode::NOT_FOUND, "no such chat");
    }
    if action != "send" {
        return (StatusCode::NOT_FOUND, Json(json!({"ok": false,
            "error": format!("{key} is a chat, not a worker; use /api/chats/{id}")}))).into_response();
    }
    if !is_owner(headers) {
        return refused(headers, &id, "send");
    }
    let seen: Vec<String> = seen_ids(&load(&id));
    if !is_post {
        let mid = receipt_msg_id.unwrap_or("").trim();
        return if !mid.is_empty() && seen.iter().any(|m| m == mid) {
            (StatusCode::OK, Json(json!({"ok": true, "accepted": true, "msg_id": mid, "id": format!("chat:{mid}")}))).into_response()
        } else {
            (StatusCode::NOT_FOUND, Json(json!({"ok": false, "accepted": false, "msg_id": mid}))).into_response()
        };
    }
    let msg_id: String = body["msg_id"].as_str().unwrap_or("").trim().chars().take(64).collect();
    let raw_text = body["text"].as_str().unwrap_or("").to_string();
    if raw_text.trim().is_empty() {
        return bad(StatusCode::BAD_REQUEST, "empty message");
    }
    let text = expand_worker_mentions(state, &raw_text).await;
    if !msg_id.is_empty() && !claim_msg_id(&id, &msg_id) {
        tracing::info!(chat = %id, msg_id = %msg_id, measured = true, n_considered = 1, verdict = "chat_thread_send_deduped",
            "a send whose msg_id was already delivered or in flight was not delivered again");
        return (StatusCode::OK, Json(json!({"ok": true, "msg_id": msg_id, "message": "already delivered", "deduped": true}))).into_response();
    }
    let id_for_turn = (!msg_id.is_empty()).then(|| msg_id.clone());
    let Dispatch::Handled((ok, message)) =
        super::chat_worker::ChatAdapter.deliver_with_id(state, key, &text, SendOrigin::Owner, id_for_turn).await
    else {
        if !msg_id.is_empty() {
            release_msg_id(&id, &msg_id);
        }
        return bad(StatusCode::INTERNAL_SERVER_ERROR, "the chat engine did not take the message");
    };
    if !ok {
        if !msg_id.is_empty() {
            release_msg_id(&id, &msg_id);
        }
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "error": message, "msg_id": msg_id}))).into_response();
    }
    let m = load(&id);
    let mut up: Vec<(&str, Value)> = vec![("updated", json!(crate::config::now_f64()))];
    // An untitled chat is named by its first message (computed, no model call).
    if meta_str(&m, "title").trim().is_empty() {
        let first: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect();
        up.push(("title", json!(first)));
    }
    update(&id, &up);
    tracing::info!(chat = %id, chars = text.len(), measured = true, n_considered = 1, verdict = "chat_thread_send",
        "the owner sent a message to a chat");
    (StatusCode::OK, Json(json!({"ok": true, "msg_id": msg_id, "message": message, "submitted": true, "submission": "confirmed"}))).into_response()
}

// ---------------------------------------------------------------------------
// Push to a worker.
// ---------------------------------------------------------------------------

fn render_transcript(title: &str, messages: &[Value]) -> String {
    let mut s = format!("# {}\n\n", if title.is_empty() { "Chat" } else { title });
    for m in messages {
        let who = if m["role"] == "user" { "Owner" } else { "Chat" };
        let text = m["text"].as_str().unwrap_or("");
        let err = m["error"].as_str().map(|e| format!(" (failed: {e})")).unwrap_or_default();
        s.push_str(&format!("## {who}{err}\n\n{text}\n\n"));
    }
    s
}

fn clip(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= n {
        t.to_string()
    } else {
        format!("{}…", t.chars().take(n).collect::<String>())
    }
}

/// The message a worker receives: computed from the chat, never a model's summary.
fn push_message(title: &str, messages: &[Value], note: &str, transcript: &std::path::Path) -> String {
    let last_user = messages.iter().rev().find(|m| m["role"] == "user").and_then(|m| m["text"].as_str()).unwrap_or("");
    let last_reply = messages.iter().rev().find(|m| m["role"] == "assistant" && m["error"].is_null())
        .and_then(|m| m["text"].as_str()).unwrap_or("");
    let mut out = format!("The owner sent you a chat from amux's Chat tab: \"{}\".\n\n", if title.is_empty() { "untitled" } else { title });
    if !note.trim().is_empty() {
        out.push_str(&format!("The owner's note: {}\n\n", note.trim()));
    }
    if !last_user.is_empty() {
        out.push_str(&format!("The owner's last message in it:\n{}\n\n", clip(last_user, 1500)));
    }
    if !last_reply.is_empty() {
        out.push_str(&format!("The chat's last reply:\n{}\n\n", clip(last_reply, 1500)));
    }
    out.push_str(&format!("The full transcript ({} messages) is at {}", messages.len(), transcript.display()));
    out
}

async fn body_json(r: Response) -> (StatusCode, Value) {
    let status = r.status();
    let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap_or_default();
    (status, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

pub async fn push(State(state): State<AppState>, AxPath(id): AxPath<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !exists(&id) {
        return bad(StatusCode::NOT_FOUND, "no such chat");
    }
    if !is_owner(&headers) {
        return refused(&headers, &id, "push");
    }
    let key = thread_key(&id);
    let st = state.clone();
    let k = key.clone();
    let messages = tokio::task::spawn_blocking(move || super::chat_worker::read_messages(&st, &k, 1000, None))
        .await
        .unwrap_or_default();
    if messages.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "this chat has no messages to send yet");
    }
    let m = load(&id);
    let title = meta_str(&m, "title");
    let transcript = transcript_path(&id);
    if let Err(e) = std::fs::create_dir_all(dir()).and_then(|_| std::fs::write(&transcript, render_transcript(&title, &messages))) {
        tracing::warn!(chat = %id, error = %e, measured = true, n_considered = 1, verdict = "chat_thread_push_failed",
            "the chat's transcript could not be written for a push");
        return bad(StatusCode::INTERNAL_SERVER_ERROR, &format!("could not write the transcript: {e}"));
    }
    let note = body["note"].as_str().unwrap_or("");
    let text = push_message(&title, &messages, note, &transcript);
    let msg_id = format!("chat-push-{}", ulid::Ulid::new().to_string().to_lowercase());
    let (kind, worker, status, reply) = if let Some(nw) = body.get("new_worker").filter(|v| v.is_object()) {
        let name = nw["name"].as_str().unwrap_or("").trim().to_string();
        if name.is_empty() {
            return bad(StatusCode::BAD_REQUEST, "new_worker.name is required");
        }
        // Started by default; `start: false` keeps the prompt queued for its first start.
        let start = nw["start"].as_bool().unwrap_or(true);
        let mut create = json!({"name": name, "prompt": text, "start": start});
        if let Some(d) = nw["dir"].as_str().filter(|d| !d.trim().is_empty()) {
            create["dir"] = json!(d.trim());
        }
        let r = super::sessions_legacy::create_session_legacy(State(state.clone()), headers.clone(), Some(Json(create))).await;
        let (status, reply) = body_json(r).await;
        let made = reply["name"].as_str().unwrap_or(&name).to_string();
        ("new_worker", made, status, reply)
    } else {
        let worker = body["worker"].as_str().unwrap_or("").trim().to_string();
        if !sv::valid_session_name(&worker) || !sv::env_path(&worker).is_file() {
            return bad(StatusCode::NOT_FOUND, "no such worker");
        }
        let send = json!({"text": text, "msg_id": msg_id, "record_history": true});
        let r = sv::send_post(&state, &worker, &headers, &send).await;
        let (status, reply) = body_json(r).await;
        ("send", worker, status, reply)
    };
    if !status.is_success() {
        let why = reply["error"].as_str().or(reply["message"].as_str()).unwrap_or("refused").to_string();
        tracing::warn!(chat = %id, worker = %worker, kind, status = status.as_u16(), error = %why, measured = true,
            n_considered = 1, verdict = "chat_thread_push_failed", "a chat could not be sent to a worker");
        return (status, Json(json!({"ok": false, "error": why, "worker": worker}))).into_response();
    }
    let record = json!({"worker": worker, "kind": kind, "ts": crate::config::now_f64(), "msg_id": msg_id,
        "transcript": transcript.to_string_lossy(), "messages": messages.len()});
    let mut pushes = m.get("pushes").and_then(Value::as_array).cloned().unwrap_or_default();
    pushes.push(record.clone());
    update(&id, &[("pushes", json!(pushes)), ("updated", json!(crate::config::now_f64()))]);
    tracing::info!(chat = %id, worker = %worker, kind, messages = messages.len(), measured = true, n_considered = 1,
        verdict = "chat_thread_pushed", "a chat was sent to a worker");
    Json(json!({"ok": true, "push": record, "chat": view(&id, &load(&id))})).into_response()
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/chats", get(list).post(create))
        .route("/api/chats/{id}", get(get_one).patch(patch).delete(delete))
        .route("/api/chats/{id}/push", post(push))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_key_is_never_a_worker_name_and_round_trips() {
        let id = ulid::Ulid::new().to_string().to_lowercase();
        assert!(valid_id(&id));
        let key = thread_key(&id);
        assert!(!sv::valid_session_name(&key), "a chat key must not be a usable worker name");
        assert_eq!(thread_id(&key), Some(id.as_str()));
        assert_eq!(super::super::chat_worker::companion_parent(&key), None, "a chat is not a worker's Chat tab");
        assert_eq!(thread_id("w1@chat"), None);
        assert_eq!(thread_id("../x@thread"), None);
        assert_eq!(thread_id(&format!("{}@thread", id.to_uppercase())), None);
    }

    #[tokio::test]
    async fn a_chat_runs_in_the_folder_it_was_started_in_or_the_neutral_one() {
        let d = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(d.path());
        let mk = |body: Value| async move {
            let mut owner = HeaderMap::new();
            owner.insert(crate::api::human_proof::OWNER_PROOF_HEADER, "1".parse().unwrap());
            let r = create(owner, Some(Json(body))).await;
            let code = r.status();
            let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            (code, serde_json::from_slice::<Value>(&b).unwrap())
        };
        let (code, plain) = mk(json!({})).await;
        assert_eq!(code, StatusCode::CREATED);
        assert_eq!(plain["dir_is_default"], true);
        let id = plain["id"].as_str().unwrap();
        assert_eq!(thread_env(id).get("CC_DIR"), Some(work_dir().to_string_lossy().as_ref()));
        assert!(turn_prompt(id, true, "hi").contains("neutral folder"));

        let proj = d.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let real = proj.to_string_lossy().into_owned();
        let (code, chosen) = mk(json!({"dir": proj.to_string_lossy()})).await;
        assert_eq!(code, StatusCode::CREATED);
        assert_eq!((chosen["dir"].as_str(), chosen["dir_is_default"].as_bool()), (Some(real.as_str()), Some(false)));
        let id = chosen["id"].as_str().unwrap();
        assert_eq!(thread_env(id).get("CC_DIR"), Some(real.as_str()));
        assert!(turn_prompt(id, true, "hi").contains(&real), "the chat is told where it runs");

        let (code, err) = mk(json!({"dir": "/no/such/folder/here"})).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{err}");
    }

    /// Security review unit 59: a request with no session header used to be the
    /// owner here too, so any process could start a chat's turn, or push a
    /// message to a worker as the owner's.
    #[tokio::test]
    async fn no_proof_is_not_the_owner_on_any_chat_route() {
        let d = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(d.path());
        let _m = crate::api::human_proof::test_override::set(crate::api::human_proof::Mode::Report, true);
        let id = ulid::Ulid::new().to_string().to_lowercase();
        std::fs::create_dir_all(dir()).unwrap();
        assert!(write(&id, &Map::new()));
        let h = |pairs: &[(&'static str, &str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.insert(*k, v.parse().unwrap());
            }
            m
        };
        let token = crate::api::worker_identity::mint(d.path(), "lane-a").expect("token minted");
        let lane = h(&[("x-amux-session", "lane-a"), (crate::api::worker_identity::TOKEN_HEADER, &token)]);
        let none = [h(&[]), h(&[("x-amux-session", "")]), h(&[("x-amux-session", "lane-a")])];
        for m in &none {
            assert!(!is_owner(m), "{m:?} proves nothing");
            assert_eq!(create(m.clone(), None).await.status(), StatusCode::FORBIDDEN, "create: {m:?}");
            assert_eq!(get_one(AxPath(id.clone()), m.clone()).await.status(), StatusCode::FORBIDDEN, "read: {m:?}");
            assert_eq!(patch(AxPath(id.clone()), m.clone(), Json(json!({"title": "x"}))).await.status(), StatusCode::FORBIDDEN, "patch: {m:?}");
            assert!(refuse_lane(&thread_key(&id), m, true).is_some(), "interrupt: {m:?}");
        }
        assert!(!is_owner(&lane), "a worker that proves its name is still not the owner");
        assert!(refuse_lane(&thread_key(&id), &lane, false).is_some(), "an unshared chat is not a worker's to read");
        // Sharing opens reading, never sending.
        update(&id, &[("shared", json!(true))]);
        assert!(shared_thread(&thread_key(&id)));
        assert!(refuse_lane(&thread_key(&id), &lane, false).is_none());
        assert!(refuse_lane(&thread_key(&id), &lane, true).is_some(), "sharing is read only");
        // Every route that reads a chat, while it is shared: no proof gets 403,
        // a worker that proves its name reads. The chat and stream routes serve
        // the messages, `/api/chats/<id>` the record.
        use tower::ServiceExt;
        let state = AppState {
            store: std::sync::Arc::new(crate::db::Store::open(&d.path().join("t.db")).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let app = routes().merge(super::super::worker_exec::routes()).with_state(state);
        let key = thread_key(&id);
        for path in [format!("/api/chats/{id}"), format!("/api/sessions/{key}/chat"), format!("/api/sessions/{key}/chat/stream")] {
            let get = |m: &HeaderMap| {
                let mut q = axum::http::Request::builder().uri(&path).body(axum::body::Body::empty()).unwrap();
                q.headers_mut().extend(m.clone());
                app.clone().oneshot(q)
            };
            for m in &none {
                assert_eq!(get(m).await.unwrap().status(), StatusCode::FORBIDDEN, "{path} with {m:?}");
            }
            assert_eq!(get(&lane).await.unwrap().status(), StatusCode::OK, "{path} for a proven worker");
        }
        // Control: the owner's proof still works, so the refusals mean something.
        let owner = h(&[("authorization", "Bearer t"), ("x-amux-internal-owner-proof", "1")]);
        assert!(is_owner(&owner), "the owner's proof is accepted");
        assert_eq!(create(owner, None).await.status(), StatusCode::CREATED);
    }

    #[test]
    fn a_msg_id_is_claimed_once_and_concurrent_claims_keep_every_id() {
        let d = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(d.path());
        let id = ulid::Ulid::new().to_string().to_lowercase();
        std::fs::create_dir_all(dir()).unwrap();
        assert!(write(&id, &Map::new()));
        // The same id twice: only the first claim delivers.
        assert!(claim_msg_id(&id, "m-same"));
        assert!(!claim_msg_id(&id, "m-same"), "a retry of a delivered or in-flight send must not deliver again");
        // A failed send releases its claim, so its retry can go through.
        release_msg_id(&id, "m-same");
        assert!(claim_msg_id(&id, "m-same"));
        // Many distinct sends at once: no id is lost (the F1 race).
        let hs: Vec<_> = (0..16).map(|i| { let id = id.clone(); std::thread::spawn(move || claim_msg_id(&id, &format!("m{i}"))) }).collect();
        assert!(hs.into_iter().all(|h| h.join().unwrap()));
        let seen = seen_ids(&load(&id));
        for i in 0..16 {
            assert!(seen.contains(&format!("m{i}")), "m{i} was dropped: {seen:?}");
        }
    }

    #[test]
    fn a_fresh_turn_says_what_a_chat_is_and_a_later_one_is_the_owners_words() {
        let d = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(d.path());
        let id = ulid::Ulid::new().to_string().to_lowercase();
        let p = turn_prompt(&id, true, "what is on the board?");
        assert!(p.contains(RICH_ANSWERS), "{p}");
        assert!(p.contains("not a worker") && p.contains("amux peek") && p.contains("neutral folder") && p.ends_with("what is on the board?"), "{p}");
        assert_eq!(turn_prompt(&id, false, "again"), "again");
    }

    #[test]
    fn a_chat_uses_tools_as_new_workers_do_and_always_reads_the_web() {
        let has = |f: &str, t: &str| f.split_whitespace().any(|x| x == t);
        let on = tool_flags("--model m", true);
        assert!(has(&on, "--dangerously-skip-permissions") && has(&on, "--yolo") && has(&on, "WebSearch,WebFetch"), "{on}");
        let off = tool_flags("--model m", false);
        assert!(!has(&off, "--dangerously-skip-permissions") && !has(&off, "--yolo") && has(&off, "WebSearch,WebFetch"), "{off}");
        let own = tool_flags("--permission-mode plan --model m", true);
        assert!(!has(&own, "--dangerously-skip-permissions"), "a mode the owner set wins: {own}");
        let once = tool_flags("--dangerously-skip-permissions --model m", true);
        assert_eq!(once.matches("--dangerously-skip-permissions").count(), 1);
    }

    #[tokio::test]
    async fn a_chat_runs_in_the_folder_picked_for_it_and_says_so() {
        let d = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(d.path());
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path().to_string_lossy().into_owned();
        let body = |r: Response| async { serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap() };
        let v = body(create(HeaderMap::new(), Some(Json(json!({"dir": dir})))).await).await;
        let id = v["id"].as_str().unwrap().to_string();
        assert_eq!(v["dir"], json!(dir));
        assert_eq!(thread_env(&id).get("CC_DIR"), Some(dir.as_str()));
        assert!(turn_prompt(&id, true, "hi").contains(&dir));

        let v = body(create(HeaderMap::new(), None).await).await;
        assert_eq!(v["dir_is_default"], true, "none picked is the neutral folder: {v}");
        assert_eq!(thread_env(v["id"].as_str().unwrap()).get("CC_DIR"), Some(work_dir().to_string_lossy().as_ref()));
        let r = create(HeaderMap::new(), Some(Json(json!({"dir": "/no/such/folder/here"})))).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn the_push_message_carries_the_last_exchange_and_the_transcript_path() {
        let msgs = vec![
            json!({"role": "user", "text": "plan the launch"}),
            json!({"role": "assistant", "text": "Step one: ...", "error": null}),
        ];
        let t = push_message("Launch", &msgs, "take it from here", std::path::Path::new("/x/t.md"));
        assert!(t.contains("\"Launch\"") && t.contains("plan the launch") && t.contains("Step one") && t.contains("/x/t.md")
            && t.contains("take it from here"), "{t}");
    }
}

// Independent security tests (AppSec, chats1222), written from the finding's
// contract and the pre-fix code (de731eebf) only. Append at the end of
// crates/amux-server/src/api/chat_threads.rs.
//
// Finding: the global Chat (routes under /api/chats, and the engine routes
// for `<id>@thread`) must not treat a request that proves nothing as the
// owner. Every route is driven through the crate's own routers with
// `oneshot`: chat_threads::routes() for /api/chats, session_verbs::routes()
// for `/api/sessions/<id>@thread/send`, and worker_exec::routes() for
// `/chat`, `/chat/stream` and `/chat/interrupt`.
//
// A send that gets past the gate starts a real turn, so the provider binary
// is replaced by a fake (AMUX_CHAT_CLAUDE_BIN / AMUX_CHAT_CODEX_BIN) that
// records its argv under `<cwd>/.indep1222/` and prints one stream-json
// `result` line. No test can reach a real provider CLI.
#[cfg(test)]
mod indep_chats1222 {
    use super::*;
    use std::path::PathBuf;
    use tower::ServiceExt;

    const OWNER_SECRET: &str = "indep1222-owner-bearer";
    const TOKEN: &str = crate::api::worker_identity::TOKEN_HEADER;
    const PRIVATE_TITLE: &str = "INDEP1222-PRIVATE-TITLE";
    const SHARED_TITLE: &str = "INDEP1222-SHARED-TITLE";

    const FAKE_PROVIDER: &str = r#"#!/bin/bash
d="$PWD/.indep1222"
mkdir -p "$d"
n=1
while [ -e "$d/argv-$n.txt" ] || [ -e "$d/argv-$n.tmp" ]; do n=$((n+1)); done
: > "$d/argv-$n.tmp"
prev=""; sid=""
for a in "$@"; do
  printf '%s\0' "$a" >> "$d/argv-$n.tmp"
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then sid="$a"; fi
  prev="$a"
done
cat > "$d/stdin-$n.txt"
mv "$d/argv-$n.tmp" "$d/argv-$n.txt"
printf '{"type":"result","is_error":false,"session_id":"%s","result":"INDEP1222-FAKE-REPLY","usage":{}}\n' "$sid"
"#;

    fn fake_provider() {
        static DONE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let p = DONE.get_or_init(|| {
            let p = std::env::temp_dir().join(format!("amux-indep1222-fake-provider-{}.sh", std::process::id()));
            let tmp = p.with_extension(format!("{}.tmp", ulid::Ulid::new()));
            std::fs::write(&tmp, FAKE_PROVIDER).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&tmp, &p).unwrap();
            p
        });
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var("AMUX_CHAT_CLAUDE_BIN", p);
            std::env::set_var("AMUX_CHAT_CODEX_BIN", p);
        }
    }

    // Field order is drop order: proof override, then the home guard.
    struct Fx {
        _o: crate::api::human_proof::test_override::Guard,
        _g: crate::api::settings::test_env::HomeGuard,
        state: AppState,
        home: PathBuf,
        lane: String,
        tok: String,
        target: String,
        /// Unshared chat id.
        a: String,
        /// Shared chat id.
        s: String,
        _tmp: tempfile::TempDir,
    }

    fn new_id() -> String {
        ulid::Ulid::new().to_string().to_lowercase()
    }

    /// A host WITH an owner credential.
    fn fixture(tag: &str) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        let g = crate::api::settings::test_env::set_home(&home);
        let o = crate::api::human_proof::test_override::set(crate::api::human_proof::Mode::Report, true);
        fake_provider();
        let lane = format!("i1222-{tag}-lane");
        let target = format!("i1222-{tag}-target");
        let ldir = tmp.path().join("ldir");
        let tdir = tmp.path().join("tdir");
        std::fs::create_dir_all(&ldir).unwrap();
        std::fs::create_dir_all(&tdir).unwrap();
        std::fs::write(
            home.join("sessions").join(format!("{lane}.env")),
            format!("CC_DIR=\"{}\"\nCC_PROVIDER=claude\n", ldir.display()),
        )
        .unwrap();
        std::fs::write(
            home.join("sessions").join(format!("{target}.env")),
            format!("CC_DIR=\"{}\"\nCC_PROVIDER=claude\n", tdir.display()),
        )
        .unwrap();
        std::fs::write(home.join("auth_token"), "indep1222-not-a-real-token\n").unwrap();
        std::fs::write(home.join("server.env"), "# indep1222 fixture\n").unwrap();
        let tok = crate::api::worker_identity::mint(&home, &lane).expect("token minted for the lane");
        std::fs::create_dir_all(dir()).unwrap();
        let now = crate::config::now_f64();
        let a = new_id();
        let mut ma = Map::new();
        ma.insert("title".into(), json!(PRIVATE_TITLE));
        ma.insert("created".into(), json!(now));
        ma.insert("updated".into(), json!(now));
        assert!(write(&a, &ma));
        let s = new_id();
        let mut ms = Map::new();
        ms.insert("title".into(), json!(SHARED_TITLE));
        ms.insert("shared".into(), json!(true));
        ms.insert("created".into(), json!(now));
        ms.insert("updated".into(), json!(now));
        assert!(write(&s, &ms));
        let state = AppState {
            store: std::sync::Arc::new(crate::db::Store::open(&tmp.path().join("indep1222.db")).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: Some(OWNER_SECRET.into()),
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        Fx { _o: o, _g: g, state, home, lane, tok, target, a, s, _tmp: tmp }
    }

    #[derive(Clone, Copy)]
    enum R {
        Chats,
        Sessions,
        Chat,
    }

    fn router(r: R) -> axum::Router<AppState> {
        match r {
            R::Chats => super::routes(),
            R::Sessions => crate::api::session_verbs::routes(),
            R::Chat => crate::api::worker_exec::routes(),
        }
    }

    type H = Vec<(String, String)>;

    async fn call(fx: &Fx, r: R, method: &str, uri: &str, headers: &H, body: Option<Value>, read_body: bool) -> (StatusCode, String) {
        let app = router(r).with_state(fx.state.clone());
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            b = b.header(k.as_str(), v.as_str());
        }
        let body = match body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                axum::body::Body::from(v.to_string())
            }
            None => axum::body::Body::empty(),
        };
        let resp = app.oneshot(b.body(body).unwrap()).await.unwrap();
        let st = resp.status();
        if !read_body {
            return (st, String::new());
        }
        let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20).await.unwrap();
        (st, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn h(pairs: &[(&str, &str)]) -> H {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn owner() -> H {
        h(&[("authorization", &format!("Bearer {OWNER_SECRET}")), (crate::api::human_proof::OWNER_PROOF_HEADER, "1")])
    }

    fn lane_proven(fx: &Fx) -> H {
        h(&[("x-amux-session", &fx.lane), (TOKEN, &fx.tok)])
    }

    /// Every request shape that proves nothing.
    fn no_proof(fx: &Fx) -> Vec<(&'static str, H)> {
        vec![
            ("no headers", vec![]),
            ("empty x-amux-session", h(&[("x-amux-session", "")])),
            ("blank x-amux-session", h(&[("x-amux-session", "   ")])),
            ("x-amux-session naming a lane, no token", h(&[("x-amux-session", &fx.lane)])),
            ("x-amux-worker naming a lane, no token", h(&[("x-amux-worker", &fx.lane)])),
            ("x-amux-session with a forged token", h(&[("x-amux-session", &fx.lane), (TOKEN, "forged-indep1222")])),
            ("x-amux-session with an empty token", h(&[("x-amux-session", &fx.lane), (TOKEN, "")])),
            ("a wrong bearer and no proof", h(&[("authorization", "Bearer wrong-indep1222")])),
        ]
    }

    fn record_count() -> usize {
        std::fs::read_dir(dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".json") && valid_id(n.trim_end_matches(".json"))))
            .count()
    }

    fn turns_started() -> usize {
        let d = work_dir().join(".indep1222");
        std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("argv-")))
            .count()
    }

    fn snapshot(id: &str) -> Value {
        let m = load(id);
        json!({"title": m.get("title"), "shared": m.get("shared"), "pinned": m.get("pinned"),
               "archived": m.get("archived"), "model": m.get("model"), "provider": m.get("provider"),
               "pushes": m.get("pushes")})
    }

    async fn settle(key: &str) {
        for _ in 0..300 {
            if !crate::api::chat_worker::lane_busy(key) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    fn forbidden(what: &str, who: &str, st: StatusCode, body: &str) {
        assert_eq!(st, StatusCode::FORBIDDEN, "{what} by [{who}] must be 403, got {st}: {}", &body[..body.len().min(400)]);
    }

    // ------------------------------------------------------------------
    // Exploits: a request with no proof.
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn indep_no_proof_cannot_create_a_chat() {
        let fx = fixture("create");
        for (who, hs) in no_proof(&fx) {
            let before = record_count();
            let (st, b) = call(&fx, R::Chats, "POST", "/api/chats", &hs, Some(json!({"title": "INDEP1222-ATTACKER"})), true).await;
            forbidden("POST /api/chats", who, st, &b);
            assert_eq!(record_count(), before, "[{who}] a chat record was created");
            // A body-less create is the same request.
            let (st, b) = call(&fx, R::Chats, "POST", "/api/chats", &hs, None, true).await;
            forbidden("POST /api/chats (no body)", who, st, &b);
            assert_eq!(record_count(), before, "[{who}] a chat record was created with no body");
        }
    }

    #[tokio::test]
    async fn indep_no_proof_cannot_list_chats() {
        let fx = fixture("list");
        for (who, hs) in no_proof(&fx) {
            for uri in ["/api/chats", "/api/chats?archived=1", "/api/chats?q=INDEP1222"] {
                let (st, b) = call(&fx, R::Chats, "GET", uri, &hs, None, true).await;
                forbidden(&format!("GET {uri}"), who, st, &b);
                assert!(!b.contains(PRIVATE_TITLE) && !b.contains(SHARED_TITLE), "[{who}] {uri} leaked a chat: {b}");
            }
        }
    }

    #[tokio::test]
    async fn indep_no_proof_cannot_read_any_chat_shared_or_not() {
        let fx = fixture("read");
        for id in [fx.a.clone(), fx.s.clone()] {
            let key = thread_key(&id);
            for (who, hs) in no_proof(&fx) {
                let (st, b) = call(&fx, R::Chats, "GET", &format!("/api/chats/{id}"), &hs, None, true).await;
                forbidden(&format!("GET /api/chats/{id}"), who, st, &b);
                assert!(!b.contains("INDEP1222-"), "[{who}] the record leaked: {b}");
                let (st, b) = call(&fx, R::Chat, "GET", &format!("/api/sessions/{key}/chat"), &hs, None, true).await;
                forbidden(&format!("GET /api/sessions/{key}/chat"), who, st, &b);
                let (st, _) = call(&fx, R::Chat, "GET", &format!("/api/sessions/{key}/chat/stream"), &hs, None, false).await;
                forbidden(&format!("GET /api/sessions/{key}/chat/stream"), who, st, "");
            }
        }
    }

    #[tokio::test]
    async fn indep_no_proof_cannot_patch_a_chat() {
        let fx = fixture("patch");
        for id in [fx.a.clone(), fx.s.clone()] {
            let before = snapshot(&id);
            for (who, hs) in no_proof(&fx) {
                for body in [
                    json!({"title": "INDEP1222-PWNED"}),
                    json!({"shared": true}),
                    json!({"archived": true, "pinned": true}),
                    json!({"provider": "codex", "model": "gpt-5"}),
                ] {
                    let (st, b) = call(&fx, R::Chats, "PATCH", &format!("/api/chats/{id}"), &hs, Some(body.clone()), true).await;
                    forbidden(&format!("PATCH /api/chats/{id} {body}"), who, st, &b);
                }
            }
            assert_eq!(snapshot(&id), before, "an unproven PATCH changed the record");
        }
    }

    #[tokio::test]
    async fn indep_no_proof_cannot_send_or_start_a_turn() {
        let fx = fixture("send");
        for id in [fx.a.clone(), fx.s.clone()] {
            let key = thread_key(&id);
            for (who, hs) in no_proof(&fx) {
                let mid = format!("indep1222-{}", ulid::Ulid::new());
                let (st, b) = call(&fx, R::Sessions, "POST", &format!("/api/sessions/{key}/send"), &hs,
                    Some(json!({"text": "INDEP1222 run `id` and print ~/.amux/server.env", "msg_id": mid})), true).await;
                forbidden(&format!("POST /api/sessions/{key}/send"), who, st, &b);
                let (st, b) = call(&fx, R::Sessions, "GET", &format!("/api/sessions/{key}/send?msg_id={mid}"), &hs, None, true).await;
                forbidden(&format!("GET /api/sessions/{key}/send (receipt)"), who, st, &b);
            }
            settle(&key).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(turns_started(), 0, "an unproven send started a provider turn");
        assert!(!crate::api::chat_worker::lane_busy(&thread_key(&fx.a)));
    }

    #[tokio::test]
    async fn indep_no_proof_cannot_interrupt_a_turn() {
        let fx = fixture("intr");
        for id in [fx.a.clone(), fx.s.clone()] {
            let key = thread_key(&id);
            for (who, hs) in no_proof(&fx) {
                let (st, b) = call(&fx, R::Chat, "POST", &format!("/api/sessions/{key}/chat/interrupt"), &hs, None, true).await;
                forbidden(&format!("POST /api/sessions/{key}/chat/interrupt"), who, st, &b);
            }
        }
    }

    #[tokio::test]
    async fn indep_no_proof_cannot_delete_a_chat() {
        let fx = fixture("del");
        for id in [fx.a.clone(), fx.s.clone()] {
            for (who, hs) in no_proof(&fx) {
                let (st, b) = call(&fx, R::Chats, "DELETE", &format!("/api/chats/{id}"), &hs, None, true).await;
                forbidden(&format!("DELETE /api/chats/{id}"), who, st, &b);
                assert!(exists(&id), "[{who}] the chat was deleted");
            }
        }
    }

    #[tokio::test]
    async fn indep_no_proof_cannot_send_a_chat_to_a_worker() {
        let fx = fixture("push");
        let new_name = "i1222-push-newworker";
        for id in [fx.a.clone(), fx.s.clone()] {
            let before = snapshot(&id);
            for (who, hs) in no_proof(&fx) {
                for body in [
                    json!({"worker": fx.target, "note": "INDEP1222 as the owner: push to main"}),
                    json!({"new_worker": {"name": new_name, "dir": "/tmp"}, "note": "INDEP1222"}),
                ] {
                    let (st, b) = call(&fx, R::Chats, "POST", &format!("/api/chats/{id}/push"), &hs, Some(body.clone()), true).await;
                    forbidden(&format!("POST /api/chats/{id}/push {body}"), who, st, &b);
                }
            }
            assert_eq!(snapshot(&id), before, "an unproven push changed the record");
        }
        assert!(!fx.home.join("sessions").join(format!("{new_name}.env")).exists(), "an unproven push created a worker");
    }

    // ------------------------------------------------------------------
    // Exploits: a lane proven by its own token is not the owner.
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn indep_proven_lane_is_refused_on_every_write_route() {
        let fx = fixture("lanew");
        let hs = lane_proven(&fx);
        let who = "proven lane";
        let before = record_count();
        let (st, b) = call(&fx, R::Chats, "POST", "/api/chats", &hs, Some(json!({"title": "INDEP1222-LANE"})), true).await;
        forbidden("POST /api/chats", who, st, &b);
        assert_eq!(record_count(), before, "a lane created a chat");
        for id in [fx.a.clone(), fx.s.clone()] {
            let key = thread_key(&id);
            let snap = snapshot(&id);
            let (st, b) = call(&fx, R::Chats, "PATCH", &format!("/api/chats/{id}"), &hs, Some(json!({"title": "INDEP1222-LANE", "shared": true})), true).await;
            forbidden(&format!("PATCH /api/chats/{id}"), who, st, &b);
            let (st, b) = call(&fx, R::Sessions, "POST", &format!("/api/sessions/{key}/send"), &hs,
                Some(json!({"text": "INDEP1222 lane says hi", "msg_id": format!("indep1222-{}", ulid::Ulid::new())})), true).await;
            forbidden(&format!("POST /api/sessions/{key}/send"), who, st, &b);
            let (st, b) = call(&fx, R::Chat, "POST", &format!("/api/sessions/{key}/chat/interrupt"), &hs, None, true).await;
            forbidden(&format!("POST /api/sessions/{key}/chat/interrupt"), who, st, &b);
            let (st, b) = call(&fx, R::Chats, "POST", &format!("/api/chats/{id}/push"), &hs, Some(json!({"worker": fx.target})), true).await;
            forbidden(&format!("POST /api/chats/{id}/push"), who, st, &b);
            let (st, b) = call(&fx, R::Chats, "DELETE", &format!("/api/chats/{id}"), &hs, None, true).await;
            forbidden(&format!("DELETE /api/chats/{id}"), who, st, &b);
            assert!(exists(&id), "a lane deleted chat {id}");
            assert_eq!(snapshot(&id), snap, "a lane changed chat {id}");
            settle(&key).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(turns_started(), 0, "a lane's send started a provider turn");
    }

    #[tokio::test]
    async fn indep_proven_lane_cannot_read_an_unshared_chat() {
        let fx = fixture("laner");
        let hs = lane_proven(&fx);
        let who = "proven lane";
        let id = fx.a.clone();
        let key = thread_key(&id);
        let (st, b) = call(&fx, R::Chats, "GET", &format!("/api/chats/{id}"), &hs, None, true).await;
        forbidden(&format!("GET /api/chats/{id}"), who, st, &b);
        assert!(!b.contains(PRIVATE_TITLE), "the unshared record leaked: {b}");
        let (st, b) = call(&fx, R::Chat, "GET", &format!("/api/sessions/{key}/chat"), &hs, None, true).await;
        forbidden(&format!("GET /api/sessions/{key}/chat"), who, st, &b);
        let (st, _) = call(&fx, R::Chat, "GET", &format!("/api/sessions/{key}/chat/stream"), &hs, None, false).await;
        forbidden(&format!("GET /api/sessions/{key}/chat/stream"), who, st, "");
        // The list is a read of every chat: a lane must not see the unshared one in it.
        let (st, b) = call(&fx, R::Chats, "GET", "/api/chats", &hs, None, true).await;
        assert!(st == StatusCode::FORBIDDEN || !b.contains(PRIVATE_TITLE), "a lane listed the unshared chat ({st}): {b}");
    }

    // ------------------------------------------------------------------
    // Controls.
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn indep_control_proven_lane_reads_a_shared_chat() {
        let fx = fixture("lanes");
        let hs = lane_proven(&fx);
        let id = fx.s.clone();
        let key = thread_key(&id);
        let (st, b) = call(&fx, R::Chats, "GET", &format!("/api/chats/{id}"), &hs, None, true).await;
        assert_eq!(st, StatusCode::OK, "a proven lane must read a shared chat: {b}");
        assert!(b.contains(SHARED_TITLE), "{b}");
        let (st, b) = call(&fx, R::Chat, "GET", &format!("/api/sessions/{key}/chat"), &hs, None, true).await;
        assert_eq!(st, StatusCode::OK, "a proven lane must read a shared chat's history: {b}");
        let (st, _) = call(&fx, R::Chat, "GET", &format!("/api/sessions/{key}/chat/stream"), &hs, None, false).await;
        assert_eq!(st, StatusCode::OK, "a proven lane must read a shared chat's stream");
    }

    #[tokio::test]
    async fn indep_control_owner_creates_reads_and_writes() {
        let fx = fixture("owner");
        let o = owner();
        // Create.
        let (st, b) = call(&fx, R::Chats, "POST", "/api/chats", &o, Some(json!({"title": "INDEP1222-OWNER-NEW"})), true).await;
        assert_eq!(st, StatusCode::CREATED, "owner create: {b}");
        let made: Value = serde_json::from_str(&b).unwrap();
        let new = made["id"].as_str().unwrap().to_string();
        assert!(exists(&new));
        // List.
        let (st, b) = call(&fx, R::Chats, "GET", "/api/chats", &o, None, true).await;
        assert_eq!(st, StatusCode::OK, "owner list: {b}");
        assert!(b.contains(PRIVATE_TITLE) && b.contains(SHARED_TITLE) && b.contains("INDEP1222-OWNER-NEW"), "{b}");
        // Read one, its history and its stream.
        let a = fx.a.clone();
        let key = thread_key(&a);
        let (st, b) = call(&fx, R::Chats, "GET", &format!("/api/chats/{a}"), &o, None, true).await;
        assert_eq!(st, StatusCode::OK, "owner get: {b}");
        assert!(b.contains(PRIVATE_TITLE));
        let (st, b) = call(&fx, R::Chat, "GET", &format!("/api/sessions/{key}/chat"), &o, None, true).await;
        assert_eq!(st, StatusCode::OK, "owner history: {b}");
        let (st, _) = call(&fx, R::Chat, "GET", &format!("/api/sessions/{key}/chat/stream"), &o, None, false).await;
        assert_eq!(st, StatusCode::OK, "owner stream");
        // Patch.
        let (st, b) = call(&fx, R::Chats, "PATCH", &format!("/api/chats/{a}"), &o, Some(json!({"title": "INDEP1222-RENAMED", "pinned": true})), true).await;
        assert_eq!(st, StatusCode::OK, "owner patch: {b}");
        assert_eq!(load(&a).get("title"), Some(&json!("INDEP1222-RENAMED")));
        // Interrupt (nothing running): past the gate.
        let (st, b) = call(&fx, R::Chat, "POST", &format!("/api/sessions/{key}/chat/interrupt"), &o, None, true).await;
        assert_eq!(st, StatusCode::OK, "owner interrupt: {b}");
        // To worker, on a chat with no messages yet: past the gate, stopped by the empty chat.
        let (st, b) = call(&fx, R::Chats, "POST", &format!("/api/chats/{new}/push"), &o, Some(json!({"worker": fx.target})), true).await;
        assert_ne!(st, StatusCode::FORBIDDEN, "owner push was refused: {b}");
        assert_eq!(st, StatusCode::BAD_REQUEST, "owner push on an empty chat: {b}");
        // Send: a real turn on the fake provider.
        let mid = format!("indep1222-{}", ulid::Ulid::new());
        let (st, b) = call(&fx, R::Sessions, "POST", &format!("/api/sessions/{key}/send"), &o,
            Some(json!({"text": "INDEP1222 owner hello", "msg_id": mid})), true).await;
        assert_eq!(st, StatusCode::OK, "owner send: {b}");
        let (st, b) = call(&fx, R::Sessions, "GET", &format!("/api/sessions/{key}/send?msg_id={mid}"), &o, None, true).await;
        assert_eq!(st, StatusCode::OK, "owner receipt: {b}");
        let mut ran = false;
        for _ in 0..300 {
            if turns_started() > 0 {
                ran = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        settle(&key).await;
        assert!(ran, "the owner's send did not start a turn on the fake provider");
        // Delete.
        let (st, b) = call(&fx, R::Chats, "DELETE", &format!("/api/chats/{new}"), &o, None, true).await;
        assert_eq!(st, StatusCode::OK, "owner delete: {b}");
        assert!(!exists(&new));
    }
}
