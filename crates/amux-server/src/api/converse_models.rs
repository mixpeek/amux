//! The Converse model picker and its Test (owner, 2026-12-24: "make sure
//! converse settings configurable i can change gpt realtime and test it").
//!
//! LIST. `GET /api/converse/realtime-models?worker=` asks OpenAI's free
//! `GET /v1/models` which models this account has, keeps the conversational
//! realtime ones (`gpt-realtime*`, `gpt-live-N*`) and the transcription ones,
//! and caches the answer for a few minutes. With no key or a failing call it
//! answers the two models amux knows and says why.
//!
//! STORE. The choice is a Scope setting (`AMUX_CONVERSE_REALTIME_MODEL`,
//! `AMUX_CONVERSE_TRANSCRIBE_MODEL`), written by the page through
//! `PUT /api/scope` at the global or worker level, so every device reads the
//! same value and the next call's mint uses it (`converse::knob_for`).
//!
//! TEST. `POST /api/converse/realtime-test {"model", "worker"}` mints a session
//! for the model, opens its realtime WebSocket from the server, asks for one
//! short text reply (no audio, at most 16 output tokens) and closes, within
//! about 10 seconds. It answers in plain words and logs one
//! `verdict = "converse_model_test"` line per test with model, outcome and ms.
//! A Live model cannot be opened without a WebRTC offer, so its test checks the
//! account can use it and runs the answer check on the Realtime model that
//! backs it (the phone's call and the fallback), and says so.

use super::converse::{self, knob, knob_for, valid_worker};
use super::converse_live::is_live;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

/// A good list is kept this long; a failed one only briefly, so a key added
/// or credits bought show up on the next open.
const CACHE_OK: Duration = Duration::from_secs(300);
const CACHE_FAILED: Duration = Duration::from_secs(30);
/// The whole Test: mint, connect, one reply, close.
const TEST_BUDGET: Duration = Duration::from_secs(10);

/// A model a Converse call can talk with: a Realtime or a Live conversational
/// model. Transcription, translation and speech-only models are not.
pub(crate) fn conversational(id: &str) -> bool {
    let id = id.trim();
    if ["transcribe", "translat", "whisper", "tts"].iter().any(|w| id.contains(w)) {
        return false;
    }
    id.starts_with("gpt-realtime") || is_live(id)
}

/// A model that can write down what is said during a call.
pub(crate) fn transcriber(id: &str) -> bool {
    let id = id.trim();
    id.contains("transcribe") || id == "whisper-1"
}

/// The ids a `/v1/models` body names, the conversational ones first (Live,
/// then Realtime) and the transcription ones apart.
pub(crate) fn split_models(body: &Value) -> (Vec<String>, Vec<String>, usize) {
    let ids: Vec<String> = body["data"].as_array().map(|a| a.iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect()).unwrap_or_default();
    let n = ids.len();
    let mut talk: Vec<String> = ids.iter().filter(|i| conversational(i)).cloned().collect();
    talk.sort_by(|a, b| is_live(b).cmp(&is_live(a)).then_with(|| a.cmp(b)));
    talk.dedup();
    let mut write: Vec<String> = ids.iter().filter(|i| transcriber(i)).cloned().collect();
    write.sort();
    write.dedup();
    (talk, write, n)
}

#[derive(Clone)]
struct Listed {
    talk: Vec<String>,
    write: Vec<String>,
    n: usize,
}

/// When it was read, for which key, and what came back.
type Cached = (Instant, String, Result<Listed, String>);
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

/// `GET {base}/models`. Free; the key goes in the header only and is scrubbed
/// from any error.
async fn fetch_models(base: &str, key: &str) -> Result<Listed, String> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().map_err(|e| e.to_string())?;
    let r = client.get(format!("{base}/models")).bearer_auth(key).send().await.map_err(|e| converse::scrub_key(key, &e.to_string()))?;
    let status = r.status().as_u16();
    let text = r.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status >= 300 {
        let msg = v["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| text.chars().take(200).collect());
        return Err(converse::scrub_key(key, &format!("OpenAI answered {status}: {msg}")));
    }
    let (talk, write, n) = split_models(&v);
    if talk.is_empty() {
        return Err(format!("OpenAI listed {n} models and none is a realtime model this account can use"));
    }
    Ok(Listed { talk, write, n })
}

/// The list, from the cache when it is fresh; the age in seconds beside it.
async fn models_cached(base: &str, key: &str) -> (Result<Listed, String>, u64) {
    if let Ok(g) = CACHE.lock() {
        if let Some((at, b, r)) = g.as_ref() {
            let ttl = if r.is_ok() { CACHE_OK } else { CACHE_FAILED };
            if b == base && at.elapsed() < ttl {
                return (r.clone(), at.elapsed().as_secs());
            }
        }
    }
    let r = fetch_models(base, key).await;
    if let Ok(mut g) = CACHE.lock() {
        *g = Some((Instant::now(), base.to_string(), r.clone()));
    }
    (r, 0)
}

/// The picker's whole answer for one worker, with the OpenAI call already made.
fn models_body(home: &Path, worker: &str, listed: Result<Listed, String>, age_s: u64) -> Value {
    let (model, model_layer) = knob_for(home, worker, converse::MODEL_KEY, converse::DEFAULT_MODEL);
    let (transcribe, transcribe_layer) = knob_for(home, worker, converse::TRANSCRIBE_KEY, converse::DEFAULT_TRANSCRIBE);
    let (source, reason, mut talk, mut write, n) = match listed {
        Ok(l) => ("openai", Value::Null, l.talk, l.write, l.n),
        Err(why) => (
            "fallback",
            json!(format!("Showing the models amux knows, because the list from OpenAI is unavailable: {why}")),
            vec![converse::DEFAULT_MODEL.to_string(), converse::REALTIME_MODEL.to_string()],
            vec![converse::DEFAULT_TRANSCRIBE.to_string(), "gpt-4o-transcribe".to_string()],
            0,
        ),
    };
    // The current choice is always offered, listed or not, so the picker
    // never shows a value other than the one the next call uses.
    let model_listed = talk.contains(&model);
    if !model_listed {
        talk.insert(0, model.clone());
    }
    if !write.contains(&transcribe) {
        write.insert(0, transcribe.clone());
    }
    json!({
        "ok": true, "measured": source == "openai", "n_considered": n, "source": source, "reason": reason, "age_s": age_s,
        "worker": worker,
        "models": talk.iter().map(|m| json!({"id": m, "live": is_live(m)})).collect::<Vec<_>>(),
        "transcribe_models": write,
        "current": {"model": model, "model_layer": model_layer, "model_listed": model_listed,
                    "transcribe": transcribe, "transcribe_layer": transcribe_layer},
        "defaults": {"model": converse::DEFAULT_MODEL, "transcribe": converse::DEFAULT_TRANSCRIBE},
        "keys": {"model": converse::MODEL_KEY, "transcribe": converse::TRANSCRIBE_KEY},
    })
}

#[derive(Deserialize, Default)]
pub(crate) struct ModelsQuery {
    #[serde(default)]
    worker: String,
}

pub(crate) async fn models_route(Query(q): Query<ModelsQuery>) -> Response {
    let home = crate::config::amux_home();
    let worker = if valid_worker(&q.worker) { q.worker.clone() } else { String::new() };
    let (listed, age) = match converse::openai_key(&home) {
        None => (Err(format!("{} is not set in ~/.amux/server.env", converse::OPENAI_KEY)), 0),
        Some(key) => models_cached(&knob(&home, converse::BASE_KEY, converse::OPENAI_BASE), &key).await,
    };
    let ok = listed.is_ok();
    let body = models_body(&home, &worker, listed, age);
    tracing::info!(worker = %worker, source = %body["source"].as_str().unwrap_or(""), n_listed = body["models"].as_array().map_or(0, Vec::len),
        cached = age > 0, measured = ok, n_considered = body["n_considered"].as_u64().unwrap_or(0), verdict = "converse_models_listed",
        "[converse] realtime models listed for the picker");
    Json(body).into_response()
}

/// A model id as OpenAI spells them; anything else is refused before a request.
pub(crate) fn valid_model(m: &str) -> bool {
    !m.is_empty() && m.len() <= 80 && m.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':'))
}

/// The session a Test mints: text only, a one-line instruction, no tools.
pub(crate) fn test_session(model: &str) -> Value {
    json!({
        "expires_after": {"anchor": "created_at", "seconds": 60},
        "session": {"type": "realtime", "model": model, "output_modalities": ["text"],
                    "instructions": "This is a connection test. Reply with the single word OK."},
    })
}

/// One short text reply over an open realtime WebSocket at `url`, with
/// `bearer` as the credential. Ok(reply) or Err((outcome, reason)).
pub(crate) async fn ws_answer(url: &str, bearer: &str, deadline: Instant) -> Result<String, (&'static str, String)> {
    let scrub = |s: &str| converse::scrub_key(bearer, s);
    let mut req = url.into_client_request().map_err(|e| ("unreachable", scrub(&e.to_string())))?;
    let auth = format!("Bearer {bearer}").parse().map_err(|_| ("unreachable", "the credential is not a valid header".to_string()))?;
    req.headers_mut().insert("authorization", auth);
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut ws = match tokio::time::timeout(left(), tokio_tungstenite::connect_async(req)).await {
        Ok(Ok((ws, _))) => ws,
        Ok(Err(e)) => return Err(("unreachable", scrub(&e.to_string()))),
        Err(_) => return Err(("timeout", "the realtime connection did not open in time".into())),
    };
    let ask = [
        json!({"type": "conversation.item.create", "item": {"type": "message", "role": "user",
               "content": [{"type": "input_text", "text": "Say OK."}]}}),
        json!({"type": "response.create", "response": {"output_modalities": ["text"], "max_output_tokens": 16}}),
    ];
    for m in ask {
        if ws.send(Message::Text(m.to_string())).await.is_err() {
            return Err(("unreachable", "the realtime connection closed before the question was sent".into()));
        }
    }
    let mut said = String::new();
    let out = loop {
        let next = match tokio::time::timeout(left(), ws.next()).await {
            Err(_) => break Err(("timeout", format!("no reply within {} seconds", TEST_BUDGET.as_secs()))),
            Ok(None) => break Err(("unreachable", "OpenAI closed the connection without a reply".into())),
            Ok(Some(Err(e))) => break Err(("unreachable", scrub(&e.to_string()))),
            Ok(Some(Ok(m))) => m,
        };
        let text = match next {
            Message::Text(t) => t,
            Message::Close(f) => break Err(("refused", scrub(&format!("OpenAI closed the connection: {}", f.map(|f| f.reason.to_string()).unwrap_or_default())))),
            _ => continue,
        };
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        match v["type"].as_str().unwrap_or("") {
            "error" => {
                let e = &v["error"];
                let msg = format!("{} ({})", e["message"].as_str().unwrap_or("error"), e["code"].as_str().or(e["type"].as_str()).unwrap_or("no code"));
                break Err(("refused", scrub(&msg)));
            }
            "response.output_text.delta" | "response.text.delta" => said.push_str(v["delta"].as_str().unwrap_or("")),
            "response.done" => {
                let r = &v["response"];
                if r["status"] == "completed" {
                    if said.is_empty() {
                        for item in r["output"].as_array().into_iter().flatten() {
                            for c in item["content"].as_array().into_iter().flatten() {
                                said.push_str(c["text"].as_str().or(c["transcript"].as_str()).unwrap_or(""));
                            }
                        }
                    }
                    break Ok(said.trim().to_string());
                }
                let e = &r["status_details"]["error"];
                let msg = format!("the reply {}: {} ({})", r["status"].as_str().unwrap_or("failed"),
                    e["message"].as_str().or(r["status_details"]["reason"].as_str()).unwrap_or("no reason given"),
                    e["code"].as_str().or(e["type"].as_str()).unwrap_or("no code"));
                break Err(("refused", scrub(&msg)));
            }
            _ => {}
        }
    };
    if let Err(e) = ws.close(None).await {
        // The answer is already in hand; a close that fails only leaves OpenAI to time the socket out.
        tracing::debug!(error = %scrub(&e.to_string()), verdict = "converse_model_test_close_failed", "[converse] the test socket did not close cleanly");
    }
    out
}

/// Does this account have the model? `GET {base}/models/{id}`, free.
async fn model_exists(base: &str, key: &str, model: &str) -> Result<(), (&'static str, String)> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(6)).build().map_err(|e| ("unreachable", e.to_string()))?;
    let r = client.get(format!("{base}/models/{}", converse::urlencode(model))).bearer_auth(key).send().await
        .map_err(|e| ("unreachable", converse::scrub_key(key, &e.to_string())))?;
    let status = r.status().as_u16();
    if status < 300 {
        return Ok(());
    }
    let v: Value = r.json().await.unwrap_or(Value::Null);
    let msg = v["error"]["message"].as_str().unwrap_or("no reason given").to_string();
    Err(("refused", converse::scrub_key(key, &format!("{model} ({status}): {msg} (model_not_found)"))))
}

/// Mint a text-only session for `model`, open it and ask for one reply.
pub(crate) async fn answer_check(base: &str, key: &str, model: &str, deadline: Instant) -> Result<String, (&'static str, String)> {
    let minted = converse::mint(base, key, &test_session(model)).await.map_err(|(st, m)| ("refused", format!("the session was refused ({st}): {m}")))?;
    let secret = minted["client_secret"].as_str().unwrap_or("").to_string();
    ws_answer(&converse::ws_url(base, model), &secret, deadline).await
}

#[derive(Deserialize, Default)]
pub(crate) struct TestBody {
    #[serde(default)]
    model: String,
    #[serde(default)]
    worker: String,
}

pub(crate) async fn test_route(Json(b): Json<TestBody>) -> Response {
    let home = crate::config::amux_home();
    let worker = if valid_worker(&b.worker) { b.worker.clone() } else { String::new() };
    let model = if b.model.trim().is_empty() { knob_for(&home, &worker, converse::MODEL_KEY, converse::DEFAULT_MODEL).0 } else { b.model.trim().to_string() };
    if !valid_model(&model) {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "invalid model name"}))).into_response();
    }
    let started = Instant::now();
    let deadline = started + TEST_BUDGET;
    let live = is_live(&model);
    let tested = if live { converse::REALTIME_MODEL.to_string() } else { model.clone() };
    let result = match converse::openai_key(&home) {
        None => Err(("no_key", format!("{} is not set in ~/.amux/server.env", converse::OPENAI_KEY))),
        Some(key) => {
            let base = knob(&home, converse::BASE_KEY, converse::OPENAI_BASE);
            let exists = if live { model_exists(&base, &key, &model).await } else { Ok(()) };
            match exists {
                Ok(()) => answer_check(&base, &key, &tested, deadline).await,
                Err(e) => Err(e),
            }
        }
    };
    let ms = started.elapsed().as_millis() as u64;
    let secs = format!("{:.1} s", ms as f64 / 1000.0);
    let live_note = live.then(|| format!("{model} is available to this account. A Live call needs a microphone to open, so the answer check ran on {tested}, which a phone call and a refused Live call use."));
    let (outcome, body) = match result {
        Ok(reply) => ("answered", json!({
            "ok": true, "outcome": "answered", "reply": reply,
            "message": format!("{tested} answered in {secs}."),
        })),
        Err((outcome, reason)) => (outcome, json!({
            "ok": false, "outcome": outcome, "reason": reason,
            "message": format!("{tested} did not answer ({outcome}) after {secs}: {reason}"),
        })),
    };
    tracing::info!(worker = %worker, model = %model, tested_model = %tested, outcome, ms, measured = true, n_considered = 1,
        verdict = "converse_model_test", "[converse] model test: {outcome}");
    let mut body = body;
    for (k, v) in [("model", json!(model)), ("tested_model", json!(tested)), ("ms", json!(ms)), ("live_note", json!(live_note)), ("measured", json!(true))] {
        body[k] = v;
    }
    Json(body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, body: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn the_scope_setting_beats_server_env_and_the_default() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let k = converse::MODEL_KEY;
        assert_eq!(knob_for(h, "w", k, "dflt"), ("dflt".to_string(), "default".to_string()));
        write(&h.join("server.env"), &format!("{k}=from-server-env\n"));
        assert_eq!(knob_for(h, "w", k, "dflt"), ("from-server-env".to_string(), "server.env".to_string()));
        write(&h.join("amux.env"), &format!("{k}=gpt-realtime-2.1\n"));
        assert_eq!(knob_for(h, "w", k, "dflt"), ("gpt-realtime-2.1".to_string(), "global".to_string()));
        assert_eq!(knob_for(h, "", k, "dflt").0, "gpt-realtime-2.1", "no worker reads the fleet-wide layer");
        write(&h.join("sessions/w.env"), &format!("{k}=gpt-realtime-mini\n"));
        assert_eq!(knob_for(h, "w", k, "dflt"), ("gpt-realtime-mini".to_string(), "worker".to_string()));
        assert_eq!(knob_for(h, "other", k, "dflt").0, "gpt-realtime-2.1", "a worker setting stays with its worker");
    }

    #[test]
    fn the_list_keeps_realtime_and_live_talkers_and_drops_transcribers() {
        let body = json!({"data": [
            {"id": "gpt-4o"}, {"id": "gpt-realtime-2.1"}, {"id": "gpt-live-1.2"}, {"id": "gpt-live-transcribe"},
            {"id": "gpt-realtime-mini"}, {"id": "gpt-4o-mini-transcribe"}, {"id": "whisper-1"}, {"id": "gpt-4o-mini-tts"},
            {"id": "gpt-realtime-transcribe"},
        ]});
        let (talk, write, n) = split_models(&body);
        assert_eq!(n, 9);
        assert_eq!(talk, vec!["gpt-live-1.2", "gpt-realtime-2.1", "gpt-realtime-mini"]);
        assert_eq!(write, vec!["gpt-4o-mini-transcribe", "gpt-live-transcribe", "gpt-realtime-transcribe", "whisper-1"]);
    }

    async fn stub_models(status: u16) -> String {
        use axum::routing::get;
        let app = axum::Router::new().route("/v1/models", get(move || async move {
            let body = if status == 200 {
                json!({"data": [{"id": "gpt-realtime-2.1"}, {"id": "gpt-realtime-mini"}, {"id": "gpt-4o-transcribe"}, {"id": "o3"}]})
            } else {
                json!({"error": {"message": "Incorrect API key provided: sk-proj-****abcd"}})
            };
            (StatusCode::from_u16(status).unwrap(), Json(body))
        }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn the_picker_lists_from_openai_and_falls_back_with_the_reason() {
        let home = tempfile::tempdir().unwrap();
        let ok = fetch_models(&stub_models(200).await, "sk-test-key").await;
        let body = models_body(home.path(), "w", ok, 0);
        assert_eq!(body["source"], json!("openai"));
        let ids: Vec<&str> = body["models"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec![converse::DEFAULT_MODEL, "gpt-realtime-2.1", "gpt-realtime-mini"], "the current choice is offered even when unlisted");
        assert_eq!(body["current"]["model_listed"], json!(false));
        assert!(body["transcribe_models"].as_array().unwrap().contains(&json!("gpt-4o-transcribe")));

        let bad = fetch_models(&stub_models(401).await, "sk-test-key").await;
        let body = models_body(home.path(), "w", bad, 0);
        assert_eq!(body["source"], json!("fallback"));
        assert_eq!(body["measured"], json!(false));
        let reason = body["reason"].as_str().unwrap();
        assert!(reason.contains("401"), "{reason}");
        assert!(!reason.contains("sk-"), "the key echo is scrubbed: {reason}");
        let ids: Vec<&str> = body["models"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec![converse::DEFAULT_MODEL, converse::REALTIME_MODEL]);
    }

    /// A realtime WebSocket that answers the question with `events`.
    #[allow(clippy::result_large_err)]
    async fn stub_ws(events: Vec<Value>) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(s, |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                assert_eq!(req.headers().get("authorization").unwrap(), "Bearer ek_test");
                Ok(resp)
            }).await.unwrap();
            let mut asked = Vec::new();
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(&t).unwrap();
                asked.push(v["type"].as_str().unwrap_or("").to_string());
                if v["type"] == "response.create" {
                    assert_eq!(v["response"]["output_modalities"], json!(["text"]), "a test never asks for audio");
                    break;
                }
            }
            assert_eq!(asked, vec!["conversation.item.create", "response.create"]);
            for e in events {
                let _ = ws.send(Message::Text(e.to_string())).await;
            }
        });
        format!("ws://{addr}/v1/realtime?model=gpt-realtime-2.1")
    }

    #[tokio::test]
    async fn the_test_reports_an_answer_and_an_out_of_credits_refusal() {
        let deadline = || Instant::now() + Duration::from_secs(5);
        let url = stub_ws(vec![
            json!({"type": "response.output_text.delta", "delta": "OK"}),
            json!({"type": "response.done", "response": {"status": "completed", "output": []}}),
        ]).await;
        assert_eq!(ws_answer(&url, "ek_test", deadline()).await, Ok("OK".to_string()));

        let url = stub_ws(vec![json!({"type": "response.done", "response": {"status": "failed", "status_details": {"type": "failed",
            "error": {"type": "insufficient_quota", "code": "insufficient_quota", "message": "You exceeded your current quota, please check your plan and billing details."}}}})]).await;
        let (outcome, why) = ws_answer(&url, "ek_test", deadline()).await.unwrap_err();
        assert_eq!(outcome, "refused");
        assert!(why.contains("insufficient_quota") && why.contains("exceeded your current quota"), "{why}");

        let url = stub_ws(vec![json!({"type": "error", "error": {"type": "invalid_request_error", "code": "model_not_found", "message": "no such model"}})]).await;
        let (outcome, why) = ws_answer(&url, "ek_test", deadline()).await.unwrap_err();
        assert_eq!((outcome, why.contains("model_not_found")), ("refused", true), "{why}");
    }

    #[test]
    fn a_test_session_is_text_only_and_model_names_are_checked() {
        let s = test_session("gpt-realtime-2.1");
        assert_eq!(s["session"]["output_modalities"], json!(["text"]));
        assert!(s["session"].get("tools").is_none());
        assert!(valid_model("gpt-realtime-2.1") && !valid_model("a b") && !valid_model("../x") && !valid_model(""));
    }
}
