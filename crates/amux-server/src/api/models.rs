//! /api/inference: run a model wherever it lives, through one API (the Models
//! tab, owner 2026-12-15: "we should be able to access any of them at any
//! time ... create applications or workers that tie into those APIs").
//!
//! Two kinds of place a model runs:
//!
//! - `server`: Ollama on the machine running this amux server
//!   (AMUX_OLLAMA_URL, default http://127.0.0.1:11434). The server calls it.
//! - a client RUNNER: an open amux window (Chrome, the iPhone app, the Mac
//!   app) that offered to run models on its own device. It holds
//!   `GET /api/inference/runners/connect` (server-sent events) open; the server
//!   sends it jobs there and it answers on `POST /api/inference/runners/result`.
//!   The model runs in that window (transformers.js, WebAssembly).
//!
//! `POST /api/inference/run {target, model?, task, input, labels?}` is the one
//! call every caller uses. `target` is `server`, a runner id, or a kind
//! (`browser`, `ios`, `mac`) meaning the most recently seen runner of that
//! kind. The reply is the same shape from every target, so a worker or an app
//! can switch where it runs by changing one string.
//!
//! Every inference is logged (verdict=model_infer) with target, model, task,
//! latency and outcome, so a sweep can see which targets fail.

use super::AppState;
use axum::extract::{OriginalUri, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/targets", get(targets))
        .route("/run", post(infer))
        .route("/ollama/pull", post(ollama_pull))
        .route("/runners/connect", get(runner_connect))
        .route("/runners/result", post(runner_result))
}

/// The Ollama model the server classifies with when the caller names none:
/// the smallest that follows a label list (about 270 MB).
pub const DEFAULT_OLLAMA_MODEL: &str = "smollm2:135m";
/// How long a runner has to answer a job (first use downloads the model).
const RUNNER_TIMEOUT: Duration = Duration::from_secs(180);
/// A runner not heard from (no open stream) for this long is not listed.
const RUNNER_STALE: Duration = Duration::from_secs(30);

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

// ---------------------------------------------------------------------------
// Runners
// ---------------------------------------------------------------------------

struct Runner {
    kind: String,
    label: String,
    models: Vec<String>,
    connected_at: Instant,
    last_seen: Instant,
    /// Which connection this entry belongs to. A reconnect replaces the entry,
    /// and the OLD stream's guard must not mark the new one offline.
    conn: u64,
    /// None while the stream is closed (a window that went away).
    tx: Option<mpsc::Sender<Value>>,
}

#[derive(Default)]
struct Registry {
    runners: HashMap<String, Runner>,
    pending: HashMap<String, oneshot::Sender<Value>>,
}

fn reg() -> &'static Mutex<Registry> {
    static R: OnceLock<Mutex<Registry>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Registry::default()))
}

fn lock() -> std::sync::MutexGuard<'static, Registry> {
    reg().lock().unwrap_or_else(|e| e.into_inner())
}

const KINDS: [&str; 3] = ["browser", "ios", "mac"];

#[derive(Deserialize)]
struct ConnectQ {
    id: String,
    kind: String,
    #[serde(default)]
    label: String,
    /// Comma-separated models this runner offers.
    #[serde(default)]
    models: String,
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
    let models: Vec<String> = q.models.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).take(20).collect();
    {
        let mut r = lock();
        r.runners.insert(q.id.clone(), Runner {
            kind: q.kind.clone(), label: q.label.chars().take(80).collect(), models, connected_at: now, last_seen: now, conn, tx: Some(tx),
        });
    }
    tracing::info!(target: "amux::models", verdict = "model_runner_connected", runner = %q.id, kind = %q.kind, "model runner connected");
    let hello = Event::default().data(json!({"type": "hello", "id": q.id}).to_string());
    let id = q.id.clone();
    // When the client goes away the stream is dropped; Guard marks the runner gone.
    // Only this connection's own entry: after a reconnect the id maps to the
    // new connection, which this guard must leave alone.
    struct Guard(String, u64);
    impl Drop for Guard {
        fn drop(&mut self) {
            let mine = mark_stream_closed(&self.0, self.1);
            tracing::info!(target: "amux::models", verdict = "model_runner_disconnected", runner = %self.0,
                superseded = !mine, "model runner stream closed");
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
    /// The runner's current model list, refreshed with every answer.
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default)]
    runner: Option<String>,
}

async fn runner_result(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Json(b): Json<ResultBody>) -> Response {
    if let Some(r) = refuse_non_owner(&state, &headers, &uri) {
        return r;
    }
    let tx = {
        let mut r = lock();
        if let (Some(id), Some(models)) = (&b.runner, &b.models) {
            if let Some(run) = r.runners.get_mut(id) {
                run.models = models.iter().take(20).cloned().collect();
                run.last_seen = Instant::now();
            }
        }
        r.pending.remove(&b.job)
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
fn refuse_non_owner(state: &AppState, headers: &HeaderMap, uri: &axum::http::Uri) -> Option<Response> {
    let owner = match &state.auth_token {
        Some(expected) => super::auth::provided_owner_token(headers, uri)
            .is_some_and(|t| super::auth::constant_time_eq(t.as_bytes(), expected.as_bytes())),
        None => !headers.contains_key("x-amux-session") && !headers.contains_key("x-amux-worker"),
    };
    if owner {
        return None;
    }
    tracing::warn!(target: "amux::models", verdict = "model_runner_refused", "model runner refused: owner credential required");
    Some((StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": "only the owner's own amux windows can run models (owner bearer required)"}))).into_response())
}

/// A runner's stream closed: mark that connection offline. Returns false
/// when the id already belongs to a newer connection (a reconnect), which is
/// left alone.
fn mark_stream_closed(id: &str, conn: u64) -> bool {
    let mut r = lock();
    match r.runners.get_mut(id) {
        Some(run) if run.conn == conn => {
            run.tx = None;
            run.last_seen = Instant::now();
            true
        }
        _ => false,
    }
}

/// Resolve a target to a live runner id: the id itself, or the most recently
/// connected live runner of that kind.
fn resolve_runner(target: &str) -> Option<(String, mpsc::Sender<Value>, String)> {
    let r = lock();
    if let Some(run) = r.runners.get(target) {
        return run.tx.clone().map(|tx| (target.to_string(), tx, run.kind.clone()));
    }
    r.runners
        .iter()
        .filter(|(_, run)| run.kind == target && run.tx.is_some())
        .max_by_key(|(_, run)| run.connected_at)
        .and_then(|(id, run)| run.tx.clone().map(|tx| (id.clone(), tx, run.kind.clone())))
}

// ---------------------------------------------------------------------------
// Targets
// ---------------------------------------------------------------------------

async fn ollama_models() -> Result<Vec<Value>, String> {
    let r = http().get(format!("{}/api/tags", ollama_base())).timeout(Duration::from_secs(3)).send().await.map_err(|e| e.to_string())?;
    let v: Value = r.json().await.map_err(|e| e.to_string())?;
    Ok(v["models"].as_array().cloned().unwrap_or_default().into_iter()
        .map(|m| json!({"name": m["name"], "size": m["size"], "family": m["details"]["family"], "parameters": m["details"]["parameter_size"]}))
        .collect())
}

async fn targets() -> Response {
    let server = match ollama_models().await {
        Ok(models) => json!({"id": "server", "kind": "server", "label": "This server (Ollama)", "available": true,
            "runtime": "ollama", "url": ollama_base(), "models": models, "default_model": DEFAULT_OLLAMA_MODEL}),
        Err(e) => json!({"id": "server", "kind": "server", "label": "This server (Ollama)", "available": false,
            "runtime": "ollama", "url": ollama_base(), "models": [], "default_model": DEFAULT_OLLAMA_MODEL,
            "why": format!("Ollama is not reachable at {}: {e}. Install it (brew install ollama) and run `ollama serve`.", ollama_base())}),
    };
    let mut list = vec![server];
    let now = Instant::now();
    let mut runners: Vec<(Instant, Value)> = {
        let r = lock();
        r.runners.iter()
            .filter(|(_, run)| run.tx.is_some() || now.duration_since(run.last_seen) < RUNNER_STALE)
            .map(|(id, run)| (run.connected_at, json!({
                "id": id, "kind": run.kind, "label": run.label, "available": run.tx.is_some(), "runtime": "transformers.js",
                "models": run.models.iter().map(|m| json!({"name": m})).collect::<Vec<_>>(),
                "connected_s": now.duration_since(run.connected_at).as_secs(),
            })))
            .collect()
    };
    runners.sort_by_key(|r| std::cmp::Reverse(r.0));
    list.extend(runners.into_iter().map(|(_, v)| v));
    Json(json!({"ok": true, "measured": true, "n_considered": list.len(), "targets": list})).into_response()
}

// ---------------------------------------------------------------------------
// Inference
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct InferBody {
    #[serde(default = "server_target")]
    target: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default = "classify")]
    task: String,
    input: String,
    #[serde(default)]
    labels: Vec<String>,
}
fn server_target() -> String {
    "server".into()
}
fn classify() -> String {
    "classify".into()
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
            {"role": "system", "content": format!(
                "You are a text classifier. Pick the single best label for the user's text from this list: {}. Reply as JSON: {{\"label\": \"<one of the labels>\"}}.",
                labels.join(", "))},
            {"role": "user", "content": input},
        ],
    })
}

/// The label from an Ollama chat reply, only if it is one of `labels`.
pub(crate) fn parse_ollama_label(reply: &Value, labels: &[String]) -> Option<String> {
    let content = reply["message"]["content"].as_str()?;
    let v: Value = serde_json::from_str(content.trim()).ok()?;
    let l = v["label"].as_str()?.trim();
    labels.iter().find(|x| x.eq_ignore_ascii_case(l)).cloned()
}

async fn infer_ollama(model: &str, task: &str, input: &str, labels: &[String]) -> Result<Value, String> {
    let body = if task == "classify" {
        ollama_classify_request(model, input, labels)
    } else {
        json!({"model": model, "stream": false, "messages": [{"role": "user", "content": input}]})
    };
    let r = http().post(format!("{}/api/chat", ollama_base())).json(&body).send().await.map_err(|e| format!("Ollama is not reachable: {e}"))?;
    let status = r.status();
    let v: Value = r.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(v["error"].as_str().map(String::from).unwrap_or_else(|| format!("Ollama answered {status}")));
    }
    if task == "classify" {
        let label = parse_ollama_label(&v, labels).ok_or_else(|| format!("the model did not answer with a label: {}", v["message"]["content"]))?;
        Ok(json!({"label": label}))
    } else {
        Ok(json!({"text": v["message"]["content"]}))
    }
}

async fn infer(State(_state): State<AppState>, headers: HeaderMap, Json(b): Json<InferBody>) -> Response {
    let caller = super::typing::actor(&headers);
    if b.input.trim().is_empty() || b.input.len() > 20_000 {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "input is required (at most 20000 characters)"}))).into_response();
    }
    if !["classify", "generate"].contains(&b.task.as_str()) {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "task must be classify or generate"}))).into_response();
    }
    let labels: Vec<String> = b.labels.iter().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).take(50).collect();
    if b.task == "classify" && labels.len() < 2 {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "classify needs at least two labels"}))).into_response();
    }
    let started = Instant::now();
    let (target, kind, model, outcome) = if b.target == "server" {
        let model = b.model.clone().filter(|m| !m.trim().is_empty()).unwrap_or_else(|| DEFAULT_OLLAMA_MODEL.to_string());
        let out = infer_ollama(&model, &b.task, &b.input, &labels).await;
        ("server".to_string(), "server".to_string(), model, out)
    } else {
        let Some((id, tx, kind)) = resolve_runner(&b.target) else {
            return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "target": b.target,
                "error": format!("no open amux window is serving models as '{}'. Open amux there and turn on Models > Run models on this device.", b.target)}))).into_response();
        };
        let job = next_job_id();
        let (otx, orx) = oneshot::channel();
        lock().pending.insert(job.clone(), otx);
        let msg = json!({"type": "job", "job": job, "task": b.task, "model": b.model, "input": b.input, "labels": labels});
        if tx.send(msg).await.is_err() {
            lock().pending.remove(&job);
            return (StatusCode::BAD_GATEWAY, Json(json!({"ok": false, "target": id, "error": "the runner went away before it got the job"}))).into_response();
        }
        let out = match tokio::time::timeout(RUNNER_TIMEOUT, orx).await {
            Ok(Ok(v)) if v["ok"].as_bool() == Some(true) => Ok(v),
            Ok(Ok(v)) => Err(v["error"].as_str().unwrap_or("the runner failed").to_string()),
            Ok(Err(_)) => Err("the runner dropped the job".to_string()),
            Err(_) => {
                lock().pending.remove(&job);
                Err(format!("the runner did not answer in {} s", RUNNER_TIMEOUT.as_secs()))
            }
        };
        let model = out.as_ref().ok().and_then(|v| v["model"].as_str().map(String::from)).or(b.model.clone()).unwrap_or_default();
        (id, kind, model, out.map(|v| v["output"].clone()))
    };
    let ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok(output) => {
            tracing::info!(target: "amux::models", verdict = "model_infer", ok = true, target = %target, kind = %kind, model = %model,
                task = %b.task, latency_ms = ms, caller = %caller, "model inference");
            Json(json!({"ok": true, "target": target, "kind": kind, "model": model, "task": b.task, "latency_ms": ms, "output": output})).into_response()
        }
        Err(e) => {
            tracing::warn!(target: "amux::models", verdict = "model_infer", ok = false, target = %target, kind = %kind, model = %model,
                task = %b.task, latency_ms = ms, caller = %caller, error = %e, "model inference failed");
            (StatusCode::BAD_GATEWAY, Json(json!({"ok": false, "target": target, "kind": kind, "model": model, "latency_ms": ms, "error": e}))).into_response()
        }
    }
}

#[derive(Deserialize)]
struct PullBody {
    model: String,
}

/// Download an Ollama model onto this server. Waits until it is pulled.
async fn ollama_pull(State(state): State<AppState>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Json(b): Json<PullBody>) -> Response {
    // A pull downloads gigabytes onto the owner's disk: the owner's call.
    if let Some(r) = refuse_non_owner(&state, &headers, &uri) {
        return r;
    }
    let m = b.model.trim();
    if m.is_empty() || m.len() > 200 || m.contains(char::is_whitespace) {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "model name required"}))).into_response();
    }
    let started = Instant::now();
    let r = http().post(format!("{}/api/pull", ollama_base())).json(&json!({"model": m, "stream": false})).send().await;
    let out = match r {
        Ok(r) => {
            let st = r.status();
            let v: Value = r.json().await.unwrap_or(Value::Null);
            if st.is_success() && v["status"] == "success" { Ok(()) } else { Err(v["error"].as_str().map(String::from).unwrap_or_else(|| format!("Ollama answered {st}"))) }
        }
        Err(e) => Err(format!("Ollama is not reachable: {e}")),
    };
    let ms = started.elapsed().as_millis() as u64;
    match out {
        Ok(()) => {
            tracing::info!(target: "amux::models", verdict = "ollama_pull", ok = true, model = %m, took_ms = ms, "ollama model pulled");
            Json(json!({"ok": true, "model": m, "took_ms": ms})).into_response()
        }
        Err(e) => {
            tracing::warn!(target: "amux::models", verdict = "ollama_pull", ok = false, model = %m, error = %e, "ollama pull failed");
            (StatusCode::BAD_GATEWAY, Json(json!({"ok": false, "model": m, "error": e}))).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }

    #[tokio::test]
    async fn runner_resolves_by_id_and_kind() {
        let (tx, _rx) = mpsc::channel(1);
        {
            let mut r = lock();
            r.runners.insert("t-ios-1".into(), Runner { kind: "ios".into(), label: "phone".into(), models: vec![],
                connected_at: Instant::now(), last_seen: Instant::now(), conn: 0, tx: Some(tx) });
        }
        assert_eq!(resolve_runner("t-ios-1").map(|x| x.0).as_deref(), Some("t-ios-1"));
        assert_eq!(resolve_runner("ios").map(|x| x.2).as_deref(), Some("ios"));
        assert!(resolve_runner("t-missing").is_none());
        lock().runners.remove("t-ios-1");
    }

    #[tokio::test]
    async fn an_old_stream_closing_does_not_take_the_reconnected_runner_offline() {
        let (old_tx, _a) = mpsc::channel(1);
        let (new_tx, _b) = mpsc::channel(1);
        let entry = |conn, tx| Runner { kind: "browser".into(), label: "b".into(), models: vec![],
            connected_at: Instant::now(), last_seen: Instant::now(), conn, tx: Some(tx) };
        lock().runners.insert("t-re".into(), entry(1, old_tx));
        // The window reconnects with the same id: the entry is replaced.
        lock().runners.insert("t-re".into(), entry(2, new_tx));
        // Then the first stream's guard runs.
        assert!(!mark_stream_closed("t-re", 1), "the old connection must not touch the new entry");
        assert!(resolve_runner("t-re").is_some(), "the reconnected runner stays reachable");
        assert!(mark_stream_closed("t-re", 2));
        assert!(resolve_runner("t-re").is_none());
        lock().runners.remove("t-re");
    }
}
