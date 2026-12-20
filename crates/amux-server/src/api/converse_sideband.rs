//! The server's side of a GPT-Live call: it runs the worker's tools and keeps
//! the call's log in Messages.
//!
//! Owner, 2026-12-19: the Converse sidecar "is introducing too much friction";
//! Converse should "have access to everything that the worker has access to",
//! with "a log of the messages that the converse service sends ... in the
//! messages tab".
//!
//! OPENAI'S SERVER CONTROLS. The page holds the audio (WebRTC). Right after
//! this server opens the session (`converse_live::create`), it attaches a
//! second connection to the same session,
//! `wss://.../v1/live/sessions/{id}/attach`, with the API key. That connection
//! sees every transcript and every function call the delegated model makes,
//! and can answer them. So a tool runs ONCE, here, as the worker
//! (`converse_tools::run_tool`), whether or not the page is awake: a phone
//! locked mid-call no longer strands a call. The page is told
//! (`server_tools: true`). It posts each call too, gets this run's result to
//! show, and is told who answers OpenAI (`answered_by_server`). So when the
//! attach fails, or a deploy restarts the server mid-call and this connection
//! goes with it, the page answers instead and nothing runs twice
//! (`converse_tools::run_once`).
//!
//! THE TURN RULE is the page's (2026-12-18): results go back as
//! `response.item.create`, and ONE `response.create` follows once every call of
//! the reply is answered AND the reply that made them has finished; asking
//! earlier is refused by OpenAI and the result is never spoken.
//!
//! THE WORKER ANSWERS IN ITS OWN TIME. After `tell_worker`, this connection
//! watches the worker's latest reply; when a new one has settled it is handed
//! to the voice as commentary (it speaks it) and logged.
//!
//! THE LOG. One thread per call in the caller's direct message with the worker
//! (`conversations::converse_log_post`): what was heard, what the voice said,
//! each tool it used, and the worker's replies. Written as a record: never
//! delivered to the worker, never a push.
//!
//! Verdicts: converse_sideband_attached, converse_sideband_unattached,
//! converse_sideband_tool, converse_sideband_worker_replied,
//! converse_sideband_closed.

use super::AppState;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

/// A pause this long ends one line of what someone said.
const LINE_GAP: Duration = Duration::from_millis(1800);
/// The longest a call's connection is kept, whatever happens.
const MAX_CALL: Duration = Duration::from_secs(4 * 3600);
/// How long a worker's reply is waited for after a message to it.
const REPLY_WAIT: Duration = Duration::from_secs(20 * 60);
/// A reply counts as finished when it has not changed for this long.
const REPLY_SETTLE: Duration = Duration::from_secs(8);
/// An append holds at most 500 tokens.
const APPEND_CHARS: usize = 1600;
/// Event ids kept to drop the 3 s replay an attach starts with.
const SEEN_EVENTS: usize = 512;

/// What one call needs, captured when it started.
pub(crate) struct Call {
    pub(crate) worker: String,
    pub(crate) conversation_id: Option<String>,
    pub(crate) caller: super::converse_tools::Caller,
    pub(crate) log: Option<super::conversations::ConverseLog>,
    pub(crate) model: String,
}

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The attach address for a session opened at `base` (`https://.../v1`).
pub(crate) fn attach_url(base: &str, session_id: &str) -> String {
    let b = base.trim_end_matches('/');
    let ws = if let Some(r) = b.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = b.strip_prefix("http://") {
        format!("ws://{r}")
    } else {
        b.to_string()
    };
    format!("{ws}/live/sessions/{session_id}/attach")
}

/// Attach to the session. The key goes in the header only and is scrubbed
/// from any error.
pub(crate) async fn attach(base: &str, key: &str, session_id: &str) -> Result<Socket, String> {
    let mut req = attach_url(base, session_id).into_client_request().map_err(|e| e.to_string())?;
    let auth = format!("Bearer {key}").parse().map_err(|_| "the key is not a valid header".to_string())?;
    req.headers_mut().insert("authorization", auth);
    match tokio::time::timeout(Duration::from_secs(8), tokio_tungstenite::connect_async(req)).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(super::converse::scrub_key(key, &e.to_string())),
        Err(_) => Err("no answer within 8 seconds".into()),
    }
}

/// Run the call's side on its own task.
pub(crate) fn spawn(state: AppState, ws: Socket, call: Call) {
    tokio::spawn(async move { run(state, ws, call).await });
}

/// When to ask for the next reply: once every tool call is answered and the
/// reply that made them is done (the page's rule, `_vxRtRespond`).
#[derive(Default, Debug)]
pub(crate) struct Turns {
    open: HashSet<String>,
    ran: HashSet<String>,
    active: bool,
    want: bool,
}

impl Turns {
    /// A function call arrived; false when it already ran (a replayed event).
    pub(crate) fn call(&mut self, call_id: &str) -> bool {
        if !self.ran.insert(call_id.to_string()) {
            return false;
        }
        self.open.insert(call_id.to_string());
        true
    }
    pub(crate) fn reply_started(&mut self) {
        self.active = true;
    }
    /// A reply finished; true when the next one should be asked for now.
    pub(crate) fn reply_done(&mut self) -> bool {
        self.active = false;
        if self.want && self.open.is_empty() {
            self.want = false;
            return true;
        }
        false
    }
    /// A result went back; true when the next reply should be asked for now.
    pub(crate) fn answered(&mut self, call_id: &str) -> bool {
        self.open.remove(call_id);
        if !self.open.is_empty() {
            return false;
        }
        if self.active {
            self.want = true;
            return false;
        }
        true
    }
}

/// One speaker's line being heard, settled after a pause.
#[derive(Default)]
struct Line {
    text: String,
    last: Option<Instant>,
}

impl Line {
    fn add(&mut self, delta: &str, now: Instant) -> Option<String> {
        let ended = self.last.is_some_and(|l| now.duration_since(l) > LINE_GAP);
        let done = if ended { self.take() } else { None };
        if self.text.is_empty() {
            self.text = delta.trim_start().to_string();
        } else {
            self.text.push_str(delta);
        }
        self.last = Some(now);
        done
    }
    fn settle(&mut self, now: Instant) -> Option<String> {
        if self.last.is_some_and(|l| now.duration_since(l) > LINE_GAP) { self.take() } else { None }
    }
    fn take(&mut self) -> Option<String> {
        self.last = None;
        let t = std::mem::take(&mut self.text).trim().to_string();
        (!t.is_empty()).then_some(t)
    }
}

/// How a tool call reads in the log: its name and the argument that says what
/// it was about, then how it went.
pub(crate) fn tool_line(name: &str, args: &Value, result: &Value) -> String {
    let a = super::converse_tools::parse_args(args);
    let pick = ["action", "path", "query", "to", "text", "request", "name", "lines"]
        .iter()
        .filter_map(|k| match &a[*k] {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ");
    let what: String = pick.chars().take(160).collect();
    // A refusal is a JSON body; its reason is the part a person reads.
    let out = result["output"].as_str().unwrap_or("");
    let why = serde_json::from_str::<Value>(out).ok().and_then(|v| v["error"].as_str().or(v["body"]["error"].as_str()).map(str::to_string)).unwrap_or_else(|| out.to_string());
    let why: String = why.chars().take(300).collect();
    let how = if result["ok"] == true {
        "done".to_string()
    } else if result["refused"] == true {
        format!("refused: {why}")
    } else {
        format!("failed: {why}")
    };
    if what.is_empty() { format!("Used {name}: {how}") } else { format!("Used {name} ({what}): {how}") }
}

/// What reaches the loop from the tasks it starts.
enum Inbound {
    ToolDone { call_id: String, name: String, args: Value, result: Value, watch: Option<(String, Option<String>)> },
    WorkerReplied(String),
}

fn event_id(kind: &str) -> String {
    format!("{kind}_{}", ulid::Ulid::new().to_string().to_ascii_lowercase())
}

async fn send(ws: &mut Socket, v: Value) -> bool {
    ws.send(Message::Text(v.to_string())).await.is_ok()
}

/// What this connection writes to the call's log (converse_log.rs).
struct Log<'a> {
    state: &'a AppState,
    call: &'a Call,
    lines: usize,
    /// Tool lines waiting for the sentence that asked for them: a call can be
    /// made before the last words of the request have been transcribed.
    later: VecDeque<(Instant, String)>,
}

impl Log<'_> {
    async fn write(&mut self, by_person: bool, body: &str) {
        if let (Some(log), Some(id)) = (self.call.log.as_ref(), self.call.conversation_id.as_deref()) {
            super::converse_log::line(self.state, log, &self.call.worker, id, &self.call.model, by_person, body).await;
            self.lines += 1;
        }
    }
    fn after_speech(&mut self, body: String) {
        self.later.push_back((Instant::now(), body));
    }
    async fn flush(&mut self, all: bool) {
        while self.later.front().is_some_and(|(at, _)| all || at.elapsed() > LINE_GAP) {
            if let Some((_, body)) = self.later.pop_front() {
                self.write(false, &body).await;
            }
        }
    }
}

async fn run(state: AppState, mut ws: Socket, call: Call) {
    let started = Instant::now();
    let worker = call.worker.clone();
    let mut log = Log { state: &state, call: &call, lines: 0, later: VecDeque::new() };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Inbound>();
    let mut turns = Turns::default();
    let (mut heard, mut said) = (Line::default(), Line::default());
    let mut seen: VecDeque<String> = VecDeque::new();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let (mut tools, mut replies) = (0usize, 0usize);
    let mut reason = String::from("connection_lost");
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let now = Instant::now();
                if let Some(t) = heard.settle(now) { log.write(true, &t).await; }
                if heard.text.is_empty() { log.flush(false).await; }
                if let Some(t) = said.settle(now) { log.write(false, &t).await; }
                if started.elapsed() > MAX_CALL { reason = "max_call".into(); break; }
            }
            Some(msg) = rx.recv() => match msg {
                Inbound::ToolDone { call_id, name, args, result, watch } => {
                    tools += 1;
                    let output = result["output"].as_str().unwrap_or("").to_string();
                    let sent = send(&mut ws, json!({"type": "response.item.create", "event_id": event_id("out"),
                        "item": {"type": "function_call_output", "call_id": call_id, "output": output}})).await;
                    if sent && turns.answered(&call_id) {
                        send(&mut ws, json!({"type": "response.create", "event_id": event_id("resp")})).await;
                    }
                    tracing::info!(worker = %worker, tool = %name, ok = result["ok"] == true, sent, measured = true, n_considered = 1,
                        verdict = "converse_sideband_tool", "[converse] the server ran a voice tool call and returned it to the call");
                    log.after_speech(tool_line(&name, &args, &result));
                    if let Some((before, at)) = watch.filter(|_| result["ok"] == true) {
                        let (tx2, w2) = (tx.clone(), worker.clone());
                        tokio::spawn(async move {
                            let Some(reply) = await_reply(&w2, before, at).await else { return };
                            if tx2.send(Inbound::WorkerReplied(reply)).is_err() {
                                tracing::info!(worker = %w2, verdict = "converse_sideband_reply_after_call", measured = true, n_considered = 1, "the worker replied after the call ended; its reply is in the worker's own log");
                            }
                        });
                    }
                }
                Inbound::WorkerReplied(text) => {
                    replies += 1;
                    let content: String = format!("[{worker} replied] {text}").chars().take(APPEND_CHARS).collect();
                    let sent = send(&mut ws, json!({"type": "session.commentary.append", "event_id": event_id("reply"),
                        "delegation_id": Value::Null, "content": content})).await;
                    tracing::info!(worker = %worker, chars = text.chars().count(), sent, measured = true, n_considered = 1,
                        verdict = "converse_sideband_worker_replied", "[converse] the worker answered a voice message; the voice was given it");
                    log.write(false, &format!("{worker} replied: {text}")).await;
                }
            },
            frame = ws.next() => {
                let Some(Ok(frame)) = frame else { break };
                let text = match frame {
                    Message::Text(t) => t,
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(m) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(id) = m["event_id"].as_str() {
                    if seen.iter().any(|s| s == id) { continue; }
                    seen.push_back(id.to_string());
                    if seen.len() > SEEN_EVENTS { seen.pop_front(); }
                }
                let now = Instant::now();
                match m["type"].as_str().unwrap_or("") {
                    "session.input_transcript.delta" => {
                        if let Some(t) = heard.add(m["delta"].as_str().unwrap_or(""), now) { log.write(true, &t).await; }
                    }
                    "session.output_transcript.delta" => {
                        if let Some(t) = said.add(m["delta"].as_str().unwrap_or(""), now) { log.write(false, &t).await; }
                    }
                    "session.closed" => { reason = m["reason"].as_str().unwrap_or("closed").to_string(); break; }
                    "error" => tracing::warn!(worker = %worker, code = %m["error"]["code"].as_str().unwrap_or(""),
                        message = %m["error"]["message"].as_str().unwrap_or(""), measured = true, n_considered = 1,
                        verdict = "converse_sideband_error", "[converse] OpenAI reported an error on the call"),
                    "response.event" => {
                        let e = &m["event"];
                        match e["type"].as_str().unwrap_or("") {
                            "response.created" => turns.reply_started(),
                            "response.output_item.done" if e["item"]["type"] == "function_call" => {
                                let it = &e["item"];
                                let call_id = it["call_id"].as_str().unwrap_or("").to_string();
                                if call_id.is_empty() || !turns.call(&call_id) { continue; }
                                let name = it["name"].as_str().unwrap_or("").to_string();
                                let args = it["arguments"].clone();
                                let (st, caller, w, cid, tx2) = (state.clone(), call.caller.clone(), worker.clone(), call.conversation_id.clone(), tx.clone());
                                tokio::spawn(async move {
                                    let watch = if name == "tell_worker" { Some(last_reply(&w).await) } else { None };
                                    let result = super::converse_tools::run_once(&st, &caller, &w, cid.as_deref(), &name, &call_id, &args).await;
                                    if tx2.send(Inbound::ToolDone { call_id, name, args, result, watch }).is_err() {
                                        tracing::info!(verdict = "converse_sideband_tool_after_call", measured = true, n_considered = 1, "a tool finished after the call ended; its result is in the call's tool log");
                                    }
                                });
                            }
                            "response.completed" | "response.failed" | "response.incomplete" | "response.cancelled" if turns.reply_done() => {
                                send(&mut ws, json!({"type": "response.create", "event_id": event_id("resp")})).await;
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(t) = heard.take() { log.write(true, &t).await; }
    log.flush(true).await;
    if let Some(t) = said.take() { log.write(false, &t).await; }
    let minutes = started.elapsed().as_secs_f64() / 60.0;
    if let Some(id) = call.conversation_id.as_deref() {
        // Hung up: the log is closed. Lost: the call goes on, the page answers
        // its tools, and the rest of the log comes from its saves.
        if let (true, Some(l)) = (reason != "connection_lost", call.log.as_ref()) {
            super::converse_log::ended(&state, l, &worker, id, &call.model, &format!("Call ended after {minutes:.1} minutes ({reason}).")).await;
        }
        super::converse_log::attached(&state, call.log.as_ref(), id, false).await;
    }
    tracing::info!(worker = %worker, reason = %reason, minutes, tools, replies, log_lines = log.lines, measured = true, n_considered = 1,
        verdict = "converse_sideband_closed", "[converse] a voice call's server connection ended");
}

/// The worker's latest reply and when it was made.
async fn last_reply(worker: &str) -> (String, Option<String>) {
    let w = worker.to_string();
    tokio::task::spawn_blocking(move || super::session_verbs::last_assistant_message_at(&w, 6000)).await.unwrap_or_default()
}

/// Wait for a reply newer than `before`, then for it to stop changing.
async fn await_reply(worker: &str, before: String, at: Option<String>) -> Option<String> {
    let deadline = Instant::now() + REPLY_WAIT;
    let mut seen: Option<(String, Instant)> = None;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (text, when) = last_reply(worker).await;
        if text.trim().is_empty() || (text == before && when == at) {
            continue;
        }
        match &seen {
            Some((t, since)) if *t == text => {
                if since.elapsed() >= REPLY_SETTLE {
                    return Some(text);
                }
            }
            _ => seen = Some((text, Instant::now())),
        }
    }
    seen.map(|(t, _)| t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_attach_address_is_the_sessions_own() {
        assert_eq!(attach_url("https://api.openai.com/v1", "sess_1"), "wss://api.openai.com/v1/live/sessions/sess_1/attach");
        assert_eq!(attach_url("http://127.0.0.1:9/v1/", "s"), "ws://127.0.0.1:9/v1/live/sessions/s/attach");
    }

    #[test]
    fn the_next_reply_is_asked_for_once_every_call_is_answered_and_its_reply_is_done() {
        let mut t = Turns::default();
        t.reply_started();
        assert!(t.call("a") && t.call("b"));
        assert!(!t.call("a"), "a replayed call does not run twice");
        assert!(!t.answered("a"), "b is still open");
        assert!(!t.answered("b"), "its reply is still being made");
        assert!(t.reply_done(), "asked once the reply is done");
        assert!(!t.reply_done(), "and only once");
        // A call answered after its reply finished asks straight away.
        t.reply_started();
        t.call("c");
        assert!(!t.reply_done());
        assert!(t.answered("c"));
    }

    #[test]
    fn a_line_ends_at_a_pause() {
        let mut l = Line::default();
        let t0 = Instant::now();
        assert_eq!(l.add(" Open the", t0), None);
        assert_eq!(l.add(" readme.", t0 + Duration::from_millis(300)), None);
        assert_eq!(l.settle(t0 + Duration::from_millis(900)), None, "not yet a pause");
        assert_eq!(l.add(" And then", t0 + Duration::from_secs(4)).as_deref(), Some("Open the readme."), "a new line after a pause");
        assert_eq!(l.settle(t0 + Duration::from_secs(7)).as_deref(), Some("And then"));
        assert_eq!(l.take(), None);
    }

    #[test]
    fn a_tool_line_says_what_it_was_about_and_how_it_went() {
        let ok = json!({"ok": true, "refused": false, "output": "x"});
        assert_eq!(tool_line("worker_files", &json!("{\"action\":\"read\",\"path\":\"README.md\"}"), &ok), "Used worker_files (read README.md): done");
        let no = json!({"ok": false, "refused": true, "output": "{\"error\":\"not in reach\"}"});
        assert_eq!(tool_line("message_worker", &json!({"to": "x", "text": "hi"}), &no), "Used message_worker (x hi): refused: not in reach", "the reason, not the JSON");
        assert_eq!(tool_line("worker_status", &Value::Null, &ok), "Used worker_status: done");
        let failed = json!({"ok": false, "refused": false, "output": "{\"body\":{\"code\":\"c\",\"error\":\"owner only\"},\"status\":403}"});
        assert_eq!(tool_line("amux_call", &Value::Null, &failed), "Used amux_call: failed: owner only", "an API error's reason, not its JSON");
    }

    /// A stand-in for OpenAI's attach endpoint: it sends `events`, then
    /// collects what the server sends back until the server closes.
    #[allow(clippy::result_large_err)] // the handshake callback's error type is tungstenite's
    async fn stub(events: Vec<Value>) -> (String, tokio::sync::oneshot::Receiver<Vec<Value>>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(s, |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                assert_eq!(req.uri().path(), "/v1/live/sessions/sess_9/attach");
                assert_eq!(req.headers().get("authorization").unwrap(), "Bearer sk-test");
                Ok(resp)
            }).await.unwrap();
            for e in events {
                ws.send(Message::Text(e.to_string())).await.unwrap();
            }
            let mut got = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                match tokio::time::timeout(Duration::from_millis(400), ws.next()).await {
                    Ok(Some(Ok(Message::Text(t)))) => {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        let done = v["type"] == "response.create";
                        got.push(v);
                        if done {
                            break;
                        }
                    }
                    Ok(None) | Ok(Some(Err(_))) => break,
                    _ => {}
                }
            }
            let _ = ws.send(Message::Text(json!({"type": "session.closed", "reason": "close_requested"}).to_string())).await;
            let _ = tx.send(got);
        });
        (format!("http://{addr}/v1"), rx)
    }

    #[tokio::test]
    async fn a_function_call_runs_once_on_the_server_and_the_next_reply_follows_its_result() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState {
            store: std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap()),
            started: Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let call_ev = |id: &str| json!({"type": "response.event", "event_id": id, "delegation_id": "d1",
            "event": {"type": "response.output_item.done", "item": {"type": "function_call", "call_id": "call_1", "name": "no_such_tool", "arguments": "{}"}}});
        let (base, got) = stub(vec![
            json!({"type": "response.event", "event_id": "e1", "event": {"type": "response.created"}}),
            call_ev("e2"),
            call_ev("e2"),   // the attach replay: the same event again
            call_ev("e3"),   // the same call in a new event: still once
            json!({"type": "response.event", "event_id": "e4", "event": {"type": "response.completed"}}),
        ]).await;
        let ws = attach(&base, "sk-test", "sess_9").await.unwrap();
        let caller = super::super::converse_tools::Caller { ident: vec![], member: false };
        spawn(state, ws, Call { worker: "w1".into(), conversation_id: None, caller, log: None, model: "gpt-live-1.2".into() });
        let got = tokio::time::timeout(Duration::from_secs(15), got).await.unwrap().unwrap();
        let outs: Vec<&Value> = got.iter().filter(|v| v["type"] == "response.item.create").collect();
        assert_eq!(outs.len(), 1, "one result for one call: {got:?}");
        assert_eq!(outs[0]["item"]["call_id"], "call_1");
        assert!(outs[0]["item"]["output"].as_str().unwrap().contains("no tool no_such_tool"), "{:?}", outs[0]);
        assert_eq!(got.last().unwrap()["type"], "response.create", "then the next reply: {got:?}");
        assert_eq!(got.iter().filter(|v| v["type"] == "response.create").count(), 1);
    }
}
