//! Sidecars: named terminals beside a worker (owner, 2026-12-15: "add a sidecar tab in the
//! workers detail page, these should just be a list of interactions (terminal) tied to a worker,
//! it should have all the same worker terminal capabilities but it does not receive anything. I
//! should be able to name individual sidecars too"; then "Real terminals").
//!
//! A sidecar is a tmux pane running the worker's CLI the way its Chat tab terminal does
//! (`chat_worker::terminal_route`): the worker's provider, flags, model and rules, its folder, its
//! environment and its vault secrets, on a conversation of its own. It is keyed
//! `<worker>@sc-<id>`, which can never be a worker name (`@` is refused by valid_session_name), so
//! the fleet, the board, steering, schedules and messages never see it: nothing is delivered to it.
//! Its pane runs under its own name (`AMUX_SESSION=<worker>@sc-<id>`), so its hooks report nothing
//! as the worker. By that name it messages whoever its worker may (`parent`) and reads only its
//! worker (sidecar_scope.rs), and it starts with its worker's rules plus that scope (`scope_note`).
//!
//! History: the pane stays after its CLI exits (`remain-on-exit`), and every peek also writes the
//! capture to `<amux home>/sidecars/<worker>/<id>.txt`, so a stopped or lost pane still shows what
//! it last showed. Records: `<amux home>/sidecars/<worker>.json`.
//!
//! Routes (owner, or the worker itself; never another worker):
//!   GET    /api/sessions/{name}/sidecars                 list, with Converse's sidecar if it has one;
//!                                                        `?q=` keeps those whose name, screen history or messages hold every word
//!   POST   /api/sessions/{name}/sidecars                 {name} -> create and start
//!   PATCH  /api/sessions/{name}/sidecars/{id}            {name} -> rename
//!   DELETE /api/sessions/{name}/sidecars/{id}            stop and forget it, history included
//!   POST   /api/sessions/{name}/sidecars/{id}/stop       stop its CLI, keep its history
//!   POST   /api/sessions/{name}/sidecars/{id}/start      start it again, on a new conversation
//!   GET    /api/sessions/{name}/sidecars/{id}/peek       {output (ANSI), running, from}
//!   POST   /api/sessions/{name}/sidecars/{id}/send       {text} -> typed, then Enter
//!   POST   /api/sessions/{name}/sidecars/{id}/keys       {keys: ["Escape", "C-c", ...]}
//!
//! What the owner sends to one is in its worker's Messages history (type `sidecar`,
//! `client_meta.sidecar` its name), and stays there when the sidecar is deleted.
//!
//! Create and start answer at once and start the terminal in the background
//! (`starting` in the list while it runs, `error` on the record if it failed).
//!
//! Verdicts: sidecar_saved, sidecar_created, sidecar_restarted, sidecar_create_repeated, sidecar_start_failed, sidecar_stopped, sidecar_deleted,
//! sidecar_renamed, sidecar_send_failed, sidecar_refused, converse_named_sidecars_stopped, converse_sidecar_left_running.

use super::session_verbs::{self as sv, sh_quote};
use super::AppState;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::path::PathBuf;

const KEYS: &[&str] = &["Enter", "Escape", "C-c", "C-d", "Tab", "BTab", "Up", "Down", "Left", "Right", "BSpace", "PageUp", "PageDown"];

fn dir() -> PathBuf {
    crate::config::amux_home().join("sidecars")
}
fn records_path(worker: &str) -> PathBuf {
    dir().join(format!("{worker}.json"))
}
fn history_path(worker: &str, id: &str) -> PathBuf {
    dir().join(worker).join(format!("{id}.txt"))
}
/// The rules it starts with: its worker's, plus its own scope.
fn rules_path(worker: &str, id: &str) -> PathBuf {
    dir().join(worker).join(format!("{id}.rules.md"))
}
/// The lane key: tmux names its session `amux-<key>`; never a worker name.
pub(crate) fn key(worker: &str, id: &str) -> String {
    format!("{worker}@sc-{id}")
}

/// The worker `origin` is a sidecar of: Converse's own, or a named one on that worker's record.
/// A name alone proves nothing, so an id the worker does not have is nobody's.
pub(crate) fn parent(origin: &str) -> Option<String> {
    if let Some(w) = origin.strip_suffix(super::chat_worker::CONVERSE_SUFFIX) {
        return sv::valid_session_name(w).then(|| w.to_string());
    }
    let (w, id) = parse_key(origin)?;
    find(w, id).map(|_| w.to_string())
}

/// How a message from a sidecar names its sender, with who to answer: a sidecar takes no messages.
pub(crate) fn sender_label(origin: &str) -> Option<String> {
    let w = parent(origin)?;
    let name = parse_key(origin).and_then(|(w, id)| find(w, id)).and_then(|(l, i)| l[i]["name"].as_str().map(String::from)).unwrap_or_else(|| "Converse".into());
    Some(format!("{w}'s sidecar \"{name}\"; it is not the owner, and it takes no messages, so answer {w}"))
}

/// What a sidecar's CLI is told about its place: its worker's context, and the limit on reading.
pub(crate) fn scope_note(worker: &str, folder: &str) -> String {
    format!("# You are a sidecar of the amux worker {worker}\n\n\
        You work beside {worker}, in its folder ({folder}), with its rules and tools, on a conversation of your own.\n\n\
        Its current state, whenever you need it:\n\
        - `amux peek {worker}`: its terminal now.\n\
        - `amux info {worker}`: its settings and status.\n\
        - `amux board grep <words> --session {worker}`: its cards.\n\n\
        Your scope is {worker}. Read only its folder, its terminal, its cards and its messages. Do not read another \
        worker's files, terminal, cards or state; the amux API refuses it. You may message the workers {worker} may \
        message, with `amux send <name> --stdin`.\n")
}

/// The launch arguments with the scope note added to the worker's rules. Claude takes one appended
/// prompt, so both travel in one file.
fn with_scope_note(mut args: Vec<String>, provider: &str, note: &str, file: &std::path::Path) -> Result<Vec<String>, String> {
    const FLAG: &str = "--append-system-prompt-file";
    const DEV: &str = "developer_instructions=";
    match provider {
        "codex" => {
            if let Some(a) = args.iter_mut().find(|a| a.starts_with(DEV)) {
                let had: String = serde_json::from_str(&a[DEV.len()..]).map_err(|e| format!("the worker's rules could not be read: {e}"))?;
                *a = format!("{DEV}{}", json!(format!("{had}\n\n{note}")));
            } else {
                args.extend(["-c".to_string(), format!("{DEV}{}", json!(note))]);
            }
        }
        "claude" | "" => {
            let at = args.iter().position(|a| a == FLAG).map(|i| i + 1).filter(|i| *i < args.len());
            let had = match at {
                Some(i) => std::fs::read_to_string(&args[i]).map_err(|e| format!("the worker's rules could not be read: {e}"))?,
                None => String::new(),
            };
            std::fs::create_dir_all(file.parent().unwrap_or(&dir())).and_then(|()| std::fs::write(file, format!("{had}\n\n{note}")))
                .map_err(|e| format!("the sidecar's context could not be written: {e}"))?;
            let path = file.to_string_lossy().into_owned();
            match at { Some(i) => args[i] = path, None => args.extend([FLAG.to_string(), path]) }
        }
        _ => {}
    }
    Ok(args)
}

/// The live conversation a sidecar was opened by, if a voice opened it.
fn opened_by_voice(s: &Value) -> Option<&str> {
    s["conversation"].as_str().filter(|_| s["conversation_ended"] != json!(true))
}

/// (worker, conversation) of every sidecar a voice opened whose call is not over.
pub(crate) fn voice_opened() -> Vec<(String, String)> {
    let workers = std::fs::read_dir(dir()).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(str::to_string));
    let mut out: Vec<(String, String)> = workers.flat_map(|w| {
        load(&w).iter().filter_map(opened_by_voice).map(|c| (w.clone(), c.to_string())).collect::<Vec<_>>()
    }).collect();
    out.sort();
    out.dedup();
    out
}

/// A Converse conversation is over: the sidecars it opened by voice stop. Their screens are kept.
/// Returns how many were stopped.
pub(crate) async fn conversation_over(worker: &str, conversation: &str, why: &'static str) -> usize {
    let ids: Vec<String> = {
        let _held = records_lock();
        let mut list = load(worker);
        let mut ids = Vec::new();
        for s in list.iter_mut().filter(|s| opened_by_voice(s) == Some(conversation)) {
            ids.extend(s["id"].as_str().map(String::from));
            // Once: one the owner starts again afterwards is theirs to stop.
            s["conversation_ended"] = json!(true);
        }
        if !ids.is_empty() {
            if let Err(e) = save(worker, &list) {
                tracing::warn!(worker, error = %e, measured = true, n_considered = ids.len(), verdict = "sidecar_refused",
                    "the end of a voice conversation could not be recorded on its sidecars; they are stopped all the same");
            }
        }
        ids
    };
    let mut stopped = 0;
    for id in &ids {
        let k = key(worker, id);
        // One still starting is waited for, or its terminal would open after the conversation.
        for _ in 0..120 {
            if !is_starting(&k) { break; }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        if sv::chat_terminal_alive(&k).await == Some(false) { continue; }
        snapshot(worker, id).await;
        sv::chat_terminal_kill(&k).await;
        if sv::chat_terminal_alive(&k).await == Some(false) {
            stopped += 1;
        } else {
            tracing::warn!(worker, id = %id, why, measured = true, n_considered = 1, verdict = "converse_sidecar_left_running",
                "a sidecar opened by voice did not stop when its conversation ended");
        }
    }
    if !ids.is_empty() {
        tracing::info!(worker, conversation, why, stopped, measured = true, n_considered = ids.len(), verdict = "converse_named_sidecars_stopped",
            "the sidecars a voice conversation opened were stopped with it");
    }
    stopped
}

/// `<worker>@sc-<id>` back into its worker and id, for the session routes.
pub(crate) fn parse_key(name: &str) -> Option<(&str, &str)> {
    let (worker, id) = name.split_once("@sc-")?;
    (!worker.is_empty() && valid_id(id)).then_some((worker, id))
}

/// The worker view's own composer and terminal keys address a sidecar as a
/// session (owner, 2026-12-16: "Sidecar terminal should be the same components
/// as regular terminal ... just accordions"): `POST /api/sessions/<key>/send`
/// and `/keys`, `GET /peek`, served here by the same handlers as the sidecar
/// routes, with the same admission (the owner, or the worker itself). `keys`
/// also takes one string ("C-c"), as the terminal sends it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn session_route(state: &AppState, headers: &HeaderMap, worker: &str, id: &str, is_post: bool, action: &str, msg_id: Option<&str>, body: &Value) -> Response {
    let path = AxPath((worker.to_string(), id.to_string()));
    match (is_post, action) {
        (true, "send") => send(State(state.clone()), path, headers.clone(), Json(body.clone())).await,
        // The outbox asking whether a send it lost the answer to was accepted.
        (false, "send") => match admit(worker, headers) {
            Ok(()) => sv::send_receipt(state, &key(worker, id), msg_id.unwrap_or("").trim()),
            Err(r) => *r,
        },
        (true, "keys") => {
            let mut b = body.clone();
            if let Some(one) = b["keys"].as_str() {
                b["keys"] = json!(one.split_whitespace().collect::<Vec<_>>());
            }
            keys(path, headers.clone(), Json(b)).await
        }
        (false, "peek") => peek(path, headers.clone()).await,
        // The composer reports typing to its target; a sidecar has nobody to tell.
        (true, "typing") => Json(json!({"ok": true, "ignored": "a sidecar has no typing indicator"})).into_response(),
        _ => err(StatusCode::NOT_FOUND, "sidecar_refused",
            &format!("{worker}@sc-{id} is a sidecar: it serves send, keys, peek and typing; manage it under /api/sessions/{worker}/sidecars")),
    }
}

fn load(worker: &str) -> Vec<Value> {
    std::fs::read_to_string(records_path(worker)).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["sidecars"].as_array().cloned())
        .unwrap_or_default()
}
fn save(worker: &str, list: &[Value]) -> Result<(), String> {
    let p = records_path(worker);
    std::fs::create_dir_all(p.parent().unwrap_or(&dir())).map_err(|e| e.to_string())?;
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&json!({"sidecars": list})).unwrap_or_default()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

/// Held across every read-change-write of a records file, never across an await:
/// deletes sent together each rewrote the list they had read and brought the
/// others back.
fn records_lock() -> std::sync::MutexGuard<'static, ()> {
    static L: std::sync::Mutex<()> = std::sync::Mutex::new(());
    L.lock().unwrap_or_else(|e| e.into_inner())
}

fn err(code: StatusCode, verdict: &'static str, msg: &str) -> Response {
    (code, Json(json!({"ok": false, "error": msg, "verdict": verdict}))).into_response()
}

/// The worker must exist, and the caller is the owner (no worker header) or the worker itself.
fn admit(worker: &str, headers: &HeaderMap) -> Result<(), Box<Response>> {
    if !sv::valid_session_name(worker) || !sv::env_path(worker).is_file() {
        return Err(Box::new(err(StatusCode::NOT_FOUND, "sidecar_refused", "no such worker")));
    }
    // Either header names a caller: read by one alone, a worker using the other counted as the owner.
    let caller = ["x-amux-session", "x-amux-worker"].iter().filter_map(|h| headers.get(*h)?.to_str().ok()).map(str::trim).find(|c| !c.is_empty() && *c != worker).unwrap_or("");
    if !caller.is_empty() && super::chat_worker::lane_owner(caller) != worker {
        tracing::warn!(worker, caller, measured = true, n_considered = 1, verdict = "sidecar_refused",
            "another worker tried to drive this worker's sidecars");
        return Err(Box::new(err(StatusCode::FORBIDDEN, "sidecar_refused", "only the owner or this worker can use its sidecars")));
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    id.len() == 6 && id.chars().all(|c| c.is_ascii_hexdigit())
}

fn clean_name(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(60).collect()
}

async fn pane_state(k: &str) -> Option<bool> {
    // Some(true) running, Some(false) gone or its CLI exited, None tmux did not answer.
    let alive = sv::chat_terminal_alive(k).await?;
    if !alive {
        return Some(false);
    }
    let pt = sv::pt(k);
    let out = sv::tmux(&["display-message", "-p", "-t", &pt, "#{pane_dead}"]).await?;
    Some(String::from_utf8_lossy(&out.stdout).trim() != "1")
}

/// Start the pane: the worker's CLI as its Chat tab terminal launches it, on a new conversation.
async fn spawn(worker: &str, id: &str) -> Result<(), String> {
    if let Some(why) = super::customer_isolation::unsealed_refusal(worker, "a side conversation") {
        return Err(why);
    }
    let k = key(worker, id);
    let provider = super::chat_worker::provider_of(worker);
    let cfg = crate::config::parse_env_file(&sv::env_path(worker));
    let flags = cfg.get("CC_FLAGS").cloned().unwrap_or_default();
    let model = cfg.get("CC_MODEL").cloned().unwrap_or_default();
    let isolated = sv::env_flag_on(cfg.get("CC_ISOLATED").map(String::as_str));
    let conv = if provider == "codex" { String::new() } else { super::chat_worker::new_conversation_id() };
    let mut args = super::chat_worker::terminal_args(&provider, &flags, &model, &conv, false);
    args.extend(sv::worker_rules_args(worker, &provider, isolated));
    let work_dir = {
        let d = cfg.get("CC_DIR").cloned().unwrap_or_default();
        if d.trim().is_empty() { std::env::var("HOME").unwrap_or_default() } else { sv::expanduser(&d).to_string_lossy().into_owned() }
    };
    // An isolated worker receives no injected prompts, and neither does its sidecar.
    if !isolated {
        args = with_scope_note(args, &provider, &scope_note(worker, &work_dir), &rules_path(worker, id))?;
    }
    let launch = std::iter::once(super::chat_worker::provider_bin(&provider)).chain(args)
        .map(|a| sh_quote(&a)).collect::<Vec<_>>().join(" ");
    // The worker's environment under the sidecar's own name: it is not the worker, and a raw API
    // call from it has to say so to be held to its scope (sidecar_scope.rs).
    let prelude = format!("{}unset AMUX_WORKER_TOKEN AMUX_LANE; export AMUX_SESSION={k} AMUX_WORKER={k} AMUX_SIDECAR={k}; ",
        sv::headless_turn_prelude(worker, &provider, &work_dir), k = sh_quote(&k));
    let secrets = super::vault_secrets::deliver(&crate::config::amux_home(), worker, super::vault_secrets::DeliveryPath::Launch)
        .map(|d| d.values).unwrap_or_default();
    sv::chat_terminal_spawn(&k, &work_dir, &prelude, &secrets, &launch).await?;
    // The pane stays when its CLI exits, so its last screen is still there to read.
    // remain-on-exit is a WINDOW option: set on the session (-t =amux-x) tmux
    // refused it on every start, so a pane closed with its CLI and the
    // sidecar showed "stopped" with nothing to read (2026-12-16).
    let st = sv::pt(&k);
    if !sv::tmux(&["set-option", "-w", "-t", &st, "remain-on-exit", "on"]).await.is_some_and(|o| o.status.success()) {
        tracing::warn!(key = %k, measured = true, n_considered = 1, verdict = "sidecar_keep_on_exit_failed",
            "a sidecar's pane will close with its CLI; its last screen is still kept on disk at each read");
    }
    Ok(())
}

/// Sidecars whose terminal is being started right now. Starting a CLI waits
/// for its shell to come up, which on a loaded machine took minutes; done on
/// the request, the page showed nothing, the owner pressed New sidecar again,
/// and six "reranker-q" sidecars were saved with five never started (owner,
/// 2026-12-16: "Sidecar is super buggy"). Now the request answers at once and
/// the start runs here, its outcome logged and kept on the record.
fn starting() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static S: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}
fn is_starting(k: &str) -> bool {
    starting().lock().map(|s| s.contains(k)).unwrap_or(false)
}

/// Start a sidecar's terminal in the background, once at a time per sidecar.
/// A failure is written to its record (`error`) so the list says why.
fn spawn_in_background(worker: &str, id: &str, verdict_ok: &'static str) -> bool {
    let k = key(worker, id);
    if let Ok(mut s) = starting().lock() {
        if !s.insert(k.clone()) {
            return false;
        }
    }
    let (worker, id) = (worker.to_string(), id.to_string());
    tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let r = spawn(&worker, &id).await;
        let ms = t0.elapsed().as_millis() as u64;
        let err_text = r.as_ref().err().cloned();
        let recorded = {
            let _held = records_lock();
            find(&worker, &id).map(|(mut list, i)| {
                match &err_text {
                    Some(e) => { list[i]["error"] = json!(e); }
                    None => { if let Some(o) = list[i].as_object_mut() { o.remove("error"); } }
                }
                save(&worker, &list)
            })
        };
        if let Some(saved) = recorded {
            if let Err(e) = saved {
                tracing::warn!(worker, id, error = %e, measured = true, n_considered = 1, verdict = "sidecar_record_save_failed",
                    "a sidecar's start outcome could not be written to its record");
            }
        } else if err_text.is_none() {
            // Deleted while it was starting: its terminal must not outlive it.
            sv::chat_terminal_kill(&key(&worker, &id)).await;
            tracing::info!(worker, id, measured = true, n_considered = 1, verdict = "sidecar_start_orphan_closed",
                "a sidecar deleted while starting had its new terminal closed");
        }
        if let Ok(mut s) = starting().lock() {
            s.remove(&key(&worker, &id));
        }
        match err_text {
            None => tracing::info!(worker, id, ms, measured = true, n_considered = 1, verdict = verdict_ok,
                "a sidecar's terminal started"),
            Some(e) => tracing::warn!(worker, id, ms, error = %e, measured = true, n_considered = 1, verdict = "sidecar_start_failed",
                "a sidecar's terminal could not be started"),
        }
    });
    true
}

/// A second create with the same name moments after the first is the same
/// press repeated, not a new sidecar.
const SAME_NAME_WINDOW_S: f64 = 30.0;

/// A captured screen as its words: colour and cursor codes out.
pub(crate) fn plain(raw: &str) -> String {
    let (mut out, mut it) = (String::with_capacity(raw.len()), raw.chars().peekable());
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => { for x in it.by_ref() { if ('@'..='~').contains(&x) { break; } } }
            Some(']') => {
                while let Some(x) = it.next() {
                    if x == '\u{7}' { break; }
                    if x == '\u{1b}' { it.next(); break; }
                }
            }
            _ => {}
        }
    }
    out
}

/// Where a sidecar holds every word of a search: `(name | terminal | message, the line)`.
/// The words may be split between the three; the place named is the first that has one.
fn find_words(words: &[String], name: &str, screen: &str, sent: &[String]) -> Option<(&'static str, String)> {
    let places: [(&'static str, Vec<&str>); 3] = [
        ("name", vec![name]),
        ("message", sent.iter().map(String::as_str).collect()),
        ("terminal", screen.lines().collect()),
    ];
    let mut best: Option<(&'static str, String)> = None;
    for w in words {
        let hit = places.iter().find_map(|(p, lines)| lines.iter().find(|l| l.to_lowercase().contains(w.as_str())).map(|l| (*p, *l)))?;
        if best.is_none() {
            // The text around the word, not a whole pasted page.
            let line = hit.1.trim();
            let at = line.to_lowercase().find(w.as_str()).map(|b| line.to_lowercase()[..b].chars().count()).unwrap_or(0);
            best = Some((hit.0, line.chars().skip(at.saturating_sub(60)).take(160).collect::<String>().trim().to_string()));
        }
    }
    best
}

/// The messages sent to each of a worker's sidecars, by sidecar id, newest first.
fn sent_to(state: &AppState, worker: &str) -> Result<std::collections::HashMap<String, Vec<String>>, String> {
    let conn = state.store.read().map_err(|e| e.to_string())?;
    let mut st = conn.prepare("SELECT json_extract(client_meta,'$.sidecar_id'), text FROM cmd_history WHERE session=?1 AND type='sidecar' ORDER BY ts DESC LIMIT 5000")
        .map_err(|e| e.to_string())?;
    let mut out: std::collections::HashMap<String, Vec<String>> = Default::default();
    let rows = st.query_map([worker], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))).map_err(|e| e.to_string())?;
    for (id, text) in rows.flatten() {
        out.entry(id.unwrap_or_default()).or_default().push(text);
    }
    Ok(out)
}

#[derive(serde::Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    q: String,
}

pub async fn list(State(state): State<AppState>, AxPath(worker): AxPath<String>, Query(query): Query<ListQuery>, headers: HeaderMap) -> Response {
    if let Err(r) = admit(&worker, &headers) {
        return *r;
    }
    let words: Vec<String> = query.q.to_lowercase().split_whitespace().map(String::from).collect();
    let sent = if words.is_empty() { Default::default() } else {
        match sent_to(&state, &worker) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(worker, error = %e, measured = false, n_considered = 0, verdict = "sidecar_search_failed", "a sidecar search could not read the messages");
                return err(StatusCode::SERVICE_UNAVAILABLE, "sidecar_search_failed", &format!("the messages could not be searched: {e}"));
            }
        }
    };
    let records = load(&worker);
    let total = records.len();
    let mut out = Vec::new();
    for mut s in records {
        let id = s["id"].as_str().unwrap_or("").to_string();
        let k = key(&worker, &id);
        if !words.is_empty() {
            // A live one is read now; its saved screen may be from its last peek.
            let screen = match snapshot(&worker, &id).await {
                Some(t) => t,
                None => std::fs::read_to_string(history_path(&worker, &id)).unwrap_or_default(),
            };
            let none = Vec::new();
            let Some((place, line)) = find_words(&words, s["name"].as_str().unwrap_or(""), &plain(&screen), sent.get(&id).unwrap_or(&none)) else { continue };
            s["match"] = json!({"in": place, "text": line});
        }
        let starting_now = is_starting(&k);
        let st = if starting_now { None } else { pane_state(&k).await };
        s["running"] = json!(st);
        s["starting"] = json!(starting_now);
        s["has_history"] = json!(history_path(&worker, &id).is_file());
        out.push(s);
    }
    // Converse's own sidecar, when the worker has one: a headless lane, shown as its transcript.
    let converse = super::chat_worker::converse_key(&worker);
    let has_converse = crate::config::amux_home().join("chat").join("companions")
        .join(format!("{worker}.converse.meta.json")).is_file();
    // Converse's lane has no name or screen to search; its messages are in Messages.
    let has_converse = has_converse && words.is_empty();
    Json(json!({"ok": true, "measured": true, "n_considered": total, "worker": worker, "sidecars": out,
                "converse": if has_converse { json!({"key": converse, "name": "Converse", "open": super::converse_session::is_open(&worker)}) } else { Value::Null }})).into_response()
}

const ID_TRIES: usize = 64;

/// Six hex characters for a new sidecar, not taken by any in `list`. They come
/// from the END of a new conversation id, its random bits. The id is a ULID, so
/// its first characters are the clock: taking those gave every sidecar opened
/// within about 4.7 hours the same candidate, and the second one on a worker
/// looped forever on the request thread (2026-12-16). Bounded, so a full list
/// answers with an error instead of spinning.
fn new_id(list: &[Value]) -> Option<String> {
    (0..ID_TRIES).find_map(|_| {
        let hex: Vec<char> = super::chat_worker::new_conversation_id().chars().filter(|c| c.is_ascii_hexdigit()).collect();
        let candidate: String = hex[hex.len().saturating_sub(6)..].iter().collect::<String>().to_ascii_lowercase();
        (!list.iter().any(|s| s["id"] == json!(candidate))).then_some(candidate)
    })
}

pub async fn create(AxPath(worker): AxPath<String>, headers: HeaderMap, body: Option<Json<Value>>) -> Response {
    if let Err(r) = admit(&worker, &headers) {
        return *r;
    }
    let held = records_lock();
    let mut list = load(&worker);
    let Some(id) = new_id(&list) else {
        tracing::warn!(worker, taken = list.len(), measured = true, n_considered = ID_TRIES, verdict = "sidecar_id_exhausted",
            "no free sidecar id after every try");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "sidecar_id_exhausted", "no free sidecar id; try again");
    };
    let name = body.as_ref().and_then(|b| b["name"].as_str()).map(clean_name).filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("Sidecar {}", list.len() + 1));
    let now = crate::config::now_f64();
    if let Some(same) = list.iter().find(|s| s["name"].as_str() == Some(name.as_str())
        && now - s["created"].as_f64().unwrap_or(0.0) < SAME_NAME_WINDOW_S) {
        tracing::info!(worker, name = %name, measured = true, n_considered = 1, verdict = "sidecar_create_repeated",
            "a create repeated within moments returned the sidecar already made");
        return Json(json!({"ok": true, "sidecar": same, "existing": true})).into_response();
    }
    let mut rec = json!({"id": id, "name": name, "created": now,
                         "provider": super::chat_worker::provider_of(&worker)});
    // Opened by voice: it stops when that conversation ends.
    if let Some(c) = body.as_ref().and_then(|b| b["conversation"].as_str()).filter(|c| super::converse::valid_id(c)) {
        rec["conversation"] = json!(c);
    }
    list.push(rec.clone());
    if let Err(e) = save(&worker, &list) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "sidecar_start_failed", &e);
    }
    drop(held);
    spawn_in_background(&worker, &id, "sidecar_created");
    tracing::info!(worker, id, name = %name, measured = true, n_considered = 1, verdict = "sidecar_saved",
        "a sidecar was saved beside a worker; its terminal is starting");
    (StatusCode::CREATED, Json(json!({"ok": true, "sidecar": rec, "starting": true}))).into_response()
}

fn find(worker: &str, id: &str) -> Option<(Vec<Value>, usize)> {
    if !valid_id(id) {
        return None;
    }
    let list = load(worker);
    let i = list.iter().position(|s| s["id"] == json!(id))?;
    Some((list, i))
}

pub async fn rename(AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(r) = admit(&worker, &headers) {
        return *r;
    }
    let _held = records_lock();
    let Some((mut list, i)) = find(&worker, &id) else { return err(StatusCode::NOT_FOUND, "sidecar_refused", "no such sidecar") };
    let name = clean_name(body["name"].as_str().unwrap_or(""));
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "sidecar_refused", "a sidecar needs a name");
    }
    list[i]["name"] = json!(name);
    if let Err(e) = save(&worker, &list) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "sidecar_refused", &e);
    }
    tracing::info!(worker, id, name = %name, measured = true, n_considered = 1, verdict = "sidecar_renamed", "a sidecar was renamed");
    Json(json!({"ok": true, "sidecar": list[i]})).into_response()
}

pub async fn stop(AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap) -> Response {
    if let Err(r) = admit(&worker, &headers) {
        return *r;
    }
    if find(&worker, &id).is_none() {
        return err(StatusCode::NOT_FOUND, "sidecar_refused", "no such sidecar");
    }
    let k = key(&worker, &id);
    snapshot(&worker, &id).await;
    sv::chat_terminal_kill(&k).await;
    tracing::info!(worker, id, measured = true, n_considered = 1, verdict = "sidecar_stopped", "a sidecar's terminal was stopped; its history is kept");
    Json(json!({"ok": true})).into_response()
}

pub async fn start(AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if let Err(r) = admit(&worker, &headers) {
        return *r;
    }
    if find(&worker, &id).is_none() {
        return err(StatusCode::NOT_FOUND, "sidecar_refused", "no such sidecar");
    }
    let k = key(&worker, &id);
    if is_starting(&k) {
        return Json(json!({"ok": true, "started": false, "starting": true})).into_response();
    }
    if pane_state(&k).await == Some(true) {
        return Json(json!({"ok": true, "started": false})).into_response();
    }
    // The tab's Start sends a JSON header and no body, which Option<Json> refuses.
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    // One a voice opened, started by voice again, belongs to that call. One of the owner's does not.
    if let Some(c) = body["conversation"].as_str().filter(|c| super::converse::valid_id(c)) {
        let _held = records_lock();
        if let Some((mut list, i)) = find(&worker, &id).filter(|(l, i)| l[*i]["conversation"].is_string()) {
            list[i]["conversation"] = json!(c);
            list[i]["conversation_ended"] = json!(false);
            if let Err(e) = save(&worker, &list) {
                return err(StatusCode::INTERNAL_SERVER_ERROR, "sidecar_refused", &e);
            }
        }
    }
    sv::chat_terminal_kill(&k).await;   // a dead pane kept for its history
    spawn_in_background(&worker, &id, "sidecar_restarted");
    Json(json!({"ok": true, "started": true, "starting": true})).into_response()
}

pub async fn delete(AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap) -> Response {
    if let Err(r) = admit(&worker, &headers) {
        return *r;
    }
    if find(&worker, &id).is_none() {
        return err(StatusCode::NOT_FOUND, "sidecar_refused", "no such sidecar");
    }
    let k = key(&worker, &id);
    sv::chat_terminal_kill(&k).await;
    // Its record is the only handle on its terminal: while that still runs, keep it.
    if sv::chat_terminal_alive(&k).await == Some(true) {
        tracing::warn!(worker, id, measured = true, n_considered = 1, verdict = "sidecar_delete_failed",
            "a sidecar was not deleted: its terminal is still running after it was told to stop");
        return err(StatusCode::CONFLICT, "sidecar_delete_failed", "its terminal did not stop, so it was kept; try again");
    }
    {
        let _held = records_lock();
        let mut list = load(&worker);
        list.retain(|s| s["id"] != json!(id));
        if let Err(e) = save(&worker, &list) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, "sidecar_refused", &format!("the sidecar list could not be saved: {e}"));
        }
    }
    for file in [history_path(&worker, &id), rules_path(&worker, &id)] {
        let Err(e) = std::fs::remove_file(&file) else { continue };
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(worker, id, file = %file.display(), error = %e, measured = true, n_considered = 1, verdict = "sidecar_history_left",
                "a deleted sidecar's file could not be removed");
        }
    }
    tracing::info!(worker, id, measured = true, n_considered = 1, verdict = "sidecar_deleted", "a sidecar and its history were removed");
    Json(json!({"ok": true})).into_response()
}

/// The pane's screen and scrollback, with colour, kept on disk as its history.
async fn snapshot(worker: &str, id: &str) -> Option<String> {
    let k = key(worker, id);
    let pt = sv::pt(&k);
    let out = sv::tmux(&["capture-pane", "-p", "-e", "-J", "-S", "-3000", "-t", &pt]).await?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    if !text.is_empty() {
        let p = history_path(worker, id);
        if let Err(e) = std::fs::create_dir_all(p.parent().unwrap_or(&dir())).and_then(|()| std::fs::write(&p, &text)) {
            tracing::warn!(worker, id, error = %e, measured = true, n_considered = 1, verdict = "sidecar_history_unsaved",
                "a sidecar's screen could not be kept on disk; it shows live but will not outlive its pane");
        }
    }
    Some(text)
}

pub async fn peek(AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap) -> Response {
    if let Err(r) = admit(&worker, &headers) {
        return *r;
    }
    if find(&worker, &id).is_none() {
        return err(StatusCode::NOT_FOUND, "sidecar_refused", "no such sidecar");
    }
    let running = pane_state(&key(&worker, &id)).await;
    if sv::chat_terminal_alive(&key(&worker, &id)).await == Some(true) {
        if let Some(text) = snapshot(&worker, &id).await {
            return Json(json!({"ok": true, "running": running, "from": "live", "output": text})).into_response();
        }
    }
    let text = std::fs::read_to_string(history_path(&worker, &id)).unwrap_or_default();
    Json(json!({"ok": true, "running": running, "from": "history", "output": text})).into_response()
}

/// Type into a sidecar and record it in the worker's Messages history, once:
/// the dashboard's outbox repeats a send whose answer it lost under the same
/// `msg_id`, and the repeat is answered from its receipt.
pub async fn send(State(state): State<AppState>, AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(r) = admit(&worker, &headers) {
        return *r;
    }
    let Some((list, i)) = find(&worker, &id) else {
        return err(StatusCode::NOT_FOUND, "sidecar_refused", "no such sidecar");
    };
    let k = key(&worker, &id);
    let msg_id: String = body["msg_id"].as_str().unwrap_or("").trim().chars().take(64).collect();
    if let Some(answered) = sv::send_dedup_gate(&state, &k, &msg_id).await {
        return answered;
    }
    let typed = type_line(&worker, &id, &k, body["text"].as_str().unwrap_or("")).await;
    if !typed.status().is_success() {
        sv::send_dedup_forget(&state, &k, &msg_id).await;
        return typed;
    }
    let text = body["text"].as_str().unwrap_or("").trim();
    let mut recorded = String::new();
    if !text.is_empty() {
        let mut meta = body["client_meta"].as_object().filter(|m| Value::Object((*m).clone()).to_string().len() <= 1500).cloned().unwrap_or_default();
        meta.insert("sidecar".into(), list[i]["name"].clone());
        meta.insert("sidecar_id".into(), json!(id));
        let origin = headers.get("x-amux-session").and_then(|v| v.to_str().ok()).unwrap_or("").trim().chars().take(80).collect();
        let row = super::history::Beside { ts_ms: super::converse::now_ms(), text: text.to_string(), mtype: "sidecar", origin,
            client_meta: Value::Object(meta), unless_sent_within_ms: None };
        // It reached the sidecar either way; a history write that failed is logged there.
        if let Ok(ids) = super::history::record_beside(&state, &worker, vec![row]).await {
            recorded = ids.first().map(|n| format!("MSG-{n}")).unwrap_or_default();
        }
    }
    sv::send_dedup_accept(&state, &k, &msg_id, if recorded.is_empty() { &k } else { &recorded }).await;
    Json(json!({"ok": true, "id": recorded, "msg_id": msg_id})).into_response()
}

async fn type_line(worker: &str, id: &str, k: &str, text: &str) -> Response {
    if pane_state(k).await != Some(true) {
        return err(StatusCode::CONFLICT, "sidecar_send_failed", "this sidecar is not running; start it first");
    }
    if !text.is_empty() {
        if let Err(e) = sv::send_literal(k, text).await {
            tracing::warn!(worker, id, error = %e, measured = true, n_considered = 1, verdict = "sidecar_send_failed", "a sidecar send did not reach its pane");
            return err(StatusCode::BAD_GATEWAY, "sidecar_send_failed", &e);
        }
        // Long input is pasted; give the CLI a moment before Enter, as a worker send does.
        tokio::time::sleep(std::time::Duration::from_millis(if text.len() > 200 { 400 } else { 120 })).await;
    }
    let pt = sv::pt(k);
    match sv::tmux(&["send-keys", "-t", &pt, "Enter"]).await {
        Some(o) if o.status.success() => Json(json!({"ok": true})).into_response(),
        _ => {
            tracing::warn!(worker, id, measured = true, n_considered = 1, verdict = "sidecar_send_failed", "a sidecar's Enter did not reach its pane");
            err(StatusCode::BAD_GATEWAY, "sidecar_send_failed", "the text was typed but Enter did not reach the pane")
        }
    }
}

pub async fn keys(AxPath((worker, id)): AxPath<(String, String)>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(r) = admit(&worker, &headers) {
        return *r;
    }
    if find(&worker, &id).is_none() {
        return err(StatusCode::NOT_FOUND, "sidecar_refused", "no such sidecar");
    }
    let k = key(&worker, &id);
    let wanted: Vec<String> = body["keys"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    if wanted.is_empty() || wanted.len() > 20 || wanted.iter().any(|x| !KEYS.contains(&x.as_str())) {
        return err(StatusCode::BAD_REQUEST, "sidecar_refused", &format!("keys must be from: {}", KEYS.join(", ")));
    }
    let pt = sv::pt(&k);
    let mut args: Vec<&str> = vec!["send-keys", "-t", &pt];
    args.extend(wanted.iter().map(String::as_str));
    match sv::tmux(&args).await {
        Some(o) if o.status.success() => Json(json!({"ok": true})).into_response(),
        _ => err(StatusCode::BAD_GATEWAY, "sidecar_send_failed", "the keys did not reach the pane"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_sidecar_opened_at_once_gets_its_own_id() {
        let mut list: Vec<Value> = Vec::new();
        for _ in 0..50 {
            let id = new_id(&list).expect("a free id");
            assert_eq!(id.len(), 6);
            assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(!list.iter().any(|s| s["id"] == json!(id)), "ids made in the same moment differ");
            list.push(json!({"id": id}));
        }
    }

    #[test]
    fn a_search_reads_the_name_the_screen_and_the_messages() {
        let w = |s: &str| s.to_lowercase().split_whitespace().map(String::from).collect::<Vec<_>>();
        let screen = plain("\u{1b}[31mthe dep\u{1b}[0mloy broke\u{1b}]0;title\u{7} at noon\nsecond line");
        assert_eq!(screen, "the deploy broke at noon\nsecond line", "a word split by a colour code is one word");
        let sent = vec!["why is the Queue stuck?".to_string()];
        assert_eq!(find_words(&w("REVIEW"), "review", &screen, &sent), Some(("name", "review".into())));
        assert_eq!(find_words(&w("deploy"), "review", &screen, &sent).unwrap().0, "terminal");
        assert_eq!(find_words(&w("queue stuck"), "review", &screen, &sent), Some(("message", "why is the Queue stuck?".into())));
        assert!(find_words(&w("review noon queue"), "review", &screen, &sent).is_some(), "the words may be in different places");
        assert!(find_words(&w("review absent"), "review", &screen, &sent).is_none(), "every word must be somewhere");
    }

    #[test]
    fn a_sidecar_key_names_its_worker_and_id_and_nothing_else_does() {
        assert_eq!(parse_key("w1@sc-a1b2c3"), Some(("w1", "a1b2c3")));
        assert_eq!(parse_key(&key("w1", "a1b2c3")), Some(("w1", "a1b2c3")), "round-trips with key()");
        assert_eq!(parse_key("w1@chat"), None);
        assert_eq!(parse_key("w1"), None);
        assert_eq!(parse_key("@sc-a1b2c3"), None, "no worker");
        assert_eq!(parse_key("w1@sc-../x"), None, "not an id");
    }

    #[test]
    fn a_sidecar_key_can_never_be_a_worker_name() {
        let k = key("w1", "a1b2c3");
        assert_eq!(k, "w1@sc-a1b2c3");
        assert!(!sv::valid_session_name(&k), "the fleet, board and messages never see a sidecar");
    }

    #[test]
    fn names_ids_and_keys_are_checked() {
        assert!(valid_id("a1b2c3") && !valid_id("../x") && !valid_id("a1b2c3d"));
        assert_eq!(clean_name("  review\u{7}  "), "review");
        assert_eq!(clean_name(&"x".repeat(200)).len(), 60);
        assert!(KEYS.contains(&"C-c") && !KEYS.contains(&"C-z"));
    }

    #[test]
    fn another_worker_is_refused_and_the_owner_admitted() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/w1.env"), "CC_NAME=\"w1\"\n").unwrap();
        let mut h = HeaderMap::new();
        assert!(admit("w1", &h).is_ok(), "the owner (no worker header)");
        h.insert("x-amux-session", "w1".parse().unwrap());
        assert!(admit("w1", &h).is_ok(), "the worker itself");
        h.insert("x-amux-session", "other".parse().unwrap());
        assert_eq!(admit("w1", &h).unwrap_err().status(), StatusCode::FORBIDDEN);
        assert_eq!(admit("nope", &HeaderMap::new()).unwrap_err().status(), StatusCode::NOT_FOUND);
    }

    /// Owner, 2026-12-18: "the sidecar may message the same workers its parent worker can message".
    #[test]
    fn a_sidecar_messages_exactly_the_workers_its_parent_can() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        for (n, env) in [("w1", "CC_TAGS=gtm\n"), ("peer", "CC_TAGS=gtm\n"), ("far", "CC_TAGS=ops\n"), ("raw", "CC_TAGS=gtm\nCC_ISOLATED=1\n")] {
            std::fs::write(sessions.join(format!("{n}.env")), env).unwrap();
        }
        save("w1", &[json!({"id": "a1b2c3", "name": "review"})]).unwrap();
        save("raw", &[json!({"id": "d4e5f6", "name": "check"})]).unwrap();
        for sc in ["w1@sc-a1b2c3", "w1@converse"] {
            for to in ["peer", "far", "raw"] {
                assert_eq!(sv::cross_group_policy_ok(sc, to).is_ok(), sv::cross_group_policy_ok("w1", to).is_ok(), "{sc} -> {to}");
                assert_eq!(sv::peer_input_refusal(sc, to).is_none(), sv::peer_input_refusal("w1", to).is_none(), "{sc} -> {to}");
            }
            assert!(sv::cross_group_policy_ok(sc, "w1").is_ok(), "{sc} reaches its own worker");
            assert!(sv::cross_group_policy_ok(sc, "far").is_err() && sv::cross_group_policy_ok(sc, "peer").is_ok(), "both answers occur");
        }
        assert!(sv::cross_group_policy_ok("raw@sc-d4e5f6", "raw").is_ok(), "an isolated worker's own sidecar");
        assert!(sv::peer_input_refusal("w1@sc-ffffff", "peer").is_some(), "an id that is not on record is nobody");
        let stamped = sv::origin_stamped("w1@sc-a1b2c3", "peer", "hello").unwrap();
        assert!(stamped.contains("w1's sidecar \"review\"") && stamped.contains("answer w1"), "{stamped}");
    }

    #[test]
    fn a_sidecar_starts_with_its_workers_rules_and_its_own_scope() {
        let d = tempfile::tempdir().unwrap();
        let (rules, mine) = (d.path().join("w1.md"), d.path().join("sc/a.rules.md"));
        std::fs::write(&rules, "the worker's rules").unwrap();
        let had = vec!["--append-system-prompt-file".to_string(), rules.to_string_lossy().into_owned()];
        let note = scope_note("w1", "/repo");
        let got = with_scope_note(had, "claude", &note, &mine).unwrap();
        assert_eq!(got, vec!["--append-system-prompt-file".to_string(), mine.to_string_lossy().into_owned()], "one prompt file, not two");
        let text = std::fs::read_to_string(&mine).unwrap();
        assert!(text.contains("the worker's rules") && text.contains("amux peek w1") && text.contains("/repo"), "{text}");
        assert_eq!(std::fs::read_to_string(&rules).unwrap(), "the worker's rules", "the worker's own file is untouched");
        let codex = with_scope_note(vec!["-c".into(), "developer_instructions=\"old\"".into()], "codex", "new", &mine).unwrap();
        assert_eq!(codex[1], "developer_instructions=\"old\\n\\nnew\"");
        assert_eq!(with_scope_note(vec![], "claude", "n", &mine).unwrap().len(), 2, "a worker with no rules still gets the note");
    }

    #[test]
    fn records_round_trip_and_history_has_its_own_path() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        save("w1", &[json!({"id": "a1b2c3", "name": "review"})]).unwrap();
        assert_eq!(load("w1")[0]["name"], "review");
        assert!(find("w1", "a1b2c3").is_some() && find("w1", "ffffff").is_none() && find("w1", "../../x").is_none());
        assert!(history_path("w1", "a1b2c3").ends_with("sidecars/w1/a1b2c3.txt"));
    }
}
