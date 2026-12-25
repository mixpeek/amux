//! /api/inference: add a model, say where it may run, and run it, through one
//! API (the Models tab; owner 2026-12-15: "we should be able to access any of
//! them at any time ... create applications or workers that tie into those
//! APIs"; 2026-12-16: "more generalizable around adding a model, configuring
//! where it runs").
//!
//! Two nouns:
//!
//! - A MODEL is an entry in the registry: `{id, name, source, ref, tasks,
//!   runs_on, url?, api_key_env?}`. `source` says what it is: `ollama` (an
//!   Ollama tag, e.g. `smollm2:135m`), `hf` (a Hugging Face id that
//!   transformers.js loads, e.g. `Xenova/mobilebert-uncased-mnli`) or `openai`
//!   (a model name served by an OpenAI-compatible endpoint at `url`). `tasks`
//!   is what it does: `generate`, `classify`, `embed`. `runs_on` limits where
//!   it may run (empty: anywhere that can run its source). The registry lives
//!   in the `prefs` table under `models_registry`; until someone changes it the
//!   seeded defaults are listed, and each can be removed.
//! - A RUNTIME is a place a model runs:
//!   - `server`: Ollama on the machine running this amux server
//!     (AMUX_OLLAMA_URL, default http://127.0.0.1:11434). Runs `ollama` models.
//!   - `endpoint`: the server calls the model's OpenAI-compatible `url`. Runs
//!     `openai` models.
//!   - a device RUNNER: an open amux window (Chrome, the iPhone app, the Mac
//!     app) that offered to run models on its own device. It holds
//!     `GET /api/inference/runners/connect` (server-sent events) open; the
//!     server sends it jobs there and it answers on
//!     `POST /api/inference/runners/result`. Runs `hf` models with
//!     transformers.js (WebAssembly) and reports which ones its cache holds.
//!
//! Routes (a worker discovers and runs a model with the first three):
//!
//! - `GET  /api/inference/models`: the registry, each model with the runtimes
//!   it may run on now and whether it is installed there.
//! - `GET  /api/inference/runtimes` (alias `/targets`): every runtime, its
//!   status, the tasks and sources it runs, and the models installed there.
//! - `POST /api/inference/run {model?, target?, task?, input, labels?}`: run a
//!   model. `model` is a registry id, name or ref. `target` is optional:
//!   `server`, `endpoint`, `device` (any runner), a runner kind (`browser`,
//!   `ios`, `mac`: the newest live one) or a runner id; omitted, the first live
//!   runtime the model may use. `task` defaults to the model's first task. The
//!   reply is one shape from every runtime: `{ok, target, kind, model,
//!   model_id, task, latency_ms, output}` where `output` is `{text}`
//!   (generate), `{label, scores}` (classify) or `{embedding, dims}` (embed).
//!   The older shape (`{target, task, input, labels}` with no model) still
//!   works: the target's default model runs.
//! - `POST /api/inference/models` (owner): add a model. `PATCH` / `DELETE
//!   /api/inference/models/{id}` (owner): change or remove one.
//!   `POST /api/inference/models/{id}/install {target?}` (owner): pull it into
//!   Ollama, or have a runner download it into its cache.
//! - `POST /api/inference/ollama/pull {model}` (owner): pull any Ollama tag.
//!
//! Every inference is logged (verdict=model_infer) with target, model, task,
//! latency and outcome. A runtime that answers "ok" with nothing usable for the
//! task is refused, not passed on, and logged as verdict=model_output_unusable,
//! so a blank result cannot reach a caller as a success.

use super::AppState;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/targets", get(runtimes))
        .route("/runtimes", get(runtimes))
        .route("/models", get(list_models).post(add_model))
        .route("/models/{id}", axum::routing::patch(patch_model).delete(delete_model))
        .route("/models/{id}/install", post(install_model))
        .route("/run", post(infer))
        .route("/ollama/pull", post(ollama_pull))
        .route("/runners/connect", get(runner_connect))
        .route("/runners/result", post(runner_result))
}

/// The Ollama model the server runs when an old-shape caller names none:
/// the smallest that follows a label list (about 270 MB).
pub const DEFAULT_OLLAMA_MODEL: &str = "smollm2:135m";
/// How long a runner has to answer a job (first use downloads the model).
const RUNNER_TIMEOUT: Duration = Duration::from_secs(180);
/// A page confirms a job as soon as it gets it, before any download. A window
/// the system put to sleep keeps its stream open and never confirms.
const RUNNER_ACK: Duration = Duration::from_secs(10);
/// A runner not heard from (no open stream) for this long is not listed.
const RUNNER_STALE: Duration = Duration::from_secs(30);
/// Where the registry is kept (the prefs key/value table).
const REGISTRY_KEY: &str = "models_registry";

pub(crate) const TASKS: [&str; 3] = ["generate", "classify", "embed"];
pub(crate) const SOURCES: [&str; 3] = ["ollama", "hf", "openai"];
const KINDS: [&str; 3] = ["browser", "ios", "mac"];

fn ollama_base() -> String {
    std::env::var("AMUX_OLLAMA_URL").unwrap_or_else(|_| "http://127.0.0.1:11434".to_string()).trim_end_matches('/').to_string()
}

fn http() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder().timeout(Duration::from_secs(600)).build().unwrap_or_else(|e| {
            tracing::warn!(target: "amux::models", verdict = "model_http_client_default", error = %e,
                "models: custom HTTP client failed to build; using the default client");
            reqwest::Client::new()
        })
    })
}

fn refusal(status: StatusCode, code: &str, error: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "code": code, "error": error.into()}))).into_response()
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct ModelEntry {
    pub id: String,
    pub name: String,
    /// ollama | hf | openai
    pub source: String,
    /// The Ollama tag, Hugging Face id, or endpoint model name.
    #[serde(rename = "ref")]
    pub model_ref: String,
    /// generate | classify | embed; the first is the default.
    pub tasks: Vec<String>,
    /// Where it may run: `server`, `endpoint`, `device`, a runner kind or a
    /// runner id. Empty: anywhere that can run its source.
    #[serde(default)]
    pub runs_on: Vec<String>,
    /// The OpenAI-compatible base URL (source `openai`), e.g.
    /// `http://127.0.0.1:8080/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The name of a server environment variable holding the endpoint's key.
    /// The key itself is never stored here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// A default amux listed before anyone changed the registry.
    #[serde(default)]
    pub seeded: bool,
}

#[derive(Serialize, Deserialize)]
struct RegistryDoc {
    version: u32,
    models: Vec<ModelEntry>,
}

fn seed(id: &str, name: &str, source: &str, r: &str, tasks: &[&str], note: &str) -> ModelEntry {
    ModelEntry {
        id: id.into(), name: name.into(), source: source.into(), model_ref: r.into(),
        tasks: tasks.iter().map(|t| t.to_string()).collect(), runs_on: vec![], url: None, api_key_env: None,
        note: note.into(), seeded: true,
    }
}

/// The defaults listed before the registry is first changed. Each can be removed.
pub(crate) fn seed_models() -> Vec<ModelEntry> {
    vec![
        seed("smollm2-135m", "SmolLM2 135M", "ollama", DEFAULT_OLLAMA_MODEL, &["generate", "classify"], "about 270 MB; small enough to follow a label list"),
        seed("mobilebert-zero-shot", "MobileBERT zero-shot", "hf", "Xenova/mobilebert-uncased-mnli", &["classify"], "any labels, about 25 MB"),
        seed("distilbert-sentiment", "DistilBERT sentiment", "hf", "Xenova/distilbert-base-uncased-finetuned-sst-2-english", &["classify"], "POSITIVE or NEGATIVE, about 67 MB"),
        seed("minilm-embeddings", "MiniLM embeddings", "hf", "Xenova/all-MiniLM-L6-v2", &["embed"], "384 dimensions, about 23 MB"),
    ]
}

/// The stored registry, or the seeds when nothing is stored. Err when the
/// stored value cannot be read, so a write never replaces it blindly.
pub(crate) fn parse_registry(raw: Option<&str>) -> Result<Vec<ModelEntry>, String> {
    match raw {
        None => Ok(seed_models()),
        Some(s) => serde_json::from_str::<RegistryDoc>(s).map(|d| d.models).map_err(|e| format!("the stored model registry is unreadable: {e}")),
    }
}

fn read_registry(state: &AppState) -> Result<Vec<ModelEntry>, String> {
    let conn = state.store.read().map_err(|e| e.to_string())?;
    let raw: Option<String> = conn.query_row("SELECT value FROM prefs WHERE key = ?1", [REGISTRY_KEY], |r| r.get(0)).ok();
    parse_registry(raw.as_deref())
}

/// Registry for reading: an unreadable store is logged and the seeds stand in.
fn registry_or_seeds(state: &AppState) -> Vec<ModelEntry> {
    read_registry(state).unwrap_or_else(|e| {
        tracing::warn!(target: "amux::models", verdict = "model_registry_unreadable", error = %e, "models: registry unreadable; listing the defaults");
        seed_models()
    })
}

type EditResult = Result<Value, (StatusCode, &'static str, String)>;
type Edit = Box<dyn FnOnce(&mut Vec<ModelEntry>) -> EditResult + Send>;

/// Read, change and store the registry in one write transaction.
async fn edit_registry(state: &AppState, what: &'static str, f: Edit) -> Response {
    let slot: Arc<Mutex<Option<EditResult>>> = Arc::new(Mutex::new(None));
    let out = slot.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let raw: Option<String> = conn.query_row("SELECT value FROM prefs WHERE key = ?1", [REGISTRY_KEY], |r| r.get(0)).ok();
            let mut models = match parse_registry(raw.as_deref()) {
                Ok(m) => m,
                Err(e) => {
                    *out.lock().unwrap_or_else(|p| p.into_inner()) = Some(Err((StatusCode::INTERNAL_SERVER_ERROR, "registry_unreadable", e)));
                    return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
                }
            };
            let r = f(&mut models);
            let ok = r.is_ok();
            *out.lock().unwrap_or_else(|p| p.into_inner()) = Some(r);
            if !ok {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            let doc = serde_json::to_string(&RegistryDoc { version: 1, models }).unwrap_or_default();
            conn.execute(
                "INSERT INTO prefs (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
                rusqlite::params![REGISTRY_KEY, doc],
            )?;
            Ok(crate::db::WriteOutcome {
                applied: true,
                events: vec![crate::db::PendingEvent {
                    entity_type: amux_core::revision::EntityType::Other("pref".into()),
                    entity_id: REGISTRY_KEY.into(),
                    mutation: amux_core::revision::MutationKind::Updated,
                    payload: None,
                }],
            })
        })
        .await;
    if let Err(e) = res {
        return refusal(StatusCode::INTERNAL_SERVER_ERROR, "store_failed", e.to_string());
    }
    let taken = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    match taken {
        Some(Ok(v)) => {
            tracing::info!(target: "amux::models", verdict = "model_registry_changed", action = what, "models: registry changed");
            Json(v).into_response()
        }
        Some(Err((st, code, e))) => refusal(st, code, e),
        None => refusal(StatusCode::INTERNAL_SERVER_ERROR, "store_failed", "the registry write did not run"),
    }
}

/// A model by registry id, then ref, then name (names case-insensitively).
pub(crate) fn find_model<'a>(models: &'a [ModelEntry], key: &str) -> Option<&'a ModelEntry> {
    let k = key.trim();
    models.iter().find(|m| m.id == k)
        .or_else(|| models.iter().find(|m| m.model_ref == k))
        .or_else(|| models.iter().find(|m| m.name.eq_ignore_ascii_case(k)))
}

fn slug(name: &str) -> String {
    let mut s = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
    }
    let s: String = s.trim_end_matches('-').chars().take(48).collect();
    if s.is_empty() { "model".into() } else { s }
}

#[derive(Deserialize, Default)]
pub(crate) struct ModelInput {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default, rename = "ref")]
    pub model_ref: Option<String>,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub tasks: Option<Vec<String>>,
    #[serde(default)]
    pub runs_on: Option<Vec<String>>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

fn clean_tasks(i: &ModelInput) -> Option<Vec<String>> {
    let mut v: Vec<String> = i.tasks.clone().unwrap_or_default();
    if let Some(t) = &i.task {
        v.insert(0, t.clone());
    }
    if i.tasks.is_none() && i.task.is_none() {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for t in v.into_iter().map(|t| t.trim().to_lowercase()) {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    Some(out)
}

/// Check a model entry. Every refusal says what to change.
pub(crate) fn validate_model(m: &ModelEntry) -> Result<(), String> {
    if m.name.trim().is_empty() || m.name.chars().count() > 80 {
        return Err("name is required (at most 80 characters)".into());
    }
    if !SOURCES.contains(&m.source.as_str()) {
        return Err("source must be ollama (an Ollama tag), hf (a Hugging Face id for transformers.js) or openai (an OpenAI-compatible endpoint)".into());
    }
    if m.model_ref.trim().is_empty() || m.model_ref.len() > 200 || m.model_ref.contains(char::is_whitespace) {
        return Err("ref is required: the Ollama tag, Hugging Face id or endpoint model name, with no spaces".into());
    }
    if m.tasks.is_empty() {
        return Err("give at least one task: generate, classify or embed".into());
    }
    if let Some(t) = m.tasks.iter().find(|t| !TASKS.contains(&t.as_str())) {
        return Err(format!("task '{t}' is not one amux runs; use generate, classify or embed"));
    }
    if m.source == "openai" {
        let u = m.url.as_deref().unwrap_or("").trim();
        if !(u.starts_with("http://") || u.starts_with("https://")) || u.len() > 300 {
            return Err("an openai model needs url, the endpoint's base URL (http:// or https://, e.g. http://127.0.0.1:8080/v1)".into());
        }
    } else if m.url.is_some() {
        return Err("url applies only to source openai".into());
    }
    if let Some(k) = &m.api_key_env {
        if k.is_empty() || k.len() > 64 || !k.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
            return Err("api_key_env is the NAME of a server environment variable (A-Z, 0-9, _), never the key".into());
        }
    }
    if m.runs_on.len() > 20 || m.runs_on.iter().any(|r| r.trim().is_empty() || r.len() > 100) {
        return Err("runs_on takes at most 20 runtime names".into());
    }
    if !m.runs_on.is_empty() && !m.runs_on.iter().any(|r| selector_fits_source(r, &m.source)) {
        return Err(format!("none of {:?} can run a {} model; {}", m.runs_on, m.source, source_home(&m.source)));
    }
    Ok(())
}

fn source_home(source: &str) -> &'static str {
    match source {
        "ollama" => "an Ollama model runs on server",
        "openai" => "an openai model runs on endpoint (the server calls its url)",
        _ => "a Hugging Face model runs on a device runner (device, browser, ios, mac or a runner id)",
    }
}

/// Could this runs_on selector ever name a runtime for this source? A runner
/// id is not known ahead, so anything unrecognised counts for `hf`.
fn selector_fits_source(sel: &str, source: &str) -> bool {
    match sel {
        "server" => source == "ollama",
        "endpoint" => source == "openai",
        "device" | "browser" | "ios" | "mac" => source == "hf",
        _ => source == "hf",
    }
}

fn new_model_from(i: &ModelInput, taken: &[ModelEntry]) -> Result<ModelEntry, String> {
    let name = i.name.clone().unwrap_or_default().trim().to_string();
    let base = slug(&name);
    let mut id = base.clone();
    let mut n = 2;
    while taken.iter().any(|m| m.id == id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    let m = ModelEntry {
        id,
        name,
        source: i.source.clone().unwrap_or_default().trim().to_lowercase(),
        model_ref: i.model_ref.clone().unwrap_or_default().trim().to_string(),
        tasks: clean_tasks(i).unwrap_or_default(),
        runs_on: i.runs_on.clone().unwrap_or_default().into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        url: i.url.clone().map(|u| u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty()),
        api_key_env: i.api_key_env.clone().map(|k| k.trim().to_string()).filter(|k| !k.is_empty()),
        note: i.note.clone().unwrap_or_default().chars().take(200).collect(),
        seeded: false,
    };
    validate_model(&m)?;
    if let Some(dup) = taken.iter().find(|x| x.source == m.source && x.model_ref == m.model_ref && x.url == m.url) {
        return Err(format!("'{}' is already registered as {} ({})", m.model_ref, dup.id, dup.name));
    }
    Ok(m)
}

/// Apply a PATCH. Source and ref stay: a different model is a remove and an add.
fn patched(m: &ModelEntry, i: &ModelInput) -> Result<ModelEntry, String> {
    if i.source.as_deref().is_some_and(|s| s != m.source) || i.model_ref.as_deref().is_some_and(|r| r != m.model_ref) {
        return Err("source and ref cannot change; remove the model and add the new one".into());
    }
    let mut n = m.clone();
    if let Some(v) = &i.name {
        n.name = v.trim().to_string();
    }
    if let Some(t) = clean_tasks(i) {
        n.tasks = t;
    }
    if let Some(r) = &i.runs_on {
        n.runs_on = r.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    }
    if let Some(u) = &i.url {
        n.url = Some(u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty());
    }
    if let Some(k) = &i.api_key_env {
        n.api_key_env = Some(k.trim().to_string()).filter(|k| !k.is_empty());
    }
    if let Some(v) = &i.note {
        n.note = v.chars().take(200).collect();
    }
    validate_model(&n)?;
    Ok(n)
}

// ---------------------------------------------------------------------------
// Runners
// ---------------------------------------------------------------------------

struct Runner {
    kind: String,
    label: String,
    /// The models this runner's cache holds (what it has downloaded).
    models: Vec<String>,
    /// What it can run.
    tasks: Vec<String>,
    connected_at: Instant,
    last_seen: Instant,
    /// One open stream per window, oldest first, keyed by connection. The
    /// windows of one app share a runner id, so a second window must never
    /// end the first one's stream: EventSource reconnects, and the two then
    /// replace each other forever (2026-12-16, 3,907 connects in an hour, with
    /// jobs lost in the gaps). Empty once every window has gone.
    windows: Vec<(u64, mpsc::Sender<Value>)>,
    /// Its page confirms each job (older pages do not).
    acks: bool,
    /// It left a job unconfirmed or unanswered, so it is probably asleep.
    /// Used only when nothing else fits. Cleared when it posts or reconnects.
    quiet: bool,
    /// Connects since `burst_at`, so a reconnect storm is logged.
    burst: u32,
    burst_at: Instant,
}

/// A job waiting for its answer: who waits, and which window holds it.
struct PendingJob {
    answer: oneshot::Sender<Value>,
    ack: Option<oneshot::Sender<()>>,
    runner: String,
    conn: u64,
    msg: Value,
}

#[derive(Default)]
struct Registry {
    runners: HashMap<String, Runner>,
    pending: HashMap<String, PendingJob>,
}

fn reg() -> &'static Mutex<Registry> {
    static R: OnceLock<Mutex<Registry>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Registry::default()))
}

fn lock() -> std::sync::MutexGuard<'static, Registry> {
    reg().lock().unwrap_or_else(|e| e.into_inner())
}

fn split_list(s: &str, max: usize) -> Vec<String> {
    s.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).take(max).collect()
}

#[derive(Deserialize)]
struct ConnectQ {
    id: String,
    kind: String,
    #[serde(default)]
    label: String,
    /// Comma-separated models this runner has cached.
    #[serde(default)]
    models: String,
    /// Comma-separated tasks it runs (an older window sends none: classify).
    #[serde(default)]
    tasks: String,
    /// "1" when the page confirms each job it receives.
    #[serde(default)]
    ack: String,
}

async fn runner_connect(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Query(q): Query<ConnectQ>) -> Response {
    if let Some(r) = refuse_non_owner(&state, &headers, &uri) {
        return r;
    }
    if q.id.trim().is_empty() || q.id.len() > 100 || !KINDS.contains(&q.kind.as_str()) {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "id (<=100 chars) and kind (browser|ios|mac) are required"}))).into_response();
    }
    let (tx, rx) = mpsc::channel::<Value>(32);
    let now = Instant::now();
    static CONN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let conn = CONN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let models = split_list(&q.models, 50);
    let mut tasks: Vec<String> = split_list(&q.tasks, 10).into_iter().filter(|t| TASKS.contains(&t.as_str())).collect();
    if tasks.is_empty() {
        tasks = vec!["classify".into()];
    }
    let windows = add_window(&q.id, Runner {
        kind: q.kind.clone(), label: q.label.chars().take(80).collect(), models, tasks, connected_at: now, last_seen: now,
        windows: vec![(conn, tx)], acks: q.ack == "1", quiet: false, burst: 0, burst_at: now,
    });
    tracing::info!(target: "amux::models", verdict = "model_runner_connected", runner = %q.id, kind = %q.kind, windows, "model runner connected");
    let hello = Event::default().data(json!({"type": "hello", "id": q.id}).to_string());
    let id = q.id.clone();
    // When the client goes away the stream is dropped; Guard marks the runner gone.
    // Only this connection: the device's other windows stay connected.
    struct Guard(String, u64);
    impl Drop for Guard {
        fn drop(&mut self) {
            let left = mark_stream_closed(&self.0, self.1);
            tracing::info!(target: "amux::models", verdict = "model_runner_disconnected", runner = %self.0,
                windows_left = left, "model runner stream closed");
        }
    }
    let guard = Guard(id, conn);
    let jobs = futures::stream::unfold((rx, guard), |(mut rx, g)| async move {
        let v = rx.recv().await?;
        Some((Ok::<_, std::convert::Infallible>(Event::default().data(v.to_string())), (rx, g)))
    });
    use futures::StreamExt;
    Sse::new(futures::stream::iter(std::iter::once(Ok::<_, std::convert::Infallible>(hello))).chain(jobs))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)).event(Event::default().data(json!({"type": "ping"}).to_string())))
        .into_response()
}

#[derive(Deserialize)]
struct ResultBody {
    job: String,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    output: Value,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    run_ms: Option<f64>,
    /// The runner's cached models, refreshed with every answer.
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default)]
    runner: Option<String>,
    /// Only "I have this job": the answer comes in a later post.
    #[serde(default)]
    ack: bool,
}

async fn runner_result(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Json(b): Json<ResultBody>) -> Response {
    if let Some(r) = refuse_non_owner(&state, &headers, &uri) {
        return r;
    }
    let tx = {
        let mut r = lock();
        if let Some(run) = b.runner.as_ref().and_then(|id| r.runners.get_mut(id)) {
            run.quiet = false;
            if let Some(models) = &b.models {
                run.models = models.iter().take(50).cloned().collect();
                run.last_seen = Instant::now();
            }
        }
        if b.ack {
            if let Some(a) = r.pending.get_mut(&b.job).and_then(|p| p.ack.take()) {
                if a.send(()).is_err() {
                    tracing::debug!(target: "amux::models", verdict = "model_job_ack_unclaimed", job = %b.job, "the caller had already gone");
                }
            }
            return Json(json!({"ok": true})).into_response();
        }
        r.pending.remove(&b.job).map(|p| p.answer)
    };
    match tx {
        Some(tx) => {
            if tx.send(json!({"ok": b.ok, "output": b.output, "error": b.error, "model": b.model, "run_ms": b.run_ms})).is_err() {
                // The caller stopped waiting between our lookup and the answer.
                tracing::info!(target: "amux::models", verdict = "model_runner_answer_unclaimed", job = %b.job,
                    "model runner answered a job nobody is waiting for");
                return (StatusCode::GONE, Json(json!({"ok": false, "error": "the caller stopped waiting for this job"}))).into_response();
            }
            Json(json!({"ok": true})).into_response()
        }
        None => (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": "no such job (it timed out or was answered)"}))).into_response(),
    }
}

fn next_job_id() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("job_{t:x}_{n}")
}

/// Runners execute jobs and answer them, so only the owner's own windows may
/// be one (a worker posing as a runner would see every input and could answer).
/// The same check guards registry changes and downloads.
fn refuse_non_owner(state: &AppState, headers: &HeaderMap, uri: &axum::http::Uri) -> Option<Response> {
    let owner = match &state.auth_token {
        Some(expected) => super::auth::provided_owner_token(headers, uri)
            .is_some_and(|t| super::auth::constant_time_eq(t.as_bytes(), expected.as_bytes())),
        None => !headers.contains_key("x-amux-session") && !headers.contains_key("x-amux-worker"),
    };
    if owner {
        return None;
    }
    tracing::warn!(target: "amux::models", verdict = "model_runner_refused", path = %uri.path(), "models: owner credential required");
    Some((StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "owner_only",
        "error": "only the owner's own amux windows can do this (owner bearer required); workers can list models and run them"}))).into_response())
}

/// More connects than this in a minute from one device is a reconnect loop.
const STORM_CONNECTS: u32 = 20;

/// A window connected. It joins the windows its device already has open and
/// takes over any job whose window is gone. Returns how many are open.
fn add_window(id: &str, mut new: Runner) -> usize {
    let mut r = lock();
    if let Some(old) = r.runners.remove(id) {
        let mut windows = old.windows;
        windows.append(&mut new.windows);
        new.windows = windows;
        if old.burst_at.elapsed() < Duration::from_secs(60) {
            new.burst = old.burst;
            new.burst_at = old.burst_at;
        }
    }
    new.burst += 1;
    if new.burst == STORM_CONNECTS {
        tracing::warn!(target: "amux::models", verdict = "model_runner_reconnect_storm", runner = %id, connects = new.burst,
            windows = new.windows.len(), "a model runner keeps reconnecting; jobs sent to it may be slow or lost");
    }
    let n = new.windows.len();
    r.runners.insert(id.to_string(), new);
    rehome_jobs(&mut r, id);
    n
}

/// One window's stream closed. Its device's other windows stay online and take
/// over its jobs. Returns how many windows are left.
fn mark_stream_closed(id: &str, conn: u64) -> usize {
    let mut r = lock();
    let Some(run) = r.runners.get_mut(id) else { return 0 };
    run.windows.retain(|(c, _)| *c != conn);
    let left = run.windows.len();
    if left == 0 {
        run.last_seen = Instant::now();
    }
    rehome_jobs(&mut r, id);
    left
}

/// Send each of this device's jobs whose window has gone to its newest open
/// window. The page ignores a job it is already running, and the first answer
/// wins, so a window that only lost its stream does no work twice.
fn rehome_jobs(r: &mut Registry, id: &str) {
    let Registry { runners, pending } = r;
    let Some(run) = runners.get(id) else { return };
    let Some((conn, tx)) = run.windows.last() else { return };
    for (job, p) in pending.iter_mut().filter(|(_, p)| p.runner == id) {
        if run.windows.iter().any(|(c, _)| *c == p.conn) {
            continue;
        }
        let sent = tx.try_send(p.msg.clone()).is_ok();
        if sent {
            p.conn = *conn;
        }
        tracing::info!(target: "amux::models", verdict = "model_job_rehomed", runner = %id, job = %job, sent,
            "the window holding this job closed; it went to another window");
    }
}

/// The newest open window of a device.
fn runner_tx(id: &str) -> Option<(u64, mpsc::Sender<Value>)> {
    lock().runners.get(id).and_then(|r| r.windows.last().cloned())
}

// ---------------------------------------------------------------------------
// Runtimes
// ---------------------------------------------------------------------------

/// One place a model can run, as routing sees it.
#[derive(Clone, Debug)]
pub(crate) struct RuntimeInfo {
    pub id: String,
    /// server | endpoint | browser | ios | mac
    pub kind: String,
    pub label: String,
    pub available: bool,
    /// Models installed or cached there (Ollama tags, runner cache).
    pub installed: Vec<String>,
    pub tasks: Vec<String>,
    pub why: Option<String>,
    /// Open, but it did not answer its last job: a last resort.
    pub quiet: bool,
    /// Seconds since it connected (runners), for "newest of a kind".
    pub age_s: u64,
}

fn is_runner_kind(kind: &str) -> bool {
    KINDS.contains(&kind)
}

pub(crate) fn runtime_runs_source(kind: &str, source: &str) -> bool {
    match source {
        "ollama" => kind == "server",
        "openai" => kind == "endpoint",
        "hf" => is_runner_kind(kind),
        _ => false,
    }
}

/// May this model run on this runtime: its source fits and runs_on allows it.
pub(crate) fn allowed_on(m: &ModelEntry, rt: &RuntimeInfo) -> bool {
    runtime_runs_source(&rt.kind, &m.source)
        && (m.runs_on.is_empty()
            || m.runs_on.iter().any(|s| s == &rt.id || s == &rt.kind || (s == "device" && is_runner_kind(&rt.kind))))
}

async fn ollama_models() -> Result<Vec<Value>, String> {
    let r = http().get(format!("{}/api/tags", ollama_base())).timeout(Duration::from_secs(3)).send().await.map_err(|e| e.to_string())?;
    let v: Value = r.json().await.map_err(|e| e.to_string())?;
    Ok(v["models"].as_array().cloned().unwrap_or_default().into_iter()
        .map(|m| json!({"name": m["name"], "size": m["size"], "family": m["details"]["family"], "parameters": m["details"]["parameter_size"]}))
        .collect())
}

/// Every runtime now: server, endpoint, then live runners, newest first.
/// Also returns the raw Ollama model rows for the listing.
async fn runtime_snapshot() -> (Vec<RuntimeInfo>, Vec<Value>) {
    let ollama = ollama_models().await;
    let (avail, rows, why) = match ollama {
        Ok(rows) => (true, rows, None),
        Err(e) => (false, vec![], Some(format!("Ollama is not reachable at {}: {e}. Install it (brew install ollama) and run `ollama serve`.", ollama_base()))),
    };
    let mut list = vec![
        RuntimeInfo {
            id: "server".into(), kind: "server".into(), label: "This server (Ollama)".into(), available: avail,
            installed: rows.iter().filter_map(|m| m["name"].as_str().map(String::from)).collect(),
            tasks: TASKS.iter().map(|t| t.to_string()).collect(), why, quiet: false, age_s: 0,
        },
        RuntimeInfo {
            id: "endpoint".into(), kind: "endpoint".into(), label: "OpenAI-compatible endpoints".into(), available: true,
            installed: vec![], tasks: TASKS.iter().map(|t| t.to_string()).collect(), why: None, quiet: false, age_s: 0,
        },
    ];
    let now = Instant::now();
    let mut runners: Vec<RuntimeInfo> = {
        let r = lock();
        r.runners.iter()
            .filter(|(_, run)| !run.windows.is_empty() || now.duration_since(run.last_seen) < RUNNER_STALE)
            .map(|(id, run)| RuntimeInfo {
                id: id.clone(), kind: run.kind.clone(), label: run.label.clone(), available: !run.windows.is_empty() && !run.quiet,
                installed: run.models.clone(), tasks: run.tasks.clone(), quiet: run.quiet && !run.windows.is_empty(),
                why: (run.quiet && !run.windows.is_empty()).then(|| "open, but it did not answer its last job. It may be asleep; bring amux to the front there.".to_string()),
                age_s: now.duration_since(run.connected_at).as_secs(),
            })
            .collect()
    };
    runners.sort_by_key(|r| r.age_s);
    list.extend(runners);
    (list, rows)
}

fn runtime_json(rt: &RuntimeInfo, models: &[ModelEntry], ollama_rows: &[Value]) -> Value {
    let (runtime, sources) = match rt.kind.as_str() {
        "server" => ("ollama", vec!["ollama"]),
        "endpoint" => ("openai", vec!["openai"]),
        _ => ("transformers.js", vec!["hf"]),
    };
    let registered: Vec<Value> = models.iter().filter(|m| allowed_on(m, rt)).map(|m| {
        let installed = if rt.kind == "endpoint" { Value::Null } else { json!(rt.installed.contains(&m.model_ref)) };
        json!({"id": m.id, "name": m.name, "ref": m.model_ref, "tasks": m.tasks, "installed": installed, "url": m.url})
    }).collect();
    // `models` keeps its old meaning for older callers: what is there now.
    let installed: Vec<Value> = if rt.kind == "server" { ollama_rows.to_vec() } else { rt.installed.iter().map(|m| json!({"name": m})).collect() };
    let mut v = json!({
        "id": rt.id, "kind": rt.kind, "label": rt.label, "available": rt.available, "runtime": runtime,
        "sources": sources, "tasks": rt.tasks, "models": installed, "registered": registered,
    });
    if rt.kind == "server" {
        v["url"] = json!(ollama_base());
        v["default_model"] = json!(DEFAULT_OLLAMA_MODEL);
    }
    if is_runner_kind(&rt.kind) {
        v["connected_s"] = json!(rt.age_s);
    }
    if let Some(w) = &rt.why {
        v["why"] = json!(w);
    }
    v
}

async fn runtimes(State(state): State<AppState>) -> Response {
    let models = registry_or_seeds(&state);
    let (list, rows) = runtime_snapshot().await;
    let out: Vec<Value> = list.iter().map(|rt| runtime_json(rt, &models, &rows)).collect();
    Json(json!({"ok": true, "measured": true, "n_considered": out.len(), "targets": out.clone(), "runtimes": out})).into_response()
}

fn model_json(m: &ModelEntry, rts: &[RuntimeInfo]) -> Value {
    let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
    let where_: Vec<Value> = rts.iter().filter(|rt| allowed_on(m, rt)).map(|rt| json!({
        "id": rt.id, "kind": rt.kind, "label": rt.label, "available": rt.available,
        "installed": if rt.kind == "endpoint" { Value::Null } else { json!(rt.installed.contains(&m.model_ref)) },
    })).collect();
    v["runtimes"] = json!(where_);
    v["runnable"] = json!(rts.iter().any(|rt| rt.available && allowed_on(m, rt)));
    v
}

async fn list_models(State(state): State<AppState>) -> Response {
    let (stored, why) = match read_registry(&state) {
        Ok(m) => (m, None),
        Err(e) => (seed_models(), Some(e)),
    };
    let (rts, _) = runtime_snapshot().await;
    let models: Vec<Value> = stored.iter().map(|m| model_json(m, &rts)).collect();
    let mut v = json!({"ok": true, "measured": why.is_none(), "n_considered": models.len(), "models": models,
        "tasks": TASKS, "sources": SOURCES});
    if let Some(w) = why {
        v["why_unmeasured"] = json!(w);
    }
    Json(v).into_response()
}

async fn add_model(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Json(b): Json<ModelInput>) -> Response {
    if let Some(r) = refuse_non_owner(&state, &headers, &uri) {
        return r;
    }
    edit_registry(&state, "add", Box::new(move |models| {
        let m = new_model_from(&b, models).map_err(|e| {
            let st = if e.contains("already registered") { StatusCode::CONFLICT } else { StatusCode::BAD_REQUEST };
            (st, "invalid_model", e)
        })?;
        let v = json!({"ok": true, "model": m});
        models.push(m);
        Ok(v)
    })).await
}

async fn patch_model(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Path(id): Path<String>, Json(b): Json<ModelInput>) -> Response {
    if let Some(r) = refuse_non_owner(&state, &headers, &uri) {
        return r;
    }
    edit_registry(&state, "update", Box::new(move |models| {
        let at = models.iter().position(|m| m.id == id).ok_or((StatusCode::NOT_FOUND, "unknown_model", format!("no model '{id}'")))?;
        let n = patched(&models[at], &b).map_err(|e| (StatusCode::BAD_REQUEST, "invalid_model", e))?;
        models[at] = n.clone();
        Ok(json!({"ok": true, "model": n}))
    })).await
}

async fn delete_model(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Path(id): Path<String>) -> Response {
    if let Some(r) = refuse_non_owner(&state, &headers, &uri) {
        return r;
    }
    edit_registry(&state, "remove", Box::new(move |models| {
        let at = models.iter().position(|m| m.id == id).ok_or((StatusCode::NOT_FOUND, "unknown_model", format!("no model '{id}'")))?;
        let gone = models.remove(at);
        Ok(json!({"ok": true, "removed": gone.id, "n_left": models.len()}))
    })).await
}

// ---------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub(crate) struct Refusal {
    pub status: u16,
    pub code: &'static str,
    pub error: String,
}

fn refuse(status: u16, code: &'static str, error: impl Into<String>) -> Refusal {
    Refusal { status, code, error: error.into() }
}

/// Resolve a target string to a runtime. A kind picks the newest LIVE runner
/// of that kind that `fits`; `device` any runner kind.
fn resolve_target<'a>(target: &str, rts: &'a [RuntimeInfo], fits: &dyn Fn(&RuntimeInfo) -> bool) -> Option<&'a RuntimeInfo> {
    if let Some(rt) = rts.iter().find(|r| r.id == target) {
        return Some(rt);
    }
    let kind_match = |r: &&RuntimeInfo| (r.kind == target || (target == "device" && is_runner_kind(&r.kind))) && is_runner_kind(&r.kind);
    // runtimes are listed newest first, so the first match is the newest.
    rts.iter().filter(kind_match).find(|r| r.available && fits(r))
        .or_else(|| rts.iter().filter(kind_match).find(|r| r.available))
        .or_else(|| rts.iter().filter(kind_match).find(|r| r.quiet && fits(r)))
}

fn no_runner_error(target: &str) -> String {
    format!("no open amux window is serving models as '{target}'. Open amux there and turn on Models > Run models on this device.")
}

/// Where this model runs for this request. Never sends a model where its
/// source cannot run or where runs_on does not allow it.
pub(crate) fn plan_run<'a>(m: &ModelEntry, target: Option<&str>, rts: &'a [RuntimeInfo]) -> Result<&'a RuntimeInfo, Refusal> {
    match target.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => {
            let rt = match resolve_target(t, rts, &|r| allowed_on(m, r)) {
                Some(rt) => rt,
                None if t == "server" || t == "endpoint" => return Err(refuse(404, "no_runtime", format!("the {t} runtime is not available"))),
                None => return Err(refuse(404, "runtime_offline", no_runner_error(t))),
            };
            if !runtime_runs_source(&rt.kind, &m.source) {
                return Err(refuse(400, "wrong_runtime", format!("{} ({}) cannot run on '{}': {}", m.name, m.model_ref, rt.id, source_home(&m.source))));
            }
            if !allowed_on(m, rt) {
                return Err(refuse(403, "not_allowed_here", format!("{} may run only on {}; change where it runs in Models, or pick one of those",
                    m.name, m.runs_on.join(", "))));
            }
            if !rt.available && !rt.quiet {
                let msg = if rt.kind == "server" { rt.why.clone().unwrap_or_else(|| "Ollama is not running".into()) } else { no_runner_error(t) };
                return Err(refuse(404, "runtime_offline", msg));
            }
            Ok(rt)
        }
        None => {
            let ok: Vec<&RuntimeInfo> = rts.iter().filter(|r| allowed_on(m, r)).collect();
            // Prefer a runtime that already has it, then any live one.
            ok.iter().find(|r| r.available && r.installed.contains(&m.model_ref)).or_else(|| ok.iter().find(|r| r.available))
                .or_else(|| ok.iter().find(|r| r.quiet)).copied()
                .ok_or_else(|| {
                    let names: Vec<&str> = ok.iter().map(|r| r.id.as_str()).collect();
                    refuse(404, "runtime_offline", if names.is_empty() {
                        format!("nothing can run {} now: {}. Open amux on a device and turn on Models > Run models on this device.", m.name, source_home(&m.source))
                    } else {
                        format!("{} may run on {}, and none of them is available now", m.name, names.join(", "))
                    })
                })
        }
    }
}

#[derive(Deserialize, Default)]
pub(crate) struct InferBody {
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub input: String,
    #[serde(default)]
    pub labels: Vec<String>,
}

/// The model, runtime and task for a run request. Pure, so routing is tested
/// without a server.
pub(crate) fn resolve_run<'a>(b: &InferBody, models: &[ModelEntry], rts: &'a [RuntimeInfo]) -> Result<(ModelEntry, &'a RuntimeInfo, String), Refusal> {
    let target = b.target.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let want_task = b.task.as_deref().map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty());
    if let Some(t) = &want_task {
        if !TASKS.contains(&t.as_str()) {
            return Err(refuse(400, "bad_task", "task must be generate, classify or embed"));
        }
    }
    let model_key = b.model.as_deref().map(str::trim).filter(|m| !m.is_empty());
    let model: ModelEntry = match model_key {
        Some(k) => match find_model(models, k) {
            Some(m) => m.clone(),
            None => {
                // Not registered, but present where the caller is pointing:
                // an Ollama tag pulled on the server, or a model a runner holds.
                let rt = target.and_then(|t| resolve_target(t, rts, &|_| true));
                match rt {
                    Some(rt) if rt.installed.iter().any(|x| x == k) && (rt.kind == "server" || is_runner_kind(&rt.kind)) => ModelEntry {
                        id: k.into(), name: k.into(), source: if rt.kind == "server" { "ollama" } else { "hf" }.into(), model_ref: k.into(),
                        tasks: if rt.kind == "server" { TASKS.iter().map(|t| t.to_string()).collect() } else { vec![want_task.clone().unwrap_or_else(|| "classify".into())] },
                        runs_on: vec![], url: None, api_key_env: None, note: String::new(), seeded: false,
                    },
                    _ => {
                        let known: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
                        return Err(refuse(404, "unknown_model", format!(
                            "no model '{k}' is registered. Add it in Models > Add model (or POST /api/inference/models). Registered: {}",
                            if known.is_empty() { "none".to_string() } else { known.join(", ") })));
                    }
                }
            }
        },
        None => {
            // The old shape: no model. The target's default, else the first
            // registered model for the task that can run now.
            let task = want_task.clone().unwrap_or_else(|| "classify".into());
            let t = target.unwrap_or("server");
            let candidates: Vec<&ModelEntry> = models.iter().filter(|m| m.tasks.contains(&task)).collect();
            let fits = |m: &ModelEntry| plan_run(m, Some(t), rts).is_ok();
            match candidates.iter().find(|m| fits(m)) {
                Some(m) => (*m).clone(),
                None if t == "server" => ModelEntry {
                    id: DEFAULT_OLLAMA_MODEL.into(), name: DEFAULT_OLLAMA_MODEL.into(), source: "ollama".into(), model_ref: DEFAULT_OLLAMA_MODEL.into(),
                    tasks: TASKS.iter().map(|t| t.to_string()).collect(), runs_on: vec![], url: None, api_key_env: None, note: String::new(), seeded: false,
                },
                None => {
                    // Say why: the runtime is missing, or nothing registered fits it.
                    if let Some(m) = candidates.first() {
                        plan_run(m, Some(t), rts)?;
                    }
                    return Err(refuse(404, "no_model_for_task", format!("no registered model can {task} on '{t}'. Add one in Models > Add model.")));
                }
            }
        }
    };
    let task = want_task.unwrap_or_else(|| model.tasks.first().cloned().unwrap_or_else(|| "classify".into()));
    if !model.tasks.contains(&task) {
        return Err(refuse(400, "task_not_supported", format!("{} does {}; it cannot {task}", model.name, model.tasks.join(", "))));
    }
    let rt = plan_run(&model, target, rts)?;
    Ok((model, rt, task))
}

// ---------------------------------------------------------------------------
// Output: one shape from every runtime
// ---------------------------------------------------------------------------

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// The output every caller sees, from whatever a runtime answered. None when
/// the answer has nothing usable for the task: the caller gets an error
/// rather than an empty "success" (the Models tab once rendered a queued
/// placeholder as the word "undefined").
pub(crate) fn normalize_output(task: &str, raw: &Value) -> Option<Value> {
    match task {
        "generate" => {
            let text = raw["text"].as_str()
                .or_else(|| raw.as_str())
                .or_else(|| raw[0]["generated_text"].as_str())
                .or_else(|| raw["choices"][0]["message"]["content"].as_str())
                .or_else(|| raw["message"]["content"].as_str())?;
            Some(json!({"text": text}))
        }
        "classify" => {
            let mut pairs: Vec<(String, f64)> = Vec::new();
            // {labels: [...], scores: [...]} (zero-shot pipeline)
            if let (Some(ls), Some(ss)) = (raw["labels"].as_array(), raw["scores"].as_array()) {
                for (l, s) in ls.iter().zip(ss) {
                    if let (Some(l), Some(s)) = (l.as_str(), s.as_f64()) {
                        pairs.push((l.to_string(), s));
                    }
                }
            }
            // [{label, score}] (text-classification pipeline)
            if pairs.is_empty() {
                if let Some(arr) = raw.as_array() {
                    for x in arr {
                        if let (Some(l), Some(s)) = (x["label"].as_str(), x["score"].as_f64()) {
                            pairs.push((l.to_string(), s));
                        }
                    }
                }
            }
            // {label, scores: {label: score}} (the normalized shape itself)
            if pairs.is_empty() {
                if let Some(obj) = raw["scores"].as_object() {
                    for (l, s) in obj {
                        if let Some(s) = s.as_f64() {
                            pairs.push((l.clone(), s));
                        }
                    }
                }
            }
            pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            let label = raw["label"].as_str().map(String::from).filter(|l| !l.trim().is_empty()).or_else(|| pairs.first().map(|p| p.0.clone()))?;
            let mut scores = serde_json::Map::new();
            for (l, s) in &pairs {
                scores.insert(l.clone(), json!(round3(*s)));
            }
            let mut v = json!({"label": label});
            if !scores.is_empty() {
                v["scores"] = Value::Object(scores);
            }
            Some(v)
        }
        "embed" => {
            let arr = [&raw["embedding"], &raw["embeddings"][0], &raw["data"][0]["embedding"], raw]
                .into_iter().find_map(|v| v.as_array().filter(|a| !a.is_empty() && a.iter().all(|x| x.is_number())))?;
            Some(json!({"dims": arr.len(), "embedding": arr}))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Inference
// ---------------------------------------------------------------------------

fn classify_system_prompt(labels: &[String]) -> String {
    format!("You are a text classifier. Pick the single best label for the user's text from this list: {}. Reply as JSON: {{\"label\": \"<one of the labels>\"}}.",
        labels.join(", "))
}

/// The Ollama request for one classification: the reply is constrained to a
/// JSON object whose `label` is one of `labels`, so even a 135M model answers
/// with a valid label.
pub(crate) fn ollama_classify_request(model: &str, input: &str, labels: &[String]) -> Value {
    json!({
        "model": model,
        "stream": false,
        "options": {"temperature": 0},
        "format": {"type": "object", "properties": {"label": {"type": "string", "enum": labels}}, "required": ["label"]},
        "messages": [
            {"role": "system", "content": classify_system_prompt(labels)},
            {"role": "user", "content": input},
        ],
    })
}

/// The label from a model's reply text, only if it is one of `labels`: the
/// JSON `{"label": ...}` it was asked for, else a label named in the text.
pub(crate) fn label_from_text(content: &str, labels: &[String]) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<Value>(content.trim()) {
        if let Some(l) = v["label"].as_str() {
            return labels.iter().find(|x| x.eq_ignore_ascii_case(l.trim())).cloned();
        }
    }
    let low = content.to_lowercase();
    labels.iter().filter_map(|l| low.find(&l.to_lowercase()).map(|at| (at, l))).min_by_key(|(at, _)| *at).map(|(_, l)| l.clone())
}

/// The label from an Ollama chat reply, only if it is one of `labels`.
pub(crate) fn parse_ollama_label(reply: &Value, labels: &[String]) -> Option<String> {
    let content = reply["message"]["content"].as_str()?;
    let v: Value = serde_json::from_str(content.trim()).ok()?;
    let l = v["label"].as_str()?.trim();
    labels.iter().find(|x| x.eq_ignore_ascii_case(l)).cloned()
}

async fn infer_ollama(model: &str, task: &str, input: &str, labels: &[String]) -> Result<Value, String> {
    let (path, body) = match task {
        "classify" => ("chat", ollama_classify_request(model, input, labels)),
        "embed" => ("embed", json!({"model": model, "input": input})),
        _ => ("chat", json!({"model": model, "stream": false, "messages": [{"role": "user", "content": input}]})),
    };
    let r = http().post(format!("{}/api/{path}", ollama_base())).json(&body).send().await.map_err(|e| format!("Ollama is not reachable: {e}"))?;
    let status = r.status();
    let v: Value = r.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        let e = v["error"].as_str().map(String::from).unwrap_or_else(|| format!("Ollama answered {status}"));
        return Err(if e.contains("not found") { format!("{e}. Install it on the server first (Models > Install, or ollama pull {model})") } else { e });
    }
    match task {
        "classify" => {
            let label = parse_ollama_label(&v, labels).ok_or_else(|| format!("the model did not answer with a label: {}", v["message"]["content"]))?;
            Ok(json!({"label": label}))
        }
        "embed" => Ok(v),
        _ => Ok(json!({"text": v["message"]["content"]})),
    }
}

async fn infer_openai(m: &ModelEntry, task: &str, input: &str, labels: &[String]) -> Result<Value, String> {
    let base = m.url.as_deref().unwrap_or("").trim_end_matches('/');
    let mut req = match task {
        "embed" => http().post(format!("{base}/embeddings")).json(&json!({"model": m.model_ref, "input": input})),
        "classify" => http().post(format!("{base}/chat/completions")).json(&json!({"model": m.model_ref, "temperature": 0, "messages": [
            {"role": "system", "content": classify_system_prompt(labels)}, {"role": "user", "content": input}]})),
        _ => http().post(format!("{base}/chat/completions")).json(&json!({"model": m.model_ref, "messages": [{"role": "user", "content": input}]})),
    };
    if let Some(name) = &m.api_key_env {
        match std::env::var(name) {
            Ok(k) if !k.is_empty() => req = req.bearer_auth(k),
            _ => return Err(format!("{name} is not set in the server's environment (~/.amux/server.env)")),
        }
    }
    let r = req.send().await.map_err(|e| format!("the endpoint {base} is not reachable: {e}"))?;
    let status = r.status();
    let v: Value = r.json().await.map_err(|e| format!("the endpoint answered {status} without JSON: {e}"))?;
    if !status.is_success() {
        return Err(v["error"]["message"].as_str().or(v["error"].as_str()).map(String::from).unwrap_or_else(|| format!("the endpoint answered {status}")));
    }
    if task == "classify" {
        let content = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
        let label = label_from_text(content, labels).ok_or_else(|| format!("the model did not answer with one of the labels: {content}"))?;
        return Ok(json!({"label": label}));
    }
    Ok(v)
}

/// Send a job to a runner and wait for its answer.
async fn runner_job(runner: &str, msg: Value, timeout: Duration) -> Result<Value, JobFail> {
    runner_job_within(runner, msg, RUNNER_ACK, timeout).await
}

/// Why a job has no answer. `asleep`: the window never confirmed it, so no
/// work started and another runtime may take it.
#[derive(Debug)]
struct JobFail {
    asleep: bool,
    error: String,
}

impl From<String> for JobFail {
    fn from(error: String) -> Self {
        JobFail { asleep: false, error }
    }
}

/// Forget an unanswered job and stop preferring the window that left it.
fn give_up(runner: &str, job: &str, why: &'static str) {
    let mut r = lock();
    r.pending.remove(job);
    if let Some(run) = r.runners.get_mut(runner) {
        run.quiet = true;
    }
    tracing::warn!(target: "amux::models", verdict = "model_runner_not_answering", runner = %runner, job = %job, why,
        "a connected model runner did not take its job; others are preferred until it answers");
}

async fn runner_job_within(runner: &str, msg: Value, ack_within: Duration, timeout: Duration) -> Result<Value, JobFail> {
    let (conn, tx) = runner_tx(runner).ok_or_else(|| no_runner_error(runner))?;
    let job = next_job_id();
    let (answer, mut orx) = oneshot::channel();
    let (ack, mut acked) = oneshot::channel();
    let mut msg = msg;
    msg["type"] = json!("job");
    msg["job"] = json!(job);
    let acks = {
        let mut r = lock();
        r.pending.insert(job.clone(), PendingJob { answer, ack: Some(ack), runner: runner.to_string(), conn, msg: msg.clone() });
        r.runners.get(runner).is_some_and(|run| run.acks)
    };
    // A window that closed in between hands the job to another one: here if
    // its stream was already gone, in mark_stream_closed if it goes later.
    if tx.send(msg).await.is_err() {
        let mut r = lock();
        rehome_jobs(&mut r, runner);
        if r.pending.get(&job).is_some_and(|p| p.conn == conn) {
            r.pending.remove(&job);
            return Err("the runner went away before it got the job".to_string().into());
        }
    }
    let answered = |r: Result<Value, oneshot::error::RecvError>| match r {
        Ok(v) if v["ok"].as_bool() == Some(true) => Ok(v),
        Ok(v) => Err(v["error"].as_str().unwrap_or("the runner failed").to_string().into()),
        Err(_) => Err("the runner dropped the job".to_string().into()),
    };
    if acks {
        tokio::select! {
            r = &mut orx => return answered(r),
            _ = &mut acked => {}
            _ = tokio::time::sleep(ack_within) => {
                give_up(runner, &job, "no confirmation");
                return Err(JobFail { asleep: true, error: format!("'{runner}' is connected but did not take the job in {} s. \
                    The window may be asleep; bring amux to the front there, or pick another device.", ack_within.as_secs()) });
            }
        }
    }
    match tokio::time::timeout(timeout, orx).await {
        Ok(r) => answered(r),
        Err(_) => {
            give_up(runner, &job, "no answer");
            Err(format!("the runner did not answer in {} s", timeout.as_secs()).into())
        }
    }
}

async fn infer(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<InferBody>) -> Response {
    let caller = super::typing::actor(&headers);
    if b.input.trim().is_empty() || b.input.len() > 20_000 {
        return refusal(StatusCode::BAD_REQUEST, "bad_input", "input is required (at most 20000 characters)");
    }
    let labels: Vec<String> = b.labels.iter().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).take(50).collect();
    let models = registry_or_seeds(&state);
    let (rts, _) = runtime_snapshot().await;
    let (model, rt, task) = match resolve_run(&b, &models, &rts) {
        Ok(x) => x,
        Err(r) => {
            tracing::info!(target: "amux::models", verdict = "model_run_refused", code = r.code, model = ?b.model, target = ?b.target,
                caller = %caller, error = %r.error, "model run refused");
            let st = StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_REQUEST);
            return (st, Json(json!({"ok": false, "code": r.code, "target": b.target, "error": r.error}))).into_response();
        }
    };
    // Sentiment models answer with their own labels; only zero-shot and
    // language models need a list.
    let fixed_labels = model.source == "hf" && !model.model_ref.to_lowercase().contains("nli") && !model.model_ref.to_lowercase().contains("zero-shot");
    if task == "classify" && labels.len() < 2 && !fixed_labels {
        return refusal(StatusCode::BAD_REQUEST, "bad_labels", "classify needs at least two labels");
    }
    let started = Instant::now();
    let (mut target, mut kind) = (rt.id.clone(), rt.kind.clone());
    let mut ran_model = model.model_ref.clone();
    let mut tried: Vec<String> = vec![];
    let raw: Result<Value, String> = loop {
        match kind.as_str() {
            "server" => break infer_ollama(&model.model_ref, &task, &b.input, &labels).await,
            "endpoint" => break infer_openai(&model, &task, &b.input, &labels).await,
            _ => {}
        }
        let msg = json!({"op": "run", "task": task, "model": model.model_ref, "input": b.input, "labels": labels});
        match runner_job(&target, msg, RUNNER_TIMEOUT).await {
            Ok(v) => {
                if let Some(m) = v["model"].as_str() {
                    ran_model = m.to_string();
                }
                break Ok(v["output"].clone());
            }
            // Nothing started there. Unless the caller named that device,
            // the next one that fits takes it.
            Err(f) if f.asleep && b.target.as_deref().map(str::trim) != Some(target.as_str()) => {
                tried.push(target.clone());
                let (now, _) = runtime_snapshot().await;
                match plan_run(&model, b.target.as_deref(), &now) {
                    Ok(next) if !tried.contains(&next.id) => {
                        tracing::info!(target: "amux::models", verdict = "model_run_moved", from = %target, to = %next.id, "a sleeping runner's job went to another");
                        (target, kind) = (next.id.clone(), next.kind.clone());
                    }
                    _ => break Err(f.error),
                }
            }
            Err(f) => break Err(f.error),
        }
    };
    let ms = started.elapsed().as_millis() as u64;
    let outcome = raw.and_then(|v| normalize_output(&task, &v).ok_or_else(|| {
        let preview: String = v.to_string().chars().take(200).collect();
        tracing::warn!(target: "amux::models", verdict = "model_output_unusable", target = %target, kind = %kind, model = %ran_model,
            task = %task, raw = %preview, "model answered without a usable result");
        format!("{target} answered without a usable {task} result: {preview}")
    }));
    match outcome {
        Ok(output) => {
            tracing::info!(target: "amux::models", verdict = "model_infer", ok = true, target = %target, kind = %kind, model = %ran_model,
                task = %task, latency_ms = ms, caller = %caller, "model inference");
            Json(json!({"ok": true, "target": target, "kind": kind, "model": ran_model, "model_id": model.id, "model_name": model.name,
                "task": task, "latency_ms": ms, "output": output})).into_response()
        }
        Err(e) => {
            tracing::warn!(target: "amux::models", verdict = "model_infer", ok = false, target = %target, kind = %kind, model = %ran_model,
                task = %task, latency_ms = ms, caller = %caller, error = %e, "model inference failed");
            (StatusCode::BAD_GATEWAY, Json(json!({"ok": false, "code": "run_failed", "target": target, "kind": kind, "model": ran_model,
                "model_id": model.id, "task": task, "latency_ms": ms, "error": e}))).into_response()
        }
    }
}

#[derive(Deserialize)]
struct PullBody {
    model: String,
}

/// Start downloading an Ollama model, or join the download already running.
async fn pull_ollama(state: &AppState, m: &str) -> Response {
    if m.is_empty() || m.len() > 200 || m.contains(char::is_whitespace) {
        return refusal(StatusCode::BAD_REQUEST, "bad_model", "model name required");
    }
    super::ops::start_response(state, super::ops::Spec {
        kind: "model.pull", key: m, title: format!("Download {m}"), open: "#view=models", params: Value::Null,
    }).await
}

/// One attempt at a download (kind `model.pull`). Ollama keeps the layers it
/// has, so another attempt goes on from there.
pub(crate) fn run_pull(ctx: super::ops::Ctx) -> super::ops::Work {
    use super::ops::Fail;
    Box::pin(async move {
        let m = ctx.key.clone();
        let started = Instant::now();
        let mut r = http().post(format!("{}/api/pull", ollama_base())).json(&json!({"model": m, "stream": true}))
            // The shared client gives up after 10 minutes in all; a big model takes longer.
            .timeout(Duration::from_secs(6 * 3600)).send().await
            .map_err(|e| Fail::Retry(format!("Ollama is not reachable: {e}")))?;
        let st = r.status();
        if !st.is_success() {
            let v: Value = r.json().await.unwrap_or(Value::Null);
            let why = v["error"].as_str().map(String::from).unwrap_or_else(|| format!("Ollama answered {st}"));
            return Err(if st.is_server_error() && !pull_is_final(&why) { Fail::Retry(why) } else { Fail::Final(why) });
        }
        let mut buf = Vec::<u8>::new();
        loop {
            let chunk = tokio::time::timeout(PULL_QUIET, r.chunk()).await
                .map_err(|_| Fail::Retry(format!("the download said nothing for {} s", PULL_QUIET.as_secs())))?
                .map_err(|e| Fail::Retry(format!("the download was cut off: {e}")))?;
            let Some(chunk) = chunk else { break };
            buf.extend_from_slice(&chunk);
            while let Some(at) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=at).collect();
                let v: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
                if let Some(why) = v["error"].as_str() {
                    return Err(if pull_is_final(why) { Fail::Final(why.into()) } else { Fail::Retry(why.into()) });
                }
                if v["status"] == "success" {
                    let ms = started.elapsed().as_millis() as u64;
                    tracing::info!(target: "amux::models", verdict = "ollama_pull", ok = true, model = %m, took_ms = ms, "ollama model pulled");
                    return Ok(json!({"model": m, "target": "server", "took_ms": ms}));
                }
                ctx.progress(v["completed"].as_i64(), v["total"].as_i64(), v["status"].as_str().unwrap_or("")).await;
            }
        }
        Err(Fail::Retry("Ollama closed the download before it finished".into()))
    })
}

/// Silence this long is a stuck download. Checking a large file is quiet for a while.
const PULL_QUIET: Duration = Duration::from_secs(300);

/// A tag that does not exist will not exist on the next try either.
fn pull_is_final(why: &str) -> bool {
    let w = why.to_lowercase();
    ["not found", "does not exist", "invalid", "unauthorized", "no space left"].iter().any(|k| w.contains(k))
}

/// Download an Ollama model onto this server, in the background.
async fn ollama_pull(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Json(b): Json<PullBody>) -> Response {
    // A pull downloads gigabytes onto the owner's disk: the owner's call.
    if let Some(r) = refuse_non_owner(&state, &headers, &uri) {
        return r;
    }
    pull_ollama(&state, b.model.trim()).await
}

/// One attempt at having a runner fetch a model (kind `model.install`).
pub(crate) fn run_install(ctx: super::ops::Ctx) -> super::ops::Work {
    use super::ops::Fail;
    Box::pin(async move {
        let get = |k: &str| ctx.params[k].as_str().unwrap_or("").to_string();
        let (rt, model, task) = (get("target"), get("model"), get("task"));
        let started = Instant::now();
        let r = runner_job(&rt, json!({"op": "load", "task": task, "model": model}), RUNNER_TIMEOUT).await;
        let ms = started.elapsed().as_millis() as u64;
        tracing::info!(target: "amux::models", verdict = "model_install", ok = r.is_ok(), target = %rt, model = %model, took_ms = ms, "model install on a runner");
        r.map(|_| json!({"model": model, "target": rt, "took_ms": ms})).map_err(|e| Fail::Retry(e.error))
    })
}

#[derive(Deserialize, Default)]
struct InstallBody {
    #[serde(default)]
    target: Option<String>,
}

/// Put a registered model where it runs: an Ollama pull on the server, or a
/// runner downloading it into its cache.
async fn install_model(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Path(id): Path<String>,
    body: Option<Json<InstallBody>>) -> Response {
    if let Some(r) = refuse_non_owner(&state, &headers, &uri) {
        return r;
    }
    let target = body.and_then(|b| b.0.target);
    let models = registry_or_seeds(&state);
    let Some(m) = find_model(&models, &id).cloned() else {
        return refusal(StatusCode::NOT_FOUND, "unknown_model", format!("no model '{id}' is registered"));
    };
    let (rts, _) = runtime_snapshot().await;
    let rt = match plan_run(&m, target.as_deref(), &rts) {
        Ok(rt) => rt.clone(),
        Err(r) => return refusal(StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_REQUEST), r.code, r.error),
    };
    match rt.kind.as_str() {
        "server" => pull_ollama(&state, &m.model_ref).await,
        "endpoint" => refusal(StatusCode::BAD_REQUEST, "nothing_to_install", "the endpoint serves this model; there is nothing to install"),
        _ => {
            let task = m.tasks.first().cloned().unwrap_or_else(|| "classify".into());
            super::ops::start_response(&state, super::ops::Spec {
                kind: "model.install", key: &format!("{} on {}", m.model_ref, rt.id), title: format!("Install {} on {}", m.name, rt.label),
                open: "#view=models", params: json!({"target": rt.id, "model": m.model_ref, "task": task}),
            }).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(id: &str, kind: &str, available: bool, installed: &[&str], age: u64) -> RuntimeInfo {
        RuntimeInfo { id: id.into(), kind: kind.into(), label: id.into(), available, installed: installed.iter().map(|s| s.to_string()).collect(),
            tasks: TASKS.iter().map(|t| t.to_string()).collect(), why: None, quiet: false, age_s: age }
    }

    fn fleet() -> Vec<RuntimeInfo> {
        vec![
            rt("server", "server", true, &["smollm2:135m"], 0),
            rt("endpoint", "endpoint", true, &[], 0),
            rt("browser-new", "browser", true, &[], 5),
            rt("mac-1", "mac", true, &["Xenova/mobilebert-uncased-mnli"], 10),
            rt("browser-old", "browser", true, &[], 50),
        ]
    }

    fn body(model: Option<&str>, target: Option<&str>, task: Option<&str>) -> InferBody {
        InferBody { model: model.map(String::from), target: target.map(String::from), task: task.map(String::from), input: "x".into(), labels: vec!["a".into(), "b".into()] }
    }

    #[test]
    fn classify_request_constrains_to_labels() {
        let labels = vec!["positive".to_string(), "negative".to_string()];
        let r = ollama_classify_request("smollm2:135m", "great", &labels);
        assert_eq!(r["format"]["properties"]["label"]["enum"], json!(["positive", "negative"]));
        assert_eq!(r["stream"], false);
    }

    #[test]
    fn parse_label_only_accepts_listed_labels() {
        let labels = vec!["positive".to_string(), "negative".to_string()];
        let ok = json!({"message": {"content": "{\"label\": \"Positive\"}"}});
        assert_eq!(parse_ollama_label(&ok, &labels).as_deref(), Some("positive"));
        let bad = json!({"message": {"content": "{\"label\": \"meh\"}"}});
        assert_eq!(parse_ollama_label(&bad, &labels), None);
        let junk = json!({"message": {"content": "not json"}});
        assert_eq!(parse_ollama_label(&junk, &labels), None);
        assert_eq!(label_from_text("I'd say Negative, mostly.", &labels).as_deref(), Some("negative"));
        assert_eq!(label_from_text("{\"label\":\"meh\"}", &labels), None);
    }

    #[test]
    fn the_registry_seeds_until_changed_and_refuses_an_unreadable_store() {
        let seeds = parse_registry(None).unwrap();
        assert!(seeds.iter().all(|m| m.seeded && validate_model(m).is_ok()), "every seed is a valid, removable entry");
        assert!(seeds.iter().any(|m| m.tasks.contains(&"embed".to_string())));
        let doc = serde_json::to_string(&RegistryDoc { version: 1, models: vec![] }).unwrap();
        assert_eq!(parse_registry(Some(&doc)).unwrap(), vec![], "an emptied registry stays empty; the seeds do not come back");
        assert!(parse_registry(Some("{not json")).is_err(), "a write must never replace a registry it could not read");
        // The stored shape spells the ref field `ref`.
        let v = serde_json::to_value(&seeds[0]).unwrap();
        assert_eq!(v["ref"], json!(DEFAULT_OLLAMA_MODEL));
    }

    #[test]
    fn adding_a_model_checks_every_field_and_says_what_to_fix() {
        let seeds = seed_models();
        let add = |f: &dyn Fn(&mut ModelInput)| {
            let mut i = ModelInput { name: Some("Qwen small".into()), source: Some("ollama".into()), model_ref: Some("qwen2.5:0.5b".into()),
                task: Some("generate".into()), ..Default::default() };
            f(&mut i);
            new_model_from(&i, &seeds)
        };
        let ok = add(&|_| {}).unwrap();
        assert_eq!(ok.id, "qwen-small");
        assert_eq!(ok.tasks, vec!["generate"]);
        assert!(add(&|i| i.source = Some("pytorch".into())).unwrap_err().contains("source must be"));
        assert!(add(&|i| i.model_ref = Some("has space".into())).unwrap_err().contains("ref is required"));
        assert!(add(&|i| i.task = Some("dance".into())).unwrap_err().contains("not one amux runs"));
        assert!(add(&|i| i.task = None).unwrap_err().contains("at least one task"));
        assert!(add(&|i| i.runs_on = Some(vec!["mac".into()])).unwrap_err().contains("an Ollama model runs on server"));
        assert!(add(&|i| { i.source = Some("openai".into()); }).unwrap_err().contains("needs url"));
        let ep = add(&|i| { i.source = Some("openai".into()); i.url = Some("http://127.0.0.1:8080/v1/".into()); i.api_key_env = Some("LOCAL_KEY".into()); }).unwrap();
        assert_eq!(ep.url.as_deref(), Some("http://127.0.0.1:8080/v1"));
        assert!(add(&|i| { i.source = Some("openai".into()); i.url = Some("http://x/v1".into()); i.api_key_env = Some("sk-123".into()); })
            .unwrap_err().contains("NAME of a server environment variable"));
        let dup = ModelInput { name: Some("Again".into()), source: Some("hf".into()), model_ref: Some("Xenova/mobilebert-uncased-mnli".into()),
            task: Some("classify".into()), ..Default::default() };
        assert!(new_model_from(&dup, &seeds).unwrap_err().contains("already registered as mobilebert-zero-shot"));
        // A second entry with the same name gets its own id.
        let mut more = seeds.clone();
        more.push(ok);
        assert_eq!(add(&|_| {}).map(|m| m.id).ok(), Some("qwen-small".into()));
        let i = ModelInput { name: Some("Qwen small".into()), source: Some("ollama".into()), model_ref: Some("qwen2.5:1.5b".into()), task: Some("generate".into()), ..Default::default() };
        assert_eq!(new_model_from(&i, &more).unwrap().id, "qwen-small-2");
    }

    #[test]
    fn a_patch_changes_where_it_runs_but_not_what_it_is() {
        let m = seed_models().into_iter().find(|m| m.id == "mobilebert-zero-shot").unwrap();
        let n = patched(&m, &ModelInput { runs_on: Some(vec!["mac".into()]), ..Default::default() }).unwrap();
        assert_eq!(n.runs_on, vec!["mac"]);
        assert!(patched(&m, &ModelInput { model_ref: Some("other/model".into()), ..Default::default() }).unwrap_err().contains("cannot change"));
        assert!(patched(&m, &ModelInput { runs_on: Some(vec!["server".into()]), ..Default::default() }).is_err());
    }

    #[test]
    fn an_unknown_model_is_refused_clearly() {
        let fl = fleet();
        let models = seed_models();
        let r = resolve_run(&body(Some("gpt-17"), None, None), &models, &fl).unwrap_err();
        assert_eq!((r.status, r.code), (404, "unknown_model"));
        assert!(r.error.contains("Add model") && r.error.contains("mobilebert-zero-shot"), "{}", r.error);
        // Not registered but pulled on the server: runs there when the caller points at it.
        let srv = [rt("server", "server", true, &["llama3.2:1b"], 0)];
        let (m, run_at, task) = resolve_run(&body(Some("llama3.2:1b"), Some("server"), Some("generate")),
            &models, &srv).unwrap();
        assert_eq!((m.source.as_str(), run_at.id.as_str(), task.as_str()), ("ollama", "server", "generate"));
    }

    #[test]
    fn a_model_restricted_to_one_runtime_is_never_sent_elsewhere() {
        let fl = fleet();
        let mut models = seed_models();
        models.iter_mut().find(|m| m.id == "mobilebert-zero-shot").unwrap().runs_on = vec!["mac".into()];
        // Asked for a browser that is live: refused, not quietly rerouted.
        let r = resolve_run(&body(Some("mobilebert-zero-shot"), Some("browser"), None), &models, &fl).unwrap_err();
        assert_eq!((r.status, r.code), (403, "not_allowed_here"), "{}", r.error);
        let r = resolve_run(&body(Some("mobilebert-zero-shot"), Some("browser-new"), None), &models, &fl).unwrap_err();
        assert_eq!(r.code, "not_allowed_here");
        // No target: it goes to the mac, though two browsers are newer.
        let (_, run_at, _) = resolve_run(&body(Some("mobilebert-zero-shot"), None, None), &models, &fl).unwrap();
        assert_eq!(run_at.id, "mac-1");
        // The mac goes away: nothing else is used.
        let no_mac: Vec<RuntimeInfo> = fleet().into_iter().filter(|r| r.kind != "mac").collect();
        let r = resolve_run(&body(Some("mobilebert-zero-shot"), None, None), &models, &no_mac).unwrap_err();
        assert_eq!(r.code, "runtime_offline");
        // A source never runs where it cannot: an hf model on the server.
        let r = resolve_run(&body(Some("distilbert-sentiment"), Some("server"), None), &models, &fl).unwrap_err();
        assert_eq!((r.status, r.code), (400, "wrong_runtime"));
        // An Ollama model on a device.
        let r = resolve_run(&body(Some("smollm2-135m"), Some("mac"), None), &models, &fl).unwrap_err();
        assert_eq!(r.code, "wrong_runtime");
    }

    #[test]
    fn routing_picks_runtimes_by_kind_and_task() {
        let fl = fleet();
        let models = seed_models();
        // A kind means its newest live runner.
        let (_, run_at, task) = resolve_run(&body(Some("distilbert-sentiment"), Some("browser"), None), &models, &fl).unwrap();
        assert_eq!((run_at.id.as_str(), task.as_str()), ("browser-new", "classify"));
        // No target: a runtime that already holds the model wins.
        let (_, run_at, _) = resolve_run(&body(Some("Xenova/mobilebert-uncased-mnli"), None, None), &models, &fl).unwrap();
        assert_eq!(run_at.id, "mac-1");
        // A task the model does not do.
        let r = resolve_run(&body(Some("minilm-embeddings"), None, Some("generate")), &models, &fl).unwrap_err();
        assert_eq!(r.code, "task_not_supported");
        // The task defaults to the model's own.
        let (_, _, task) = resolve_run(&body(Some("MiniLM embeddings"), Some("device"), None), &models, &fl).unwrap();
        assert_eq!(task, "embed");
        // The old shape (no model) keeps working on both kinds of target.
        let (m, run_at, _) = resolve_run(&body(None, Some("server"), Some("classify")), &models, &fl).unwrap();
        assert_eq!((m.model_ref.as_str(), run_at.id.as_str()), (DEFAULT_OLLAMA_MODEL, "server"));
        let (m, run_at, _) = resolve_run(&body(None, Some("mac"), Some("classify")), &models, &fl).unwrap();
        assert_eq!((m.model_ref.as_str(), run_at.id.as_str()), ("Xenova/mobilebert-uncased-mnli", "mac-1"));
        let r = resolve_run(&body(None, Some("ios"), Some("classify")), &models, &fl).unwrap_err();
        assert!(r.error.contains("Run models on this device"), "{}", r.error);
        // Ollama down: the server says why.
        let down = vec![RuntimeInfo { why: Some("Ollama is not reachable".into()), ..rt("server", "server", false, &[], 0) }];
        let r = resolve_run(&body(Some("smollm2-135m"), Some("server"), None), &models, &down).unwrap_err();
        assert!(r.error.contains("Ollama is not reachable"));
    }

    #[test]
    fn every_runtime_answer_normalizes_to_one_shape() {
        // transformers.js zero-shot pipeline, raw.
        let z = normalize_output("classify", &json!({"sequence": "s", "labels": ["negative", "positive"], "scores": [0.91234, 0.08766]})).unwrap();
        assert_eq!(z, json!({"label": "negative", "scores": {"negative": 0.912, "positive": 0.088}}));
        // transformers.js text-classification pipeline, raw.
        let t = normalize_output("classify", &json!([{"label": "NEGATIVE", "score": 0.2}, {"label": "POSITIVE", "score": 0.8}])).unwrap();
        assert_eq!(t["label"], "POSITIVE");
        // The page's own shape and the server's Ollama shape pass through.
        assert_eq!(normalize_output("classify", &json!({"label": "neutral"})).unwrap(), json!({"label": "neutral"}));
        assert_eq!(normalize_output("classify", &json!({"label": "a", "scores": {"a": 0.7, "b": 0.3}})).unwrap()["scores"]["b"], json!(0.3));
        // Generation, from each runtime.
        assert_eq!(normalize_output("generate", &json!({"text": "hi"})).unwrap(), json!({"text": "hi"}));
        assert_eq!(normalize_output("generate", &json!([{"generated_text": "hey"}])).unwrap(), json!({"text": "hey"}));
        assert_eq!(normalize_output("generate", &json!({"choices": [{"message": {"content": "yo"}}]})).unwrap(), json!({"text": "yo"}));
        // Embeddings, from each runtime.
        assert_eq!(normalize_output("embed", &json!({"embeddings": [[0.1, 0.2, 0.3]]})).unwrap()["dims"], 3);
        assert_eq!(normalize_output("embed", &json!({"data": [{"embedding": [1, 2]}]})).unwrap()["dims"], 2);
        assert_eq!(normalize_output("embed", &json!({"embedding": [0.5], "dims": 1})).unwrap()["embedding"], json!([0.5]));
        // Nothing usable is None, never an empty success: the outbox's queued
        // placeholder, a missing output, an empty label, an empty vector.
        for junk in [json!({"ok": true, "queued": true, "offline": true}), Value::Null, json!({"label": ""}), json!({"scores": {}}), json!([])] {
            assert_eq!(normalize_output("classify", &junk), None, "{junk}");
        }
        assert_eq!(normalize_output("generate", &Value::Null), None);
        assert_eq!(normalize_output("embed", &json!({"embeddings": [[]]})), None);
        assert_eq!(normalize_output("embed", &json!({"embedding": ["a"]})), None);
    }

    fn window(conn: u64, tx: mpsc::Sender<Value>) -> Runner {
        Runner { kind: "mac".into(), label: "m".into(), models: vec![], tasks: vec![], connected_at: Instant::now(),
            last_seen: Instant::now(), windows: vec![(conn, tx)], acks: false, quiet: false, burst: 0, burst_at: Instant::now() }
    }

    #[tokio::test]
    async fn two_windows_of_one_app_stay_connected_side_by_side() {
        let (tx1, mut rx1) = mpsc::channel(4);
        let (tx2, _rx2) = mpsc::channel(4);
        assert_eq!(add_window("t-two", window(1, tx1)), 1);
        assert_eq!(add_window("t-two", window(2, tx2)), 2);
        // The first window's stream is still open: the server did not end it,
        // which is what made the two replace each other forever.
        assert!(matches!(rx1.try_recv(), Err(mpsc::error::TryRecvError::Empty)), "the first stream must not be closed");
        assert_eq!(runner_tx("t-two").unwrap().0, 2, "the newest window gets the work");
        assert_eq!(mark_stream_closed("t-two", 2), 1);
        assert_eq!(runner_tx("t-two").unwrap().0, 1, "the other window takes over");
        assert_eq!(mark_stream_closed("t-two", 1), 0);
        assert!(runner_tx("t-two").is_none());
        lock().runners.remove("t-two");
    }

    #[tokio::test]
    async fn a_job_whose_window_closed_is_answered_by_the_other_window() {
        let (tx1, mut rx1) = mpsc::channel(4);
        let (tx2, mut rx2) = mpsc::channel(4);
        add_window("t-job", window(1, tx1));
        add_window("t-job", window(2, tx2));
        let wait = tokio::spawn(async { runner_job("t-job", json!({"op": "run"}), Duration::from_secs(10)).await });
        let first = rx2.recv().await.unwrap();
        assert_eq!(first["type"], "job");
        // The window holding it closes before it answers.
        mark_stream_closed("t-job", 2);
        let again = tokio::time::timeout(Duration::from_secs(2), rx1.recv()).await.expect("the job moves").unwrap();
        assert_eq!(again["job"], first["job"]);
        // With no window left it waits for the next one to connect.
        mark_stream_closed("t-job", 1);
        let (tx3, mut rx3) = mpsc::channel(4);
        add_window("t-job", window(3, tx3));
        let third = tokio::time::timeout(Duration::from_secs(2), rx3.recv()).await.expect("the job moves").unwrap();
        assert_eq!(third["job"], first["job"]);
        let answer = lock().pending.remove(first["job"].as_str().unwrap()).unwrap().answer;
        answer.send(json!({"ok": true, "output": 1})).unwrap();
        assert_eq!(wait.await.unwrap().unwrap()["output"], 1);
        lock().runners.remove("t-job");
    }

    #[tokio::test]
    async fn a_window_that_never_confirms_is_given_up_on_and_stops_being_preferred() {
        let (tx1, mut rx1) = mpsc::channel(4);
        add_window("t-asleep", Runner { acks: true, ..window(1, tx1) });
        let f = runner_job_within("t-asleep", json!({"op": "run"}), Duration::from_millis(50), Duration::from_secs(10)).await.unwrap_err();
        assert!(f.asleep && f.error.contains("asleep"), "{f:?}");
        assert!(lock().runners["t-asleep"].quiet);
        let job = rx1.recv().await.unwrap()["job"].as_str().unwrap().to_string();
        assert!(!lock().pending.contains_key(&job), "nothing is left waiting");
        // One that confirms keeps its job past the confirmation window.
        let wait = tokio::spawn(async { runner_job_within("t-asleep", json!({"op": "run"}), Duration::from_millis(200), Duration::from_secs(10)).await });
        let job = rx1.recv().await.unwrap()["job"].as_str().unwrap().to_string();
        let ack = lock().pending.get_mut(&job).unwrap().ack.take().unwrap();
        ack.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let answer = lock().pending.remove(&job).expect("still waiting").answer;
        answer.send(json!({"ok": true, "output": 2})).unwrap();
        assert_eq!(wait.await.unwrap().unwrap()["output"], 2);
        lock().runners.remove("t-asleep");
    }
}
