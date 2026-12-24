//! Converse tools: a voice conversation acts AS ITS WORKER (owner, 2026-12-10:
//! "It should be able to interact with the worker and just everything around
//! Amux, like full MCP, et cetera, but it should be worker bound, so as if I'm
//! interacting with the worker").
//!
//!   POST /api/converse/{worker}/tool   {name, arguments, call_id?, conversation_id?}
//!
//! The Realtime model (browser WebRTC, or the native iOS app over WebSocket)
//! calls a function; the client forwards it here and passes `output` back to
//! the model. The tools are:
//!
//! - `ask_worker`: the worker's chat companion (`<worker>@chat`), which answers
//!   beside the worker without interrupting it. The browser answers this one
//!   itself over the Chat tab's stream; the native app, whose page is
//!   suspended when the phone is locked, sends it here and this route waits
//!   for the companion's reply.
//! - `tell_worker`: the worker's own terminal, through the ordinary send path
//!   (queued if the worker is busy). Only when the owner says so.
//! - `worker_sidecar`: the worker's named sidecars (converse_sidecar.rs).
//! - `read_more`: the next part of a result that was cut for voice, from the
//!   conversation's tool log. Terminal reads keep their NEWEST end; everything
//!   else keeps its start.
//! - `amux_<tool>`: amux's own MCP tool set (`discover::tool_defs`:
//!   discover, search, call, troubleshoot, events), derived from the MCP
//!   server's list so a new MCP tool reaches voice on the next build.
//!
//! WHO EACH ONE RUNS AS. The `amux_*` tools run as THE WORKER: the loopback hop
//! carries `X-Amux-Session: <worker>` and a per-call run token
//! (`worker_identity::mint_run`, the token a scheduled shell run of that lane
//! gets), and never the owner's bearer. So the worker's scope, groups, board
//! switch and every owner-only refusal apply exactly as when the worker itself
//! calls. On top of that, before anything is sent, a call is refused when the
//! worker's `boundaries.toml` deny rules would refuse the same request as a
//! `curl` (`boundary_refused`), or when it is an owner-only decision such as
//! approving a held send, a payment or a grant (`owner_only_refused`).
//! `ask_worker` and `tell_worker` relay the OWNER's words, so they run with the
//! caller's own credential.
//!
//! LINEAGE. Every hop carries the via `converse:<worker>` (mcp_lineage), so a
//! message it sends is stored as type `mcp`, origin `converse:<worker>` ("owner
//! via Converse (<worker>)"), and the interaction ledger records
//! `claimed=converse:<worker>` beside the proven actor.
//!
//! VOICE. The model hears at most [`VOICE_OUTPUT_CHARS`] of a result; the full
//! result is appended to `<AMUX_HOME>/converse/<worker>/<conversation_id>.tools`
//! (JSON lines, deleted with the conversation) and returned by
//! `GET /api/converse/{worker}/conversations/{id}` as `tool_calls`.
//!
//! SIGNAL: one `verdict=converse_tool_call` line per call with worker, tool,
//! ok, refused, code, status and duration.

use super::AppState;
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

/// What the model hears of one tool result.
pub(crate) const VOICE_OUTPUT_CHARS: usize = 2000;
/// A screen is mostly short rows and box drawing, so it gets more room.
const VOICE_TERMINAL_CHARS: usize = 4000;
/// A tool description the model reads every turn: one or two sentences.
const DESC_MAX_CHARS: usize = 220;
/// A whole function description, effect label included.
const VOICE_DESC_MAX: usize = 240;
/// How long a server-side `ask_worker` waits for the chat companion.
const ASK_WAIT: Duration = Duration::from_secs(150);
/// How much of the voice conversation an `ask_worker` request carries.
pub(crate) const ASK_CONTEXT_CHARS: usize = 3000;

/// An `ask_worker` request with the conversation it came from, so the
/// companion answers the question the owner actually asked.
pub(crate) fn with_conversation(request: &str, heard: &str) -> String {
    let heard = heard.trim();
    if heard.is_empty() {
        request.to_string()
    } else {
        format!("{request}\n\n(The voice conversation so far, for context:\n{heard})")
    }
}
/// One tool result kept in the conversation's tool log.
const LOG_RESULT_MAX_BYTES: usize = 200_000;

// ---- the tool list ----------------------------------------------------------

fn compact(desc: &str) -> String {
    let d = desc.split_whitespace().collect::<Vec<_>>().join(" ");
    // Up to the second sentence end, then the hard cap.
    let mut cut = d.len();
    let mut ends = 0;
    for (i, c) in d.char_indices() {
        if c == '.' && d[i + 1..].starts_with(' ') {
            ends += 1;
            if ends == 2 {
                cut = i + 1;
                break;
            }
        }
    }
    let d = &d[..cut];
    if d.chars().count() > DESC_MAX_CHARS {
        format!("{}...", d.chars().take(DESC_MAX_CHARS - 3).collect::<String>())
    } else {
        d.to_string()
    }
}

/// Every function tool a Converse session gets, in the order the model sees
/// them. The `amux_*` tools are the MCP server's own list, compacted.
pub(crate) fn voice_tools() -> Vec<Value> {
    // THE WORKER'S OWN CAPABILITIES, DIRECTLY (owner, 2026-12-19: the sidecar
    // "introduces too much friction"). A question used to go to a second agent
    // (`<worker>@converse`) and wait up to 150 s for it; the model that calls
    // these tools now reads the files, the terminal and the board itself, and
    // anything only the worker can answer is a message to the worker.
    let mut out = vec![
        json!({
            "type": "function",
            "name": "worker_status",
            "description": "Instant, read only: the worker's status now (working, idle, waiting, blocked), its current card, open cards, recent messages and latest reply.",
            "parameters": {"type": "object", "properties": {}},
        }),
        json!({
            "type": "function",
            "name": "tell_worker",
            "description": "Message the worker: a question only it can answer, or work for it to do. It answers in its own time and its reply is read out when it arrives. via send (default) now, queued if busy; via steer for its next turn.",
            "parameters": {
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "The message, in the owner's words."},
                    "via": {"type": "string", "enum": ["send", "steer"], "description": "send (default) or steer."},
                },
                "required": ["text"],
            },
        }),
        json!({
            "type": "function",
            "name": "worker_files",
            "description": "Read only: the worker's files. list a folder, read a file, or search file contents. A relative path is inside the worker's folder.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "read", "search"]},
                    "path": {"type": "string", "description": "A file or folder; the worker's folder if left out."},
                    "query": {"type": "string", "description": "search: the words to find."},
                },
                "required": ["action"],
            },
        }),
        json!({
            "type": "function",
            "name": "message_worker",
            "description": "Send a message to another worker as this worker, when the owner asks. Only workers this one may message (its groups); its reply goes to this worker.",
            "parameters": {
                "type": "object",
                "properties": {
                    "to": {"type": "string", "description": "The other worker's name."},
                    "text": {"type": "string", "description": "The message."},
                },
                "required": ["to", "text"],
            },
        }),
        json!({
            "type": "function",
            "name": "read_terminal",
            "description": "Read the last lines of the worker's own terminal: what it is doing or showing right now. Reading only; nothing is typed.",
            "parameters": {
                "type": "object",
                "properties": {"lines": {"type": "number", "description": "How many lines, 20 to 400 (default 120)."}},
            },
        }),
        json!({
            "type": "function",
            "name": "worker_board",
            "description": "The worker's own board: list, add, note or move its cards; enable turns its board on (records only) when it has none.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "add", "note", "move", "enable"]},
                    "title": {"type": "string", "description": "add: the card's title"},
                    "id": {"type": "string", "description": "note, move: the card id"},
                    "text": {"type": "string", "description": "note: the text to append"},
                    "status": {"type": "string", "description": "add, move: todo, doing, done, backlog"},
                    "reason": {"type": "string", "description": "enable: why, in the owner's words"},
                },
                "required": ["action"],
            },
        }),
        super::converse_sidecar::tool(),
        json!({
            "type": "function",
            "name": "read_more",
            "description": "Read only. The rest of a tool result that was cut for voice: part 2, then 3 and so on. A terminal goes back to older lines; anything else goes forward.",
            "parameters": {
                "type": "object",
                "properties": {
                    "part": {"type": "number", "description": "Which part, from 2 (default 2)."},
                    "tool": {"type": "string", "description": "Whose result, such as amux_call; the latest one if left out."},
                },
            },
        }),
    ];
    if let Some(defs) = super::discover::tool_defs().as_array() {
        for d in defs {
            let Some(name) = d["name"].as_str() else { continue };
            let mut desc = compact(d["description"].as_str().unwrap_or(""));
            if name == "call" {
                desc = "Call an amux API route as this worker (method, path such as /api/board?session=me, optional body). Find the route with amux_search or amux_discover first.".into();
            }
            // THE EFFECT, IN THE WORDS THE MODEL READS (owner, 2026-12-15). A
            // Realtime function has no annotations field, so the MCP tool's
            // readOnlyHint / destructiveHint went nowhere and amux_session read
            // like amux_call. The label leads, so a compacted description keeps it.
            out.push(json!({
                "type": "function",
                "name": format!("amux_{name}"),
                "description": labelled(effect_label(effect_of_annotations(&d["annotations"])), &desc),
                "parameters": d["inputSchema"].clone(),
            }));
        }
    }
    out
}

/// What a tool does to the world, from its MCP annotations.
fn effect_of_annotations(a: &Value) -> &'static str {
    if a["readOnlyHint"] == true {
        "read_only"
    } else if a["destructiveHint"] == true {
        "may_change_or_delete"
    } else {
        "changes_state"
    }
}

fn effect_label(effect: &str) -> &'static str {
    match effect {
        "read_only" => "Read only.",
        "may_change_or_delete" => "May write or delete (a GET only reads); confirm first.",
        _ => "Writes; confirm first.",
    }
}

/// A label and a description in the model's per-tool budget: the label is
/// kept whole and the description gives way.
fn labelled(label: &str, desc: &str) -> String {
    let room = VOICE_DESC_MAX.saturating_sub(label.chars().count() + 1);
    let d = if desc.chars().count() > room { format!("{}...", desc.chars().take(room.saturating_sub(3)).collect::<String>()) } else { desc.to_string() };
    format!("{label} {d}")
}

/// `GET /api/converse/tools`: the manifest, for the owner and the clients.
pub(crate) async fn manifest_route() -> Response {
    let tools = tool_manifest();
    tracing::debug!(measured = true, n_considered = tools.len(), verdict = "converse_tool_manifest",
        "converse: the voice tool manifest was read");
    Json(json!({ "measured": true, "n_considered": tools.len(), "tools": tools,
                 "discovery": { "mcp": "/api/mcp-server", "openapi": "/api/openapi.json", "guide": "/llms.txt" } })).into_response()
}

/// Every voice tool with what it does and how it travels (owner, 2026-12-15:
/// "proper labeling of transports"). Built from the same list the Realtime
/// session gets, so a tool cannot be offered and missing here. Every call
/// takes one path into amux: the Realtime model emits a function call, the
/// client (browser over WebRTC, the iOS app over WebSocket) forwards it to
/// `POST /api/converse/{worker}/tool`, and the result goes back to the model.
/// The Realtime API's own remote-MCP tool is not used: it would need the
/// model provider's servers to reach this amux and hold a credential for it.
pub(crate) fn tool_manifest() -> Vec<Value> {
    let mcp = super::discover::tool_defs();
    let mcp_annotations = |n: &str| {
        mcp.as_array().and_then(|a| a.iter().find(|t| t["name"] == n)).map(|t| t["annotations"].clone()).unwrap_or(Value::Null)
    };
    voice_tools().iter().filter_map(|t| t["name"].as_str().map(str::to_string)).map(|name| {
        let (effect, target, runs_as) = match name.as_str() {
            "ask_worker" => ("asks_an_agent", "Converse's sidecar agent for this worker (<worker>@converse); the browser may read its answer from the Chat stream", "owner"),
            "ask_chat" => ("asks_an_agent", "the worker's Chat tab (<worker>@chat), where the owner reads it", "owner"),
            "worker_status" => ("read_only", "amux's view of the worker: status, cards, recent messages", "owner"),
            "worker_files" => ("read_only", "the worker's files through GET /api/fs/list, /api/fs/read and /api/fs/search; a relative path is inside its CC_DIR", "worker"),
            "message_worker" => ("changes_state", "another worker in this one's reach, through POST /api/sessions/{to}/send", "worker"),
            "read_terminal" => ("read_only", "the worker's terminal, read", "owner"),
            "tell_worker" => ("changes_state", "the worker: via send, its terminal through POST /api/sessions/{worker}/send (queued if busy); via steer, its steering queue through POST /api/sessions/{worker}/steer, delivered at the next turn boundary", "owner"),
            "worker_board" => ("changes_state", "the worker's own board (/api/board); list reads, add/note/move write", "worker"),
            "worker_sidecar" => ("changes_state", "the worker's sidecars (/api/sessions/{worker}/sidecars); list and read only read", "owner"),
            "read_more" => ("read_only", "this conversation's own tool log", "owner"),
            n if n.starts_with("amux_") => (effect_of_annotations(&mcp_annotations(&n[5..])),
                "the amux MCP server (POST /api/mcp-server, JSON-RPC 2.0 over HTTP), on loopback with the worker's identity and a run token", "worker"),
            _ => ("unknown", "unlabelled", "unknown"),
        };
        json!({ "name": name, "effect": effect, "runs_as": runs_as, "target": target,
                "path": "function call -> the server's sideband on a GPT-Live call, or the client's POST /api/converse/{worker}/tool otherwise -> target" })
    }).collect()
}

// ---- planning (pure) ----------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Plan {
    Refuse { code: &'static str, why: String },
    /// One of the MCP tools, run as the worker.
    Mcp { tool: String, args: Value },
    /// The Converse sidecar (`chat` false) or the Chat tab (`chat` true), as the owner.
    Ask { request: String, chat: bool },
    /// The worker, as the owner: `send` types into its terminal now (or
    /// queues behind a busy turn); `steer` goes on its steering queue for the
    /// next turn boundary and is recorded as a steer.
    Tell { text: String, via: &'static str },
    /// The worker's terminal, read only.
    Peek { lines: u32 },
    /// One of the worker's sidecars, as the owner.
    Sidecar(super::converse_sidecar::Ask),
    /// Another part of an earlier result in this conversation.
    More { part: usize, tool: String },
    /// The worker's live state, computed from amux's records.
    Status,
    /// The worker's files, read only, as the worker: a GET on /api/fs/*.
    Files { path: String },
    /// A message to another worker this one may reach, sent as this worker.
    Message { to: String, text: String },
    /// The worker's own board, as the worker. `method`/`path`/`body` is the
    /// request; `card` is the card it must belong to the worker (note, move).
    Board { method: String, path: String, body: Option<Value>, card: Option<String> },
}

/// The worker names a request addresses, other than `worker` itself (its
/// `@chat` companion is the worker). Converse acts on ONE worker (owner,
/// 2026-12-11: "Converse may act only on the worker it was opened from, never
/// another worker"), so any of these refuses the call. `is_worker` says
/// whether a name is a registered worker, so an email address or a free-text
/// `to` is not mistaken for one.
pub(crate) fn other_workers_named(worker: &str, path: &str, body: &Value, is_worker: &dyn Fn(&str) -> bool) -> Vec<String> {
    let base = |n: &str| n.split('@').next().unwrap_or("").to_string();
    let mut names: Vec<String> = Vec::new();
    let (p, q) = path.split_once('?').unwrap_or((path, ""));
    let segs: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    for (i, seg) in segs.iter().enumerate() {
        if i > 0 && segs[i - 1] != "api" && matches!(segs[i - 1], "sessions" | "converse" | "workers" | "worker") {
            names.push(urldecode(seg));
        }
    }
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if matches!(k, "session" | "worker" | "name" | "to" | "target" | "assignee" | "sessions") {
                names.extend(urldecode(v).split(',').map(str::to_string));
            }
        }
    }
    if let Some(o) = body.as_object() {
        for k in ["session", "worker", "to", "target", "assignee", "name", "sessions", "workers"] {
            match o.get(k) {
                Some(Value::String(v)) => names.push(v.clone()),
                Some(Value::Array(a)) => names.extend(a.iter().filter_map(|x| x.as_str().map(str::to_string))),
                _ => {}
            }
        }
    }
    let mut out: Vec<String> = names
        .into_iter()
        .map(|n| base(n.trim()))
        .filter(|n| !n.is_empty() && n != worker && n != "me" && is_worker(n))
        .collect();
    out.sort();
    out.dedup();
    out
}

pub(crate) fn urldecode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                    Ok(v) => { out.push(v); i += 3; }
                    Err(_) => { out.push(b'%'); i += 1; }
                }
            }
            b'+' => { out.push(b' '); i += 1; }
            c => { out.push(c); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The workers this call names that `worker` may not message, with the send
/// path's own reason. Converse carries the worker's REACH (owner, 2026-12-11
/// 4:05pm, MSG-141697: "exactly like amux send from that worker"): an admin
/// worker reaches every worker, a grouped one the members of its groups and
/// open groups, a paired peer its pair. `reach` is that check:
/// session_verbs::peer_input_refusal, not a second copy of it.
fn unreachable(others: &[String], reach: &dyn Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    others.iter().filter_map(|o| reach(o).map(|why| (o.clone(), why))).collect()
}

/// The worker a spoken name means. A name is matched exactly against the
/// worker list, else by case when that is unambiguous: the voice writes
/// "Cedar" for cedar. `env_path(name).exists()` cannot answer this, because
/// macOS's disk ignores case, so "Cedar" found cedar's file and the message
/// was queued for a worker named "Cedar" that does not exist (2026-12-19).
pub(crate) fn worker_named(name: &str) -> Option<String> {
    let names: Vec<String> = std::fs::read_dir(super::session_verbs::sessions_dir())
        .map(|d| d.flatten().filter_map(|e| e.file_name().to_str().and_then(|f| f.strip_suffix(".env")).map(str::to_string)).collect())
        .unwrap_or_default();
    if names.iter().any(|n| n == name) {
        return Some(name.to_string());
    }
    let mut by_case = names.into_iter().filter(|n| n.eq_ignore_ascii_case(name));
    match (by_case.next(), by_case.next()) {
        (Some(one), None) => Some(one),
        _ => None,
    }
}

fn reach_refusal(worker: &str, refused: &[(String, String)]) -> Plan {
    let names: Vec<&str> = refused.iter().map(|(o, _)| o.as_str()).collect();
    Plan::Refuse {
        code: "converse_reach_refused",
        why: format!("this conversation has {worker}'s reach, and {worker} may not message {}: {}",
            names.join(", "), refused.first().map(|(_, w)| w.as_str()).unwrap_or("")),
    }
}

/// The model sends `arguments` as a JSON string; a client may pass an object.
pub(crate) fn parse_args(raw: &Value) -> Value {
    match raw {
        Value::String(s) => serde_json::from_str::<Value>(s).ok().filter(Value::is_object).unwrap_or_else(|| json!({})),
        Value::Object(_) => raw.clone(),
        _ => json!({}),
    }
}

/// An owner-only decision, refused for a voice call acting as the worker
/// whatever the worker's own gates would say: releasing a held send, a
/// payment, a grant, a credential. The server's own gates refuse most of these
/// for a worker too; this is the second wall, and it names the rule.
pub(crate) fn owner_only_refusal(method: &str, path: &str) -> Option<String> {
    if method == "GET" {
        // Reading is the worker's right; revealing a secret is not.
        let p = path.split('?').next().unwrap_or("").to_ascii_lowercase();
        if p.split('/').any(|seg| seg == "reveal") || p.starts_with("/api/vault/") && p.contains("/value") {
            return Some("revealing a stored secret is the owner's".into());
        }
        return None;
    }
    let p = path.split('?').next().unwrap_or("").to_ascii_lowercase();
    let segs: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    const DECISIONS: [&str; 9] = ["approve", "approve-all", "reject", "deny", "grant", "release", "reveal", "approvals-approve", "unlock"];
    if let Some(seg) = segs.iter().find(|s| DECISIONS.contains(s)) {
        return Some(format!("`{seg}` is an owner decision"));
    }
    const OWNER_FAMILIES: [&str; 7] = ["vault", "grants", "order", "payments", "cards", "connectors", "auth"];
    if segs.first() == Some(&"api") {
        if let Some(fam) = segs.get(1).filter(|f| OWNER_FAMILIES.contains(f)) {
            return Some(format!("changing /api/{fam} is the owner's"));
        }
    }
    None
}

/// What `boundaries.toml` says about this request as the worker would make it:
/// the same deny rules the worker's guard applies to its own `curl`.
pub(crate) fn boundary_refusal(registry: &[toml::Table], worker: &str, method: &str, path: &str, body: &Value) -> Option<(String, String)> {
    use crate::opencode::acp::{Approval, PermissionAsk};
    let mut cmd = format!("curl -sk -X {method} -H 'X-Amux-Session: {worker}' \"$AMUX_URL{path}\"");
    if !body.is_null() {
        cmd.push_str(&format!(" -H 'Content-Type: application/json' -d '{body}'"));
    }
    let ask = PermissionAsk {
        tool: "bash".into(),
        title: Some(cmd.clone()),
        kind: Some("execute".into()),
        locations: vec![cmd.clone()],
        input: Some(cmd),
        option_ids: vec!["once".into(), "reject".into()],
    };
    let d = crate::opencode::boundary_policy::BoundaryPolicy::from_registry(registry.to_vec()).decide_detailed(&ask);
    match (d.approval, d.refused_by) {
        (Approval::Reject, Some(by)) => Some(by),
        (Approval::Reject, None) => Some(("boundary".into(), "refused by boundaries.toml".into())),
        _ => None,
    }
}

/// Decide what a tool call is, and refuse it before anything is sent when it
/// cannot go. Pure: no I/O, so every refusal is unit-testable.
pub(crate) fn plan(registry: &[toml::Table], worker: &str, name: &str, raw_args: &Value) -> Plan {
    let reach = |other: &str| super::session_verbs::peer_input_refusal(worker, other).map(|r| r.reason);
    plan_with(registry, worker, name, raw_args, &reach)
}

/// `plan` with the reach check passed in, so a test can name who is reachable.
pub(crate) fn plan_with(registry: &[toml::Table], worker: &str, name: &str, raw_args: &Value, reach: &dyn Fn(&str) -> Option<String>) -> Plan {
    let args = parse_args(raw_args);
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    match name {
        "ask_worker" | "ask_chat" => {
            let r = s("request");
            if r.is_empty() { Plan::Refuse { code: "converse_tool_bad_args", why: format!("{name} needs a request") } } else { Plan::Ask { request: r, chat: name == "ask_chat" } }
        }
        "tell_worker" => {
            let t = s("text");
            // Owner, 2026-12-15: asked to steer, Converse could only type into
            // the terminal, so a steer arrived and was recorded as terminal input.
            let via = match s("via").as_str() {
                "" | "send" => Some("send"),
                "steer" => Some("steer"),
                _ => None,
            };
            match (t.is_empty(), via) {
                (true, _) => Plan::Refuse { code: "converse_tool_bad_args", why: "tell_worker needs the text to send".into() },
                (_, None) => Plan::Refuse { code: "converse_tool_bad_args", why: "tell_worker via is send (the default) or steer".into() },
                (false, Some(via)) => Plan::Tell { text: t, via },
            }
        }
        "worker_status" => Plan::Status,
        "worker_files" => {
            let dir = super::session_verbs::parse_env(worker).get("CC_DIR").unwrap_or("").trim().to_string();
            let p = s("path");
            let full = if p.is_empty() { dir.clone() } else if p.starts_with('/') || p.starts_with('~') || dir.is_empty() { p } else {
                format!("{}/{}", dir.trim_end_matches('/'), p.trim_start_matches("./"))
            };
            if full.is_empty() {
                return Plan::Refuse { code: "converse_tool_bad_args", why: "worker_files needs a path; this worker has no folder".into() };
            }
            let enc = super::converse::urlencode(&full);
            match s("action").as_str() {
                "list" => Plan::Files { path: format!("/api/fs/list?path={enc}") },
                "read" => Plan::Files { path: format!("/api/fs/read?path={enc}&max_bytes=200000") },
                "search" => {
                    let q = s("query");
                    if q.is_empty() {
                        return Plan::Refuse { code: "converse_tool_bad_args", why: "worker_files search needs a query".into() };
                    }
                    Plan::Files { path: format!("/api/fs/search?path={enc}&q={}&limit=40", super::converse::urlencode(&q)) }
                }
                other => Plan::Refuse { code: "converse_tool_bad_args", why: format!("worker_files has no action {other:?}: list, read or search") },
            }
        }
        "message_worker" => {
            let (said, text) = (s("to"), s("text"));
            let to = worker_named(&said).unwrap_or(said);
            if to.is_empty() || text.is_empty() {
                return Plan::Refuse { code: "converse_tool_bad_args", why: "message_worker needs to and text".into() };
            }
            if to == worker {
                return Plan::Refuse { code: "converse_tool_bad_args", why: format!("{to} is this worker; use tell_worker") };
            }
            if !super::session_verbs::valid_session_name(&to) || worker_named(&to).as_deref() != Some(to.as_str()) {
                return Plan::Refuse { code: "converse_tool_bad_args", why: format!("no worker named {to}") };
            }
            let refused = unreachable(std::slice::from_ref(&to), reach);
            if !refused.is_empty() {
                return reach_refusal(worker, &refused);
            }
            Plan::Message { to, text }
        }
        "worker_sidecar" => match super::converse_sidecar::parse(&args) {
            Ok(ask) => Plan::Sidecar(ask),
            Err(why) => Plan::Refuse { code: "converse_tool_bad_args", why },
        },
        "read_more" => Plan::More { part: args.get("part").and_then(Value::as_f64).unwrap_or(2.0).clamp(1.0, 500.0) as usize, tool: s("tool") },
        "read_terminal" => {
            let n = args.get("lines").and_then(Value::as_f64).unwrap_or(120.0).clamp(20.0, 400.0) as u32;
            Plan::Peek { lines: n }
        }
        "worker_board" => {
            let enc = super::converse::urlencode(worker);
            let status = s("status");
            match s("action").as_str() {
                "list" => Plan::Board { method: "GET".into(), path: format!("/api/board?session={enc}"), body: None, card: None },
                // One shared task record (docs/design/task-handoff.md): a worker
                // with no board gets one, explicitly, rather than a private ledger.
                "enable" => {
                    let reason = s("reason");
                    let reason = if reason.chars().count() < 10 { "the owner asked by voice in Converse".to_string() } else { reason };
                    Plan::Board { method: "PATCH".into(), path: format!("/api/sessions/{enc}/config"),
                                  body: Some(json!({"board_enabled": true, "reason": reason})), card: None }
                }
                "add" => {
                    let title = s("title");
                    if title.is_empty() {
                        return Plan::Refuse { code: "converse_tool_bad_args", why: "worker_board add needs a title".into() };
                    }
                    let st = if status.is_empty() { "todo".to_string() } else { status };
                    Plan::Board { method: "POST".into(), path: "/api/board".into(), body: Some(json!({"title": title, "session": worker, "status": st})), card: None }
                }
                a @ ("note" | "move") => {
                    let id = s("id");
                    let ok_id = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                    if !ok_id {
                        return Plan::Refuse { code: "converse_tool_bad_args", why: format!("worker_board {a} needs the card id") };
                    }
                    let body = if a == "note" {
                        let t = s("text");
                        if t.is_empty() {
                            return Plan::Refuse { code: "converse_tool_bad_args", why: "worker_board note needs the text".into() };
                        }
                        json!({"desc_append": t})
                    } else {
                        if status.is_empty() {
                            return Plan::Refuse { code: "converse_tool_bad_args", why: "worker_board move needs a status".into() };
                        }
                        json!({"status": status})
                    };
                    Plan::Board { method: "PATCH".into(), path: format!("/api/board/{id}"), body: Some(body), card: Some(id) }
                }
                other => Plan::Refuse { code: "converse_tool_bad_args", why: format!("worker_board has no action {other:?}: list, add, note, move or enable") },
            }
        }
        _ => {
            let Some(tool) = name.strip_prefix("amux_") else {
                return Plan::Refuse { code: "converse_tool_unknown", why: format!("no tool {name}") };
            };
            let known: Vec<String> = super::discover::tool_defs().as_array().map(|a| a.iter().filter_map(|d| d["name"].as_str().map(str::to_string)).collect()).unwrap_or_default();
            if !known.iter().any(|k| k == tool) {
                return Plan::Refuse { code: "converse_tool_unknown", why: format!("no tool {name}") };
            }
            let is_worker = |n: &str| worker_named(n).as_deref() == Some(n);
            if matches!(tool, "session" | "ask") {
                // These tools name a worker by definition, so a name with no worker behind it
                // is refused rather than dropped: dropping it skipped the reach check.
                let named = other_workers_named(worker, "", &args, &|_: &str| true);
                if let Some(n) = named.iter().find(|n| !is_worker(n)) {
                    let hint = worker_named(n).map(|c| format!("; the worker is {c}")).unwrap_or_default();
                    return Plan::Refuse { code: "converse_tool_bad_args", why: format!("no worker named {n}{hint}") };
                }
                let refused = unreachable(&named, reach);
                if !refused.is_empty() {
                    return reach_refusal(worker, &refused);
                }
            }
            if tool == "call" {
                // Reach errs wide: a name that matches a worker in any case is checked.
                let any_case = |n: &str| worker_named(n).is_some();
                let refused = unreachable(&other_workers_named(worker, &s("path"), args.get("body").unwrap_or(&Value::Null), &any_case), reach);
                if !refused.is_empty() {
                    return reach_refusal(worker, &refused);
                }
                let method = s("method").to_uppercase();
                let path = s("path");
                if let Some(why) = super::discover::call_refusal(&method, &path) {
                    return Plan::Refuse { code: "mcp_call_refused", why: why.to_string() };
                }
                let body = args.get("body").cloned().unwrap_or(Value::Null);
                if let Some((boundary, reason)) = boundary_refusal(registry, worker, &method, &path, &body) {
                    return Plan::Refuse { code: "boundary_refused", why: format!("boundary {boundary}: {reason}") };
                }
                if let Some(why) = owner_only_refusal(&method, &path) {
                    return Plan::Refuse { code: "owner_only_refused", why: format!("{why}; the owner does this in the dashboard") };
                }
            }
            let mut args = args;
            if tool == "ask" {
                // A voice turn cannot hold the owner for minutes: amux_ask waits
                // up to 600 s for a reply, past the app's 200 s tool timeout, so
                // the call reported an error while the ask still ran. Wait a voice
                // turn; a later reply arrives as a live update (tell_worker's path).
                let asked = args.get("wait_s").and_then(Value::as_f64).filter(|w| w.is_finite()).unwrap_or(VOICE_ASK_WAIT_S);
                if let Value::Object(m) = &mut args { m.insert("wait_s".into(), json!(asked.min(VOICE_ASK_WAIT_S))); }
            }
            Plan::Mcp { tool: tool.to_string(), args }
        }
    }
}

/// The longest amux_ask waits inside a voice call, in seconds.
pub(crate) const VOICE_ASK_WAIT_S: f64 = 20.0;

/// The hop identity of a call made AS the worker: its session header, a run
/// token when the lane is covered by worker identity, and the Converse via.
/// Never the owner's bearer or cookie.
pub(crate) fn worker_ident(worker: &str, token: Option<&str>) -> Vec<(String, String)> {
    let mut id = vec![("x-amux-session".to_string(), worker.to_string())];
    if let Some(t) = token {
        id.push((super::worker_identity::TOKEN_HEADER.to_string(), t.to_string()));
    }
    id.extend(super::mcp_lineage::converse_hop_headers(worker));
    id
}

/// The hop identity of a call that relays the OWNER's words: the caller's own
/// credential (an owner proven by `?_token=` gets the bearer it presented),
/// plus the Converse via.
fn caller_ident(state: &AppState, headers: &HeaderMap, uri: &Uri, worker: &str) -> Vec<(String, String)> {
    let mut id: Vec<(String, String)> = ["authorization", "cookie"]
        .iter()
        .filter_map(|h| headers.get(*h).and_then(|v| v.to_str().ok()).map(|v| (h.to_string(), v.to_string())))
        .collect();
    if !id.iter().any(|(k, _)| k == "authorization") && super::auth::has_owner_token(state, headers, uri) {
        if let Some(t) = state.auth_token.as_deref() {
            id.push(("authorization".into(), format!("Bearer {t}")));
        }
    }
    id.extend(super::mcp_lineage::converse_hop_headers(worker));
    id
}

/// Refuse a lane (a worker's own `X-Amux-Session`) driving a Converse route:
/// a worker must not borrow another worker's identity through it. A person
/// (the owner, or a verified member) passes.
pub(crate) fn lane_caller_refusal(headers: &HeaderMap, worker: &str, route: &'static str) -> Option<Response> {
    let caller = super::session_verbs::hdr_worker(headers);
    if caller.is_empty() || super::org::local_member_actor(headers).is_some() {
        if matches!(super::human_proof::check(headers, "converse"), super::human_proof::Verdict::Refused) {
            tracing::warn!(worker, route, measured = true, n_considered = 1, verdict = "converse_anonymous_refused",
                "[converse] an unproven caller was refused a Converse route");
            return Some((StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "anonymous_refused",
                "error": "Converse acts for the owner; this request proved no owner credential"}))).into_response());
        }
        return None;
    }
    tracing::warn!(worker, caller = %caller, route, measured = true, n_considered = 1, verdict = "converse_lane_refused",
        "[converse] a worker tried to drive a Converse route; refused");
    Some((StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "converse_lane_refused",
        "error": format!("Converse is the owner's voice; {caller} cannot drive {worker}'s Converse tab")}))).into_response())
}

// ---- results ----------------------------------------------------------------

/// The text the model hears: the result as compact JSON (or its text),
/// truncated with a note when it was longer.
pub(crate) fn voice_output(result: &Value) -> (String, bool, usize) {
    voice_output_capped(result, voice_cap(result))
}

/// [`voice_output`] with a cap of its own: `worker_status` is the voice's
/// whole picture of the worker and is already bounded where it is built.
pub(crate) fn voice_output_capped(result: &Value, cap: usize) -> (String, bool, usize) {
    voice_part(result, cap, 1)
}

/// Part `part` (from 1) of a result, `cap` characters each. A terminal is cut
/// from its newest end: kept from the start, a read answered "what is on screen"
/// with the oldest lines and dropped the ones being asked about (2026-12-18).
fn voice_part(result: &Value, cap: usize, part: usize) -> (String, bool, usize) {
    let (cap, part) = (cap.max(1), part.max(1));
    let terminal = result["terminal"].as_str();
    let full = match (terminal, result) {
        (Some(t), _) => t.to_string(),
        (None, Value::String(s)) => s.clone(),
        (None, v) => serde_json::to_string(v).unwrap_or_default(),
    };
    let head = match result["sidecar"].as_str().filter(|_| terminal.is_some()) {
        Some(name) => format!("[sidecar {name}, {}]\n", if result["running"] == true { "running" } else { "stopped; this is its last screen" }),
        None => String::new(),
    };
    let n = full.chars().count();
    if terminal.is_some() && n == 0 {
        return (format!("{head}(the screen is empty)"), false, 0);
    }
    if n <= cap && part == 1 {
        return (format!("{head}{full}"), false, n);
    }
    let parts = n.div_ceil(cap).max(1);
    if part > parts {
        return (format!("(there are only {parts} parts; nothing more to read)"), false, n);
    }
    let (from, to) = if terminal.is_some() {
        let to = n - (part - 1) * cap;
        (to.saturating_sub(cap), to)
    } else {
        ((part - 1) * cap, (part * cap).min(n))
    };
    let text: String = full.chars().skip(from).take(to - from).collect();
    let which = if terminal.is_some() { "older lines" } else { "the rest" };
    let note = if part < parts {
        format!("(truncated for voice: part {part} of {parts}; read_more part {} has {which}. {n} characters in full, kept in the conversation log)", part + 1)
    } else {
        format!("(part {part} of {parts}, the last)")
    };
    (if terminal.is_some() { format!("{head}{note}\n{text}") } else { format!("{text} ... {note}") }, part < parts, n)
}

fn voice_cap(result: &Value) -> usize {
    if result["terminal"].is_string() { VOICE_TERMINAL_CHARS } else { VOICE_OUTPUT_CHARS }
}

/// The earlier result `read_more` continues: the latest call of this conversation
/// (of `tool`, when named), never another `read_more`.
/// Whether a member's call wrote this tool-log entry. Entries from before the
/// field existed were the owner's.
fn logged_by_member(e: &Value) -> bool {
    e["member"].as_bool().unwrap_or(false)
}

fn earlier_result(log: &[Value], tool: &str) -> Option<Value> {
    let e = log.iter().rev().find(|e| e["name"] != "read_more" && (tool.is_empty() || e["name"] == tool))?;
    // Kept past the log's size limit, a result is its text.
    Some(if e["result"]["truncated_at_bytes"].is_number() { e["result"]["text"].clone() } else { e["result"].clone() })
}

fn log_path(dir: &Path, conversation_id: &str) -> std::path::PathBuf {
    dir.join(format!("{conversation_id}.tools"))
}

pub(crate) fn append_tool_log(dir: &Path, conversation_id: &str, entry: &Value) {
    use std::io::Write;
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut line = serde_json::to_string(entry).unwrap_or_default();
    line.push('\n');
    let wrote = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(dir, conversation_id))
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = wrote {
        tracing::warn!(conversation_id, error = %e, verdict = "converse_tool_log_failed",
            "[converse] a tool result could not be kept in the conversation log");
    }
}

/// Every tool call kept for a conversation, oldest first.
pub(crate) fn read_tool_log(dir: &Path, conversation_id: &str) -> Vec<Value> {
    std::fs::read_to_string(log_path(dir, conversation_id))
        .map(|s| s.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
        .unwrap_or_default()
}

// ---- execution --------------------------------------------------------------

/// `ask_worker` server-side: send to the chat companion as the owner, then
/// wait for the assistant message of that turn.
async fn ask_companion(state: &AppState, ident: &[(String, String)], key: &str, request: &str, conversation: Option<&str>) -> (bool, u16, Value) {
    let text = format!("{request}\n\n(Asked by voice from the Converse tab. Answer in a few plain sentences.)");
    ask_lane(state, ident, key, &text, conversation, ASK_WAIT).await
}

/// Send `text` to a companion lane and wait for the reply to that message.
pub(crate) async fn ask_lane(state: &AppState, ident: &[(String, String)], key: &str, text: &str, conversation: Option<&str>, wait: Duration) -> (bool, u16, Value) {
    let key = key.to_string();
    let msg_id = format!("cv-{}", ulid::Ulid::new().to_string().to_ascii_lowercase());
    let (code, body) = super::discover::local(ident, "POST", &format!("/api/sessions/{key}/send"), Some(json!({"text": text, "msg_id": msg_id, "conversation_id": conversation}))).await;
    if !(200..300).contains(&code) {
        return (false, code, json!({"error": "the chat companion did not take the question", "status": code, "body": body}));
    }
    let deadline = Instant::now() + wait;
    let mut turn: Option<String> = None;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(800)).await;
        let msgs = super::chat_worker::read_messages(state, &key, 40, None);
        if turn.is_none() {
            turn = msgs.iter().find(|m| m["role"] == "user" && m["msg_id"] == json!(msg_id)).and_then(|m| m["turn_id"].as_str().map(str::to_string));
        }
        if let Some(t) = turn.as_deref() {
            if let Some(m) = msgs.iter().find(|m| m["role"] == "assistant" && m["turn_id"] == json!(t)) {
                let err = m["error"].as_str().unwrap_or("");
                return if err.is_empty() {
                    (true, code, json!({"reply": m["text"]}))
                } else {
                    (false, code, json!({"error": err, "reply": m["text"]}))
                };
            }
        }
    }
    (false, code, json!({"error": format!("no answer within {} seconds; the chat is still working and its answer will be in the Chat tab", wait.as_secs()), "msg_id": msg_id}))
}

/// Who a Converse call acts for, captured once when the call starts: the
/// caller's own credential for the tools that relay the owner's words, and
/// whether the caller is a member rather than the owner. The server's
/// sideband (converse_sideband.rs) holds one for the length of a call.
#[derive(Clone)]
pub(crate) struct Caller {
    pub(crate) ident: Vec<(String, String)>,
    pub(crate) member: bool,
}

impl Caller {
    pub(crate) fn of(state: &AppState, headers: &HeaderMap, uri: &Uri, worker: &str) -> Caller {
        Caller { ident: caller_ident(state, headers, uri, worker), member: super::org::local_member_actor(headers).is_some() }
    }
}

pub(crate) async fn tool_route(
    State(state): State<AppState>,
    AxPath(worker): AxPath<String>,
    headers: HeaderMap,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    if !super::converse::valid_worker(&worker) || worker.contains('@') {
        return super::converse::err(StatusCode::BAD_REQUEST, "invalid worker name");
    }
    if let Some(refused) = lane_caller_refusal(&headers, &worker, "tool") {
        return refused;
    }
    if !super::session_verbs::env_path(&worker).exists() {
        return super::converse::err(StatusCode::NOT_FOUND, format!("worker '{worker}' not found"));
    }
    let name = body["name"].as_str().unwrap_or("").trim().to_string();
    let call_id: String = body["call_id"].as_str().unwrap_or("").chars().take(80).collect();
    let conversation_id = body["conversation_id"].as_str().filter(|c| super::converse::valid_id(c)).map(str::to_string);
    let raw_args = body.get("arguments").cloned().unwrap_or(Value::Null);
    let caller = Caller::of(&state, &headers, &uri, &worker);
    let mut out = run_once(&state, &caller, &worker, conversation_id.as_deref(), &name, &call_id, &raw_args).await;
    // Who gives OpenAI the result: the server while it is attached to the call
    // (converse_sideband.rs), else the page that asked.
    let by_server = match conversation_id.as_deref() {
        Some(id) => super::converse_log::is_attached(id).await,
        None => false,
    };
    out["answered_by_server"] = json!(by_server);
    Json(out).into_response()
}

type Running = futures::future::Shared<futures::future::BoxFuture<'static, Value>>;

/// Run a call ONCE, whoever asks: the page and the server both see every
/// function call of an attached session, a page asks again when a deploy
/// restarts the server, and a message must not be sent twice. A second caller
/// waits for the first one's result. A result from before a restart is read
/// from the conversation's tool log. The run is its own task, so a caller that
/// goes away does not cancel it.
pub(crate) async fn run_once(state: &AppState, caller: &Caller, worker: &str, conversation_id: Option<&str>, name: &str,
    call_id: &str, raw_args: &Value) -> Value {
    use futures::FutureExt;
    static RUNNING: std::sync::Mutex<std::collections::VecDeque<(String, Running)>> = std::sync::Mutex::new(std::collections::VecDeque::new());
    let Some(cid) = conversation_id.filter(|_| !call_id.is_empty()) else {
        return run_tool(state, caller, worker, conversation_id, name, call_id, raw_args).await;
    };
    let key = format!("{worker}/{cid}/{call_id}/{}", if caller.member { "member" } else { "owner" });
    let dir = super::converse::store_root(&crate::config::amux_home()).join(worker);
    let fut = {
        let mut q = RUNNING.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, f)) = q.iter().find(|(k, _)| *k == key) {
            f.clone()
        } else {
            let (st, ca, w, c, n, id, a) = (state.clone(), caller.clone(), worker.to_string(), cid.to_string(), name.to_string(), call_id.to_string(), raw_args.clone());
            let task = tokio::spawn(async move {
                // A replay serves only an entry this class of caller wrote, for
                // the same tool: conversation ids are not bound to a caller, so
                // a member naming the owner's call got the owner's result back.
                if let Some(e) = read_tool_log(&dir, &c).into_iter().rev()
                    .find(|e| e["call_id"] == id.as_str() && e["name"] == n.as_str() && logged_by_member(e) == ca.member) {
                    let (output, truncated, full_chars) = voice_output(&e["result"]);
                    return json!({"ok": e["ok"], "refused": e["refused"], "code": e["code"], "status": e["status"], "tool": n, "call_id": id,
                        "output": output, "truncated": truncated, "full_chars": full_chars, "ms": e["ms"], "repeated": true});
                }
                run_tool(&st, &ca, &w, Some(&c), &n, &id, &a).await
            });
            let f: Running = async move {
                task.await.unwrap_or_else(|e| json!({"ok": false, "refused": false, "code": "converse_tool_crashed",
                    "output": json!({"error": format!("the tool stopped: {e}")}).to_string()}))
            }.boxed().shared();
            q.push_back((key, f.clone()));
            if q.len() > 256 {
                q.pop_front();
            }
            f
        }
    };
    fut.await
}

/// One tool call, as `worker`, for `caller`: the page's route and the server's
/// sideband both come here, so a call runs the same way from either.
pub(crate) async fn run_tool(state: &AppState, caller: &Caller, worker: &str, conversation_id: Option<&str>, name: &str,
    call_id: &str, raw_args: &Value) -> Value {
    let (state, worker, name, raw_args) = (state.clone(), worker.to_string(), name.to_string(), raw_args.clone());
    let conversation_id = conversation_id.map(str::to_string);
    let member = caller.member;
    let started = Instant::now();
    let (registry, _, _) = super::boundaries::load();

    let plan = plan(&registry, &worker, &name, &raw_args);
    let is_status = matches!(plan, Plan::Status);
    let mut more: Option<(String, bool, usize)> = None;
    let (ok, refused, code, status, result): (bool, bool, String, u16, Value) = match plan {
        Plan::Refuse { code, why } => (false, true, code.to_string(), 0, json!({"error": why, "code": code})),
        Plan::Mcp { .. } if member => (false, true, "converse_tool_member_refused".into(), 0,
            json!({"error": "acting as the worker is the owner's; a member can ask or tell the worker", "code": "converse_tool_member_refused"})),
        Plan::Mcp { tool, args } => {
            let token = super::worker_identity::mint_run(&crate::config::amux_home(), &worker);
            let ident = worker_ident(&worker, token.as_ref().map(|t| t.value.as_str()));
            let r = super::discover::call_tool_as(&ident, &tool, &args).await;
            drop(token);
            let is_err = r["isError"].as_bool().unwrap_or(false);
            let out = r["structuredContent"].clone();
            let status = out["status"].as_u64().unwrap_or(if is_err { 0 } else { 200 }) as u16;
            let code = out["body"]["code"].as_str().or_else(|| out["code"].as_str()).unwrap_or("").to_string();
            (!is_err, false, code, status, out)
        }
        Plan::Status if member => (false, true, "converse_tool_member_refused".into(), 0,
            json!({"error": "a worker's status is the owner's; a member can ask or tell the worker", "code": "converse_tool_member_refused"})),
        Plan::Status => {
            let (st, w) = (state.clone(), worker.clone());
            let facts = tokio::task::spawn_blocking(move || super::converse::live_facts(&st, &w)).await.unwrap_or_default();
            let map: serde_json::Map<String, Value> = facts.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
            (!facts.is_empty(), false, String::new(), 200, json!({"as_of": "now", "state": super::converse::render_facts(&facts), "facts": map}))
        }
        Plan::Ask { request, chat } => {
            let ident = caller.ident.clone();
            let heard = conversation_id.as_deref().map(|c| super::converse::recent_turns_text(&worker, c, ASK_CONTEXT_CHARS)).unwrap_or_default();
            // The sidecar by default; the Chat tab only when the owner asked for it.
            let key = if chat { super::chat_worker::companion_key(&worker) } else { super::chat_worker::converse_key(&worker) };
            let (ok, status, r) = ask_companion(&state, &ident, &key, &with_conversation(&request, &heard), conversation_id.as_deref()).await;
            (ok, false, String::new(), status, r)
        }
        Plan::Peek { lines } => {
            let ident = caller.ident.clone();
            let enc = super::converse::urlencode(&worker);
            let (status, r) = super::discover::local(&ident, "GET", &format!("/api/sessions/{enc}/peek?lines={lines}"), None).await;
            let ok = (200..300).contains(&status);
            let text = r["history"].as_str().filter(|h| !h.trim().is_empty()).or_else(|| r["output"].as_str()).unwrap_or("").to_string();
            let tail = super::converse_sidecar::tail(&text, lines as usize);
            (ok, false, r["code"].as_str().unwrap_or("").to_string(), status,
             if ok { json!({"terminal": tail, "lines": lines}) } else { json!({"status": status, "body": r}) })
        }
        Plan::Sidecar(_) if member => (false, true, "converse_tool_member_refused".into(), 0,
            json!({"error": "sidecars are the owner's; a member can ask or tell the worker", "code": "converse_tool_member_refused"})),
        Plan::Sidecar(ask) => {
            let ident = caller.ident.clone();
            let (ok, code, status, r) = super::converse_sidecar::run(&state, &ident, &worker, &ask, conversation_id.as_deref()).await;
            (ok, false, code, status, r)
        }
        Plan::More { part, tool } => {
            let log = conversation_id.as_deref()
                .map(|c| read_tool_log(&super::converse::store_root(&crate::config::amux_home()).join(&worker), c)).unwrap_or_default();
            // A member reads more only of results a member's call stored.
            let log: Vec<Value> = log.into_iter().filter(|e| logged_by_member(e) == member).collect();
            match earlier_result(&log, &tool) {
                Some(r) => {
                    more = Some(voice_part(&r, voice_cap(&r), part));
                    (true, false, String::new(), 200, json!({"part": part, "tool": tool}))
                }
                None => (false, false, "converse_nothing_to_continue".into(), 0,
                    json!({"error": "no earlier result in this conversation to read more of", "code": "converse_nothing_to_continue"})),
            }
        }
        Plan::Board { .. } if member => (false, true, "converse_tool_member_refused".into(), 0,
            json!({"error": "acting as the worker is the owner's; a member can ask or tell the worker", "code": "converse_tool_member_refused"})),
        Plan::Board { method, path, body, card } => {
            let token = super::worker_identity::mint_run(&crate::config::amux_home(), &worker);
            let ident = worker_ident(&worker, token.as_ref().map(|t| t.value.as_str()));
            // A note or a move touches only this worker's own card.
            let owner_of = match card.as_deref() {
                Some(id) => {
                    let (st, c) = super::discover::local(&ident, "GET", &format!("/api/board/{id}"), None).await;
                    Some((st, c["session"].as_str().unwrap_or("").to_string()))
                }
                None => None,
            };
            let out = match owner_of {
                Some((st, _)) if !(200..300).contains(&st) => (false, false, "card_not_found".to_string(), st,
                    json!({"error": format!("no card {}", card.clone().unwrap_or_default()), "status": st})),
                Some((_, owner)) if owner != worker => (false, true, "converse_scope_refused".to_string(), 0,
                    json!({"error": format!("card {} is {owner}'s; this conversation acts only on {worker}'s board", card.clone().unwrap_or_default()),
                           "code": "converse_scope_refused"})),
                _ => {
                    let (status, r) = super::discover::local(&ident, &method, &path, body).await;
                    let ok = (200..300).contains(&status);
                    let r = if method == "GET" && ok {
                        // The model hears a short list, not the full rows.
                        let cards: Vec<Value> = r.as_array().map(|a| a.iter().filter(|c| !c["archived"].as_bool().unwrap_or(false))
                            .map(|c| json!({"id": c["id"], "title": c["title"], "status": c["status"]})).collect()).unwrap_or_default();
                        json!({"cards": cards})
                    } else { r };
                    (ok, false, r["code"].as_str().unwrap_or("").to_string(), status, r)
                }
            };
            drop(token);
            out
        }
        Plan::Files { .. } | Plan::Message { .. } if member => (false, true, "converse_tool_member_refused".into(), 0,
            json!({"error": "acting as the worker is the owner's; a member can ask or tell the worker", "code": "converse_tool_member_refused"})),
        Plan::Files { path } => {
            let token = super::worker_identity::mint_run(&crate::config::amux_home(), &worker);
            let ident = worker_ident(&worker, token.as_ref().map(|t| t.value.as_str()));
            let (status, r) = super::discover::local(&ident, "GET", &path, None).await;
            drop(token);
            let ok = (200..300).contains(&status);
            (ok, false, r["code"].as_str().unwrap_or("").to_string(), status, r)
        }
        Plan::Message { to, text } => {
            let token = super::worker_identity::mint_run(&crate::config::amux_home(), &worker);
            let ident = worker_ident(&worker, token.as_ref().map(|t| t.value.as_str()));
            let (status, r) = super::discover::local(&ident, "POST", &format!("/api/sessions/{}/send", super::converse::urlencode(&to)),
                Some(json!({"text": text}))).await;
            drop(token);
            let ok = (200..300).contains(&status);
            (ok, false, r["code"].as_str().unwrap_or("").to_string(), status,
             json!({"sent": ok, "to": to, "status": status, "body": r, "reply_goes_to": worker}))
        }
        Plan::Tell { text, via } => {
            let ident = caller.ident.clone();
            let route = format!("/api/sessions/{worker}/{via}");
            let (status, r) = super::discover::local(&ident, "POST", &route, Some(json!({"text": text}))).await;
            let ok = (200..300).contains(&status);
            let code = r["code"].as_str().unwrap_or("").to_string();
            tracing::info!(worker = %worker, via, status, ok, measured = true, n_considered = 1, verdict = "converse_tell_delivered",
                "[converse] a message to the worker went by the route its via names");
            (ok, false, code, status, json!({"status": status, "sent": ok, "via": via, "route": route, "body": r}))
        }
    };
    let ms = started.elapsed().as_millis() as u64;
    tracing::info!(worker = %worker, tool = %name, ok, refused, code = %code, status, ms, call_id = %call_id,
        measured = true, n_considered = 1, verdict = "converse_tool_call",
        "[converse] a voice tool call ran as the worker (via converse:{worker})");
    // The model hears the status block alone (the keyed facts repeat it).
    let (output, truncated, full_chars) = if let Some(m) = more {
        m
    } else if is_status {
        voice_output_capped(&result["state"], super::converse::CONTEXT_MAX_CHARS + 50)
    } else {
        voice_output(&result)
    };
    if let Some(cid) = conversation_id.as_deref() {
        let mut kept = result.clone();
        if serde_json::to_string(&kept).map(|s| s.len()).unwrap_or(0) > LOG_RESULT_MAX_BYTES {
            let s = serde_json::to_string(&kept).unwrap_or_default();
            kept = json!({"truncated_at_bytes": LOG_RESULT_MAX_BYTES, "text": s.chars().take(LOG_RESULT_MAX_BYTES).collect::<String>()});
        }
        let dir = super::converse::store_root(&crate::config::amux_home()).join(&worker);
        append_tool_log(&dir, cid, &json!({
            "t": super::converse::now_ms(), "call_id": call_id, "name": name, "arguments": parse_args(&raw_args),
            "ok": ok, "refused": refused, "code": code, "status": status, "ms": ms, "result": kept,
            "member": member,
        }));
    }
    json!({
        "ok": ok, "refused": refused, "code": code, "status": status, "tool": name, "call_id": call_id,
        "output": output, "truncated": truncated, "full_chars": full_chars, "ms": ms,
        "as": if matches!(name.as_str(), "ask_worker" | "ask_chat" | "tell_worker" | "read_terminal" | "worker_status" | "worker_sidecar" | "read_more") { "owner".to_string() } else { worker.clone() },
        "via": format!("{}{worker}", super::mcp_lineage::CONVERSE_PREFIX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Vec<toml::Table> {
        super::super::boundaries::layer(super::super::boundaries::DEFAULT_REGISTRY).expect("the committed boundaries.toml parses")
    }

    #[test]
    fn the_tool_list_is_the_mcp_servers_compacted_plus_the_two_worker_tools() {
        let tools = voice_tools();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        let mcp: Vec<String> = super::super::discover::tool_defs().as_array().unwrap().iter().map(|d| format!("amux_{}", d["name"].as_str().unwrap())).collect();
        assert_eq!(&names[..8], ["worker_status", "tell_worker", "worker_files", "message_worker", "read_terminal", "worker_board", "worker_sidecar", "read_more"]);
        assert_eq!(names[8..].iter().map(|s| s.to_string()).collect::<Vec<_>>(), mcp, "every MCP tool reaches voice");
        for t in &tools {
            assert!(t["description"].as_str().unwrap().chars().count() <= 240, "{t}");
        }
    }

    /// Owner, 2026-12-15: the voice model reads each tool's effect, and the
    /// manifest says how every tool travels and as whom.
    #[test]
    fn every_amux_tool_states_its_effect_and_every_voice_tool_is_in_the_manifest() {
        let tools = voice_tools();
        let desc = |n: &str| tools.iter().find(|t| t["name"] == n).and_then(|t| t["description"].as_str()).unwrap().to_string();
        assert!(desc("amux_session").starts_with("Read only."), "{}", desc("amux_session"));
        assert!(desc("amux_discover").starts_with("Read only."));
        assert!(desc("amux_call").starts_with("May write or delete"), "{}", desc("amux_call"));
        assert!(desc("amux_ask").starts_with("Writes; confirm first."), "{}", desc("amux_ask"));
        let manifest = tool_manifest();
        assert_eq!(manifest.len(), tools.len(), "one manifest row per voice tool");
        for row in &manifest {
            assert_ne!(row["effect"], "unknown", "{row}");
            assert_ne!(row["runs_as"], "unknown", "{row}");
        }
        let row = |n: &str| manifest.iter().find(|r| r["name"] == n).unwrap().clone();
        assert_eq!(row("amux_call")["runs_as"], "worker");
        assert!(row("amux_call")["target"].as_str().unwrap().contains("/api/mcp-server"));
        assert_eq!(row("amux_session")["effect"], "read_only");
        assert_eq!(row("tell_worker")["runs_as"], "owner");
        assert_eq!(row("tell_worker")["effect"], "changes_state");
    }

    #[test]
    fn a_call_runs_as_the_worker_and_never_carries_the_owner_credential() {
        let id = worker_ident("w1", Some("tok"));
        let get = |k: &str| id.iter().find(|(h, _)| h == k).map(|(_, v)| v.as_str());
        assert_eq!(get("x-amux-session"), Some("w1"));
        assert_eq!(get(super::super::worker_identity::TOKEN_HEADER), Some("tok"));
        assert_eq!(get(super::super::mcp_lineage::VIA_HEADER), Some("converse:w1"), "lineage rides every hop");
        assert!(get(super::super::mcp_lineage::PROOF_HEADER).is_some());
        assert_eq!(get("authorization"), None, "the owner bearer never rides a worker call");
        assert_eq!(get("cookie"), None);
        assert_eq!(get("x-amux-client"), Some("amux-converse; worker=w1"));
        let p = plan(&registry(), "w1", "amux_call", &json!(r#"{"method":"get","path":"/api/board?session=w1"}"#));
        assert_eq!(p, Plan::Mcp { tool: "call".into(), args: json!({"method": "get", "path": "/api/board?session=w1"}) });
    }

    #[tokio::test]
    async fn the_via_is_verified_and_recorded_as_converse_lineage() {
        use axum::http::HeaderValue;
        let mut h = HeaderMap::new();
        for (k, v) in super::super::mcp_lineage::converse_hop_headers("amux") {
            h.insert(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(&v).unwrap());
        }
        let via = super::super::mcp_lineage::verified(&mut h).expect("the server's own proof verifies");
        assert_eq!(via, "converse:amux");
        let (t, o) = super::super::mcp_lineage::scoped(via.clone(), async { super::super::mcp_lineage::history_stamp("user", String::new()) }).await;
        assert_eq!((t.as_str(), o.as_str()), ("mcp", "converse:amux"), "the owner's relayed words read as Converse, not typed");
        let author = super::super::mcp_lineage::scoped(via, async { super::super::mcp_lineage::post_author_name("Owner".into()) }).await;
        assert_eq!(author, "owner via Converse (amux)");
        // A forged via (no proof) is dropped.
        let mut forged = HeaderMap::new();
        forged.insert(super::super::mcp_lineage::VIA_HEADER, HeaderValue::from_static("converse:amux"));
        assert_eq!(super::super::mcp_lineage::verified(&mut forged), None);
    }

    #[test]
    fn owner_only_actions_are_refused_before_anything_is_sent() {
        for (m, p) in [
            ("POST", "/api/crm/touches/T-1/approve"),
            ("POST", "/api/outbound/OUT-3/approve"),
            ("POST", "/api/grants/G-1/grant"),
            ("PATCH", "/api/vault/items/x"),
            ("POST", "/api/order"),
            ("POST", "/api/connectors/slack/credentials"),
        ] {
            let args = json!({"method": m, "path": p});
            match plan(&registry(), "w1", "amux_call", &args) {
                Plan::Refuse { code, .. } => assert!(code == "owner_only_refused" || code == "boundary_refused", "{m} {p}: {code}"),
                other => panic!("{m} {p} was not refused: {other:?}"),
            }
        }
        // The worker's own reads and writes go.
        assert!(matches!(plan(&registry(), "w1", "amux_call", &json!({"method": "GET", "path": "/api/board?session=w1"})), Plan::Mcp { .. }));
        assert!(matches!(plan(&registry(), "w1", "amux_call", &json!({"method": "POST", "path": "/api/board", "body": {"title": "x"}})), Plan::Mcp { .. }));
        assert!(matches!(plan(&registry(), "w1", "amux_call", &json!({"method": "POST", "path": "/api/email/approvals/A-1/edit", "body": {"body": "x"}})), Plan::Mcp { .. }),
            "editing a held message is the worker's");
        assert!(owner_only_refusal("POST", "/api/crm/touches/T-1/approve").is_some());
    }

    #[test]
    fn a_boundary_refusal_surfaces_with_its_rule() {
        // boundaries.toml `email`: a worker may not release a held email.
        let p = plan(&registry(), "w1", "amux_call", &json!({"method": "POST", "path": "/api/email/approve/abc"}));
        match p {
            Plan::Refuse { code, why } => {
                assert_eq!(code, "boundary_refused");
                assert!(why.contains("email"), "names the boundary: {why}");
            }
            other => panic!("not refused: {other:?}"),
        }
        assert!(boundary_refusal(&registry(), "w1", "GET", "/api/board", &Value::Null).is_none());
    }

    #[test]
    fn unknown_and_malformed_tools_are_refused() {
        assert!(matches!(plan(&registry(), "w", "rm_rf", &json!({})), Plan::Refuse { code: "converse_tool_unknown", .. }));
        assert!(matches!(plan(&registry(), "w", "amux_nope", &json!({})), Plan::Refuse { code: "converse_tool_unknown", .. }));
        assert!(matches!(plan(&registry(), "w", "ask_worker", &json!("not json")), Plan::Refuse { code: "converse_tool_bad_args", .. }));
        assert!(matches!(plan(&registry(), "w", "amux_call", &json!({"method": "GET", "path": "/api/mcp-server"})), Plan::Refuse { code: "mcp_call_refused", .. }));
        assert!(matches!(plan(&registry(), "w", "amux_call", &json!({"method": "GET", "path": "/api/../oauth/token"})), Plan::Refuse { code: "mcp_call_refused", .. }));
        assert_eq!(plan(&registry(), "w", "tell_worker", &json!({"text": "run the tests"})), Plan::Tell { text: "run the tests".into(), via: "send" });
        assert_eq!(plan(&registry(), "w", "tell_worker", &json!({"text": "after this, rebase", "via": "steer"})),
            Plan::Tell { text: "after this, rebase".into(), via: "steer" }, "a steer is planned as a steer, not a terminal send");
        assert!(matches!(plan(&registry(), "w", "tell_worker", &json!({"text": "x", "via": "terminal"})), Plan::Refuse { .. }));
        assert_eq!(plan(&registry(), "w", "ask_worker", &json!(r#"{"request":"status?"}"#)), Plan::Ask { request: "status?".into(), chat: false });
    }

    #[test]
    fn a_lane_cannot_drive_a_converse_route() {
        let mut h = HeaderMap::new();
        h.insert("x-amux-session", "peer".parse().unwrap());
        let r = lane_caller_refusal(&h, "w1", "tool").expect("a lane is refused");
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert!(lane_caller_refusal(&HeaderMap::new(), "w1", "tool").is_none(), "the owner's dashboard passes");
    }

    #[test]
    fn voice_output_is_truncated_and_the_full_result_is_logged() {
        let big = json!({"rows": "x".repeat(VOICE_OUTPUT_CHARS * 3)});
        let (out, truncated, n) = voice_output(&big);
        assert!(truncated);
        assert!(n > VOICE_OUTPUT_CHARS * 3);
        assert!(out.chars().count() < VOICE_OUTPUT_CHARS + 200);
        assert!(out.contains("kept in the conversation log"));
        let dir = tempfile::tempdir().unwrap();
        append_tool_log(dir.path(), "cv-abcdef", &json!({"name": "amux_call", "result": big}));
        append_tool_log(dir.path(), "cv-abcdef", &json!({"name": "ask_worker", "result": {"reply": "ok"}}));
        let log = read_tool_log(dir.path(), "cv-abcdef");
        assert_eq!(log.len(), 2);
        assert_eq!(log[0]["result"], big, "the full result is kept");
        // The tool log is one of the conversation's files: deleted with it.
        assert_eq!(super::super::converse::audio_files_for_test(dir.path(), "cv-abcdef").len(), 1);
        // ...and an audio upload, which replaces the previous audio, keeps it.
        std::fs::write(dir.path().join("cv-abcdef.webm"), b"x").unwrap();
        let replaced = super::super::converse::previous_audio_for_test(dir.path(), "cv-abcdef");
        assert_eq!(replaced.len(), 1, "{replaced:?}");
        assert!(replaced[0].ends_with("cv-abcdef.webm"));
    }

    #[test]
    fn descriptions_are_compacted_to_two_sentences() {
        assert_eq!(compact("One. Two. Three."), "One. Two.");
        assert!(compact(&"word ".repeat(200)).chars().count() <= DESC_MAX_CHARS);
    }

    /// Owner, 12-11: "Converse may act only on the worker it was opened from,
    /// never another worker". Every way a call can name a worker is checked.
    #[test]
    fn a_call_that_names_another_worker_is_refused() {
        let workers = |n: &str| matches!(n, "w1" | "w2" | "w3");
        let none: Vec<String> = Vec::new();
        assert_eq!(other_workers_named("w1", "/api/sessions/w2/send", &json!({"text": "hi"}), &workers), vec!["w2"]);
        assert_eq!(other_workers_named("w1", "/api/sessions/w2%40chat/peek", &Value::Null, &workers), vec!["w2"]);
        assert_eq!(other_workers_named("w1", "/api/board?session=w3", &Value::Null, &workers), vec!["w3"]);
        assert_eq!(other_workers_named("w1", "/api/board", &json!({"title": "x", "session": "w2"}), &workers), vec!["w2"]);
        assert_eq!(other_workers_named("w1", "/api/messages", &json!({"to": ["w2", "w3"]}), &workers), vec!["w2", "w3"]);
        assert_eq!(other_workers_named("w1", "/api/sessions/w1/send", &Value::Null, &workers), none, "its own name is fine");
        assert_eq!(other_workers_named("w1", "/api/sessions/w1%40chat/send", &Value::Null, &workers), none, "so is its chat companion");
        assert_eq!(other_workers_named("w1", "/api/email/send", &json!({"to": "x@example.com"}), &workers), none, "a non-worker `to` is not a worker");
        assert_eq!(other_workers_named("w1", "/api/sessions", &Value::Null, &workers), none, "the list names nobody");
    }

    /// Owner, 2026-12-11 4:05pm (MSG-141697): Converse carries the worker's
    /// reach, decided by the send path's check. A worker it may message is
    /// reachable; one it may not is refused with that check's reason.
    #[test]
    fn converse_reaches_the_workers_the_worker_may_message() {
        let d = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(d.path());
        std::fs::create_dir_all(super::super::session_verbs::sessions_dir()).unwrap();
        for w in ["w1", "peer-in-group", "outsider"] {
            std::fs::write(super::super::session_verbs::env_path(w), "CC_DIR=/tmp\n").unwrap();
        }
        let reach = |o: &str| (o == "outsider").then(|| "worker group boundary refused: w1 -> outsider".to_string());
        let p = plan_with(&registry(), "w1", "amux_ask", &json!({"worker": "peer-in-group", "text": "hi"}), &reach);
        assert!(matches!(p, Plan::Mcp { .. }), "a worker in reach: {p:?}");
        let p = plan_with(&registry(), "w1", "amux_ask", &json!({"worker": "outsider", "text": "hi"}), &reach);
        match p {
            Plan::Refuse { code, why } => {
                assert_eq!(code, "converse_reach_refused");
                assert!(why.contains("worker group boundary"), "the send path's own reason: {why}");
            }
            other => panic!("an unreachable worker is refused: {other:?}"),
        }
        let p = plan_with(&registry(), "w1", "amux_call", &json!({"method": "POST", "path": "/api/sessions/outsider/send", "body": {"text": "x"}}), &reach);
        assert!(matches!(p, Plan::Refuse { code: "converse_reach_refused", .. }), "{p:?}");
        let p = plan_with(&registry(), "w1", "amux_call", &json!({"method": "POST", "path": "/api/sessions/peer-in-group/send", "body": {"text": "x"}}), &reach);
        assert!(matches!(p, Plan::Mcp { .. }), "{p:?}");
        let p = plan_with(&registry(), "w1", "amux_session", &json!({"worker": "w1@chat"}), &reach);
        assert!(matches!(p, Plan::Mcp { .. }), "its own chat is itself: {p:?}");
        // message_worker: the same reach, and only to a real other worker.
        let p = plan_with(&registry(), "w1", "message_worker", &json!({"to": "peer-in-group", "text": "hi"}), &reach);
        assert_eq!(p, Plan::Message { to: "peer-in-group".into(), text: "hi".into() });
        let p = plan_with(&registry(), "w1", "message_worker", &json!({"to": "Peer-In-Group", "text": "hi"}), &reach);
        assert_eq!(p, Plan::Message { to: "peer-in-group".into(), text: "hi".into() }, "the worker the name means, whatever its case");
        let p = plan_with(&registry(), "w1", "message_worker", &json!({"to": "outsider", "text": "hi"}), &reach);
        assert!(matches!(p, Plan::Refuse { code: "converse_reach_refused", .. }), "{p:?}");
        for (to, why) in [("w1", "this worker"), ("ghost", "no worker named ghost")] {
            let p = plan_with(&registry(), "w1", "message_worker", &json!({"to": to, "text": "hi"}), &reach);
            assert!(matches!(&p, Plan::Refuse { why: w, .. } if w.contains(why)), "{p:?}");
        }
        // worker_files: inside the worker's folder unless the path says otherwise.
        let files = |a: Value| plan_with(&registry(), "w1", "worker_files", &a, &reach);
        assert_eq!(files(json!({"action": "list"})), Plan::Files { path: "/api/fs/list?path=%2Ftmp".into() });
        assert_eq!(files(json!({"action": "read", "path": "./notes/a.md"})), Plan::Files { path: "/api/fs/read?path=%2Ftmp%2Fnotes%2Fa.md&max_bytes=200000".into() });
        assert_eq!(files(json!({"action": "read", "path": "/etc/hosts"})), Plan::Files { path: "/api/fs/read?path=%2Fetc%2Fhosts&max_bytes=200000".into() });
        assert_eq!(files(json!({"action": "search", "query": "deploy plan"})), Plan::Files { path: "/api/fs/search?path=%2Ftmp&q=deploy%20plan&limit=40".into() });
        assert!(matches!(files(json!({"action": "search"})), Plan::Refuse { .. }));
        assert!(matches!(files(json!({"action": "write"})), Plan::Refuse { .. }), "read only");
        // A name with no worker behind it is refused, never passed on unchecked.
        // A voice turn waits at most VOICE_ASK_WAIT_S for amux_ask, whatever the model asked for.
        let long = plan_with(&registry(), "w1", "amux_ask", &json!({"worker": "peer-in-group", "text": "hi", "wait_s": 600}), &reach);
        assert!(matches!(&long, Plan::Mcp { args, .. } if args["wait_s"] == json!(VOICE_ASK_WAIT_S)), "{long:?}");
        let short = plan_with(&registry(), "w1", "amux_ask", &json!({"worker": "peer-in-group", "text": "hi", "wait_s": 8}), &reach);
        assert!(matches!(&short, Plan::Mcp { args, .. } if args["wait_s"] == json!(8.0)), "{short:?}");
        for tool in ["amux_ask", "amux_session"] {
            let p = plan_with(&registry(), "w1", tool, &json!({"worker": "deleted-or-misspelled", "text": "hi"}), &|_: &str| None);
            assert_eq!(p, Plan::Refuse { code: "converse_tool_bad_args", why: "no worker named deleted-or-misspelled".into() }, "{tool}");
        }
    }

    #[test]
    fn a_long_screen_is_heard_from_its_newest_line_and_read_more_walks_back() {
        let screen = (0..900).map(|i| format!("row {i}")).collect::<Vec<_>>().join("\n");
        let r = json!({"sidecar": "Review", "running": true, "terminal": screen});
        let (first, cut, n) = voice_output(&r);
        assert!(cut && n == screen.chars().count());
        assert!(first.ends_with("row 899"), "the newest line is kept: {first}");
        assert!(first.starts_with("[sidecar Review, running]") && first.contains("read_more part 2 has older lines"), "{first}");
        let (second, _, _) = voice_part(&r, voice_cap(&r), 2);
        assert!(!second.contains("row 899"));
        let body = |t: &str| t.splitn(3, '\n').nth(2).unwrap().to_string();
        assert!(screen.ends_with(&format!("{}{}", body(&second), body(&first))), "the parts meet with nothing lost");
        // Anything else is read forward, and the parts make the whole.
        let long = Value::String("abcdefghij".repeat(450));
        let parts: String = (1..=3).map(|p| voice_part(&long, VOICE_OUTPUT_CHARS, p).0.split(" ... (").next().unwrap().to_string()).collect();
        assert_eq!(json!(parts), long);
        assert!(voice_part(&long, VOICE_OUTPUT_CHARS, 4).0.contains("only 3 parts"));
        assert_eq!(voice_output(&json!({"terminal": ""})).0, "(the screen is empty)");
        let log = [json!({"name": "amux_call", "result": {"a": 1}}), json!({"name": "read_terminal", "result": r}), json!({"name": "read_more", "result": {}})];
        assert_eq!(earlier_result(&log, "").unwrap()["sidecar"], "Review");
        assert_eq!(earlier_result(&log, "amux_call").unwrap(), json!({"a": 1}));
        assert!(earlier_result(&[], "").is_none());
    }

    #[test]
    fn the_board_and_terminal_tools_plan_onto_this_workers_own_channels() {
        let p = plan(&registry(), "w1", "worker_board", &json!({"action": "list"}));
        assert_eq!(p, Plan::Board { method: "GET".into(), path: "/api/board?session=w1".into(), body: None, card: None });
        let p = plan(&registry(), "w1", "worker_board", &json!({"action": "add", "title": "Ship it"}));
        assert_eq!(p, Plan::Board { method: "POST".into(), path: "/api/board".into(),
            body: Some(json!({"title": "Ship it", "session": "w1", "status": "todo"})), card: None });
        let p = plan(&registry(), "w1", "worker_board", &json!({"action": "note", "id": "AMUX-1", "text": "n"}));
        assert_eq!(p, Plan::Board { method: "PATCH".into(), path: "/api/board/AMUX-1".into(), body: Some(json!({"desc_append": "n"})), card: Some("AMUX-1".into()) });
        assert!(matches!(plan(&registry(), "w1", "worker_board", &json!({"action": "note", "id": "../x", "text": "n"})), Plan::Refuse { .. }));
        assert!(matches!(plan(&registry(), "w1", "worker_board", &json!({"action": "move", "id": "A-1"})), Plan::Refuse { .. }));
        assert_eq!(plan(&registry(), "w1", "read_terminal", &json!({"lines": 5})), Plan::Peek { lines: 20 });
        assert_eq!(plan(&registry(), "w1", "read_terminal", &json!({})), Plan::Peek { lines: 120 });
        assert_eq!(plan(&registry(), "w1", "worker_status", &json!({})), Plan::Status);
        match plan(&registry(), "w1", "worker_board", &json!({"action": "enable"})) {
            Plan::Board { method, path, body, card } => {
                assert_eq!((method.as_str(), path.as_str(), card), ("PATCH", "/api/sessions/w1/config", None));
                assert_eq!(body.unwrap()["board_enabled"], json!(true), "its own board, records only");
            }
            p => panic!("{p:?}"),
        }
        assert_eq!(plan(&registry(), "w1", "ask_worker", &json!({"request": "why?"})), Plan::Ask { request: "why?".into(), chat: false }, "the sidecar by default");
        assert_eq!(plan(&registry(), "w1", "ask_chat", &json!({"request": "why?"})), Plan::Ask { request: "why?".into(), chat: true });
        assert_eq!(with_conversation("why did it fail?", "  "), "why did it fail?");
        let asked = with_conversation("why did it fail?", "Owner: the deploy one\nVoice: Checking.");
        assert!(asked.starts_with("why did it fail?") && asked.contains("Owner: the deploy one"), "{asked}");
    }
}

#[cfg(test)]
#[path = "converse_tools_member_indep_tests.rs"]
mod converse_tools_member_indep_tests;
