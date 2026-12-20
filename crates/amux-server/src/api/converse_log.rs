//! A voice call's log in Messages, whichever way the call is carried.
//!
//! Owner, 2026-12-19: "the ability to have a log of the messages that the
//! converse service sends. Maybe that should be in the messages tab". One call
//! is one thread in the caller's direct message with the worker. Two writers:
//!
//! - a GPT-Live call the server is attached to (`converse_sideband.rs`) writes
//!   each line as it is spoken. OpenAI does not show that connection what the
//!   owner TYPED, so typed lines still come from the page's save;
//! - every other call (the iPhone app, Realtime, browser speech, or a Live call
//!   whose server connection was lost) is written from its saves
//!   (`from_save`), with its tool calls read from the conversation's tool
//!   log on disk, so a deploy between a call and the next save loses none.
//!
//! The server restarts on every deploy and a call outlives it. The thread is
//! then found again by its worker and time, and only what was said after its
//! last line is added.

use super::conversations::{converse_log_post, ConverseLog};
use super::AppState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use tokio::sync::Mutex;

/// Calls remembered; the oldest goes first.
const KEEP: usize = 64;
/// A save of a call that ended longer ago than this is an edit of an old
/// record (a new title), never a new log.
const OLD_MS: i64 = 10 * 60_000;

struct Thread {
    root: Option<i64>,
    /// The server is attached and writes what is spoken.
    live: bool,
    /// Turns already written from a save, by their start.
    logged: HashSet<i64>,
    /// Nothing said before this is written from a save.
    from_ms: i64,
    ended: bool,
    at: i64,
    /// Tool calls already written, by call id.
    tools: HashSet<String>,
}

fn threads() -> &'static Mutex<HashMap<String, Thread>> {
    static T: OnceLock<Mutex<HashMap<String, Thread>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

fn fresh(now: i64) -> Thread {
    Thread { root: None, live: false, logged: HashSet::new(), from_ms: 0, ended: false, at: now, tools: HashSet::new() }
}

/// This call's thread in memory; one lost to a restart is read back.
fn entry<'a>(map: &'a mut HashMap<String, Thread>, state: &AppState, log: &ConverseLog, id: &str, started: i64) -> &'a mut Thread {
    let now = super::converse::now_ms();
    if !map.contains_key(id) {
        while map.len() >= KEEP {
            let Some(old) = map.iter().min_by_key(|(_, t)| t.at).map(|(k, _)| k.clone()) else { break };
            map.remove(&old);
        }
        let mut t = fresh(now);
        if let Some((root, last, ended)) = state.store.read().ok().and_then(|c| super::conversations::converse_log_find(&c, &log.conv, started)) {
            t.root = Some(root);
            t.from_ms = last;
            t.ended = ended;
        }
        map.insert(id.to_string(), t);
    }
    let t = map.entry(id.to_string()).or_insert_with(|| fresh(now));
    t.at = now;
    t
}

async fn put(state: &AppState, log: &ConverseLog, worker: &str, t: &mut Thread, carried: &str, by_person: bool, body: &str) {
    let voice = (format!("worker:{worker}"), format!("{worker} (voice)"));
    if t.root.is_none() {
        let head = format!("Voice call with {} ({carried})", log.person_name);
        t.root = converse_log_post(state, log, &voice.0, &voice.1, &head, None).await;
    }
    let Some(root) = t.root else { return };
    let (key, name) = if by_person { (log.person_key.clone(), log.person_name.clone()) } else { voice };
    converse_log_post(state, log, &key, &name, body, Some(root)).await;
}

/// The server is attached to this call (or no longer is: what is said from
/// now on comes from the saves).
pub(crate) async fn attached(state: &AppState, log: Option<&ConverseLog>, id: &str, live: bool) {
    let now = super::converse::now_ms();
    let mut map = threads().lock().await;
    let t = match log {
        Some(l) => entry(&mut map, state, l, id, now),
        None => map.entry(id.to_string()).or_insert_with(|| fresh(now)),
    };
    t.live = live;
    if !live {
        t.from_ms = now;
    }
}

/// Whether the server is attached to this call and answers its tools.
pub(crate) async fn is_attached(id: &str) -> bool {
    threads().lock().await.get(id).is_some_and(|t| t.live)
}

/// One line from the attached server.
pub(crate) async fn line(state: &AppState, log: &ConverseLog, worker: &str, id: &str, carried: &str, by_person: bool, body: &str) {
    let mut map = threads().lock().await;
    let now = super::converse::now_ms();
    let t = entry(&mut map, state, log, id, now);
    put(state, log, worker, t, carried, by_person, body).await;
}

/// The attached server's last line: the saves that follow add no second one.
pub(crate) async fn ended(state: &AppState, log: &ConverseLog, worker: &str, id: &str, carried: &str, body: &str) {
    let mut map = threads().lock().await;
    let now = super::converse::now_ms();
    let t = entry(&mut map, state, log, id, now);
    if t.root.is_some() && !t.ended {
        put(state, log, worker, t, carried, false, body).await;
    }
    t.ended = true;
}

/// The turns of a save that are ready to be written: finished ones (every turn
/// but the last while the call runs), said after `from_ms`, not yet written;
/// only typed ones while the server is attached.
fn ready(rec: &Value, t: &Thread) -> Vec<(i64, bool, String)> {
    let started = rec["started_at"].as_i64().unwrap_or(0);
    let over = rec["ended_at"].is_i64();
    let turns = rec["turns"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    turns
        .iter()
        .enumerate()
        .filter_map(|(i, turn)| {
            let at = turn["t_ms"].as_i64().unwrap_or(0);
            let typed = turn["typed"] == true;
            let text = turn["text"].as_str().unwrap_or("").trim();
            let settled = typed || over || i + 1 < turns.len();
            let wanted = !text.is_empty() && settled && !t.logged.contains(&at) && started + at >= t.from_ms && (typed || !t.live);
            wanted.then(|| (at, turn["role"] == "user", text.to_string()))
        })
        .collect()
}

/// One line of a call's log: when, the turn's offset (None for a tool line),
/// the tool's call id, whether the voice said it, and the text.
type LogLine = (i64, Option<i64>, Option<String>, bool, String);

/// Write what a saved call adds to its log.
pub(crate) async fn from_save(state: &AppState, log: &ConverseLog, worker: &str, rec: &Value) {
    let (id, started) = (rec["id"].as_str().unwrap_or(""), rec["started_at"].as_i64().unwrap_or(0));
    let ended_at = rec["ended_at"].as_i64();
    if id.is_empty() || ended_at.is_some_and(|e| super::converse::now_ms() - e > OLD_MS) {
        return;
    }
    let carried = match rec["engine"].as_str().unwrap_or("") {
        "browser" => "browser speech",
        "openai-native" => "the amux app",
        _ => "OpenAI",
    };
    let mut map = threads().lock().await;
    let t = entry(&mut map, state, log, id, started);
    if t.ended {
        return;
    }
    // Turns and tool lines in the order they happened. A tool line waits until
    // a turn after it is written, or the call ends.
    let turns = ready(rec, t);
    let upto = if ended_at.is_some() { i64::MAX } else { turns.last().map(|(at, _, _)| started + at).unwrap_or(i64::MIN) };
    let mut lines: Vec<LogLine> =
        turns.into_iter().map(|(at, mine, text)| (started + at, Some(at), None, mine, text)).collect();
    if !t.live {
        let dir = super::converse::store_root(&crate::config::amux_home()).join(worker);
        for e in super::converse_tools::read_tool_log(&dir, id) {
            let (at, call) = (e["t"].as_i64().unwrap_or(0), e["call_id"].as_str().unwrap_or("").to_string());
            if at < t.from_ms || at > upto || call.is_empty() || t.tools.contains(&call) {
                continue;
            }
            let out = json!({"ok": e["ok"], "refused": e["refused"], "output": e["result"].to_string()});
            let body = super::converse_sideband::tool_line(e["name"].as_str().unwrap_or("a tool"), &e["arguments"], &out);
            lines.push((at, None, Some(call), false, body));
        }
    }
    lines.sort_by_key(|l| l.0);
    for (_, turn, call, mine, text) in lines {
        put(state, log, worker, t, carried, mine, &text).await;
        if let Some(at) = turn {
            t.logged.insert(at);
        }
        if let Some(c) = call {
            t.tools.insert(c);
        }
    }
    if ended_at.is_some() && !t.live {
        if t.root.is_some() {
            let minutes = rec["duration_ms"].as_i64().unwrap_or(0) as f64 / 60_000.0;
            put(state, log, worker, t, carried, false, &format!("Call ended after {minutes:.1} minutes.")).await;
        }
        t.ended = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> ConverseLog {
        ConverseLog { conv: "d:w|owner".into(), person_key: "person:owner".into(), person_name: "owner".into() }
    }
    fn bodies(s: &AppState) -> Vec<String> {
        let c = s.store.read().unwrap();
        let mut q = c.prepare("SELECT body FROM conversation_posts ORDER BY id").unwrap();
        let v = q.query_map([], |r| r.get(0)).unwrap().flatten().collect();
        v
    }
    /// A tool call as the page's route records it: in the conversation's tool log.
    fn tool(home: &std::path::Path, id: &str, call: &str, name: &str, args: Value, ok: bool) {
        tool_at(home, id, call, name, args, ok, super::super::converse::now_ms());
    }
    fn tool_at(home: &std::path::Path, id: &str, call: &str, name: &str, args: Value, ok: bool, t: i64) {
        let dir = super::super::converse::store_root(home).join("w");
        super::super::converse_tools::append_tool_log(&dir, id, &json!({"t": t, "call_id": call,
            "name": name, "arguments": args, "ok": ok, "refused": !ok, "result": {"sent": ok}}));
    }
    fn rec(id: &str, started: i64, turns: Value, ended: bool) -> Value {
        json!({"id": id, "engine": "openai-native", "started_at": started, "duration_ms": 60_000, "turns": turns,
               "ended_at": if ended { json!(super::super::converse::now_ms()) } else { Value::Null }})
    }

    #[tokio::test]
    async fn a_phone_call_is_logged_from_its_saves_once_and_survives_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(d.path());
        let (s, l, id) = (super::super::conversations::tests::test_state(d.path()), log(), "cv-log-phone");
        let started = super::super::converse::now_ms() - 5_000;
        let a = json!({"role": "user", "text": "Open the readme", "t_ms": 100});
        let b = json!({"role": "worker", "text": "It says", "t_ms": 900});
        from_save(&s, &l, "w", &rec(id, started, json!([a, b]), false)).await;
        assert_eq!(bodies(&s), ["Voice call with owner (the amux app)", "Open the readme"], "the last turn may still grow");
        tool(d.path(), id, "c1", "worker_files", json!({"action": "read", "path": "README.md"}), true);
        // A deploy: the memory is gone, the thread is found and nothing repeats.
        threads().lock().await.remove(id);
        let c = json!({"role": "user", "text": "Thanks", "t_ms": 60_000});
        let last = rec(id, started, json!([a, b, c]), true);
        from_save(&s, &l, "w", &last).await;
        from_save(&s, &l, "w", &last).await;
        let all = bodies(&s);
        assert_eq!(all.iter().filter(|x| x.starts_with("Voice call")).count(), 1, "{all:?}");
        assert_eq!(all.iter().filter(|x| *x == "Open the readme").count(), 1, "{all:?}");
        assert_eq!(all[all.len() - 2..], ["Thanks", "Call ended after 1.0 minutes."], "{all:?}");
    }

    #[tokio::test]
    async fn while_the_server_is_attached_a_save_adds_only_what_was_typed() {
        let d = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(d.path());
        let (s, l, id) = (super::super::conversations::tests::test_state(d.path()), log(), "cv-log-live");
        attached(&s, Some(&l), id, true).await;
        assert!(is_attached(id).await);
        line(&s, &l, "w", id, "gpt-live-1.2", true, "spoken").await;
        let started = super::super::converse::now_ms();
        let turns = json!([{"role": "user", "text": "spoken", "t_ms": 1}, {"role": "user", "text": "typed line", "t_ms": 2, "typed": true}]);
        from_save(&s, &l, "w", &rec(id, started, turns.clone(), false)).await;
        tool(d.path(), id, "c2", "x", json!({}), true);
        assert_eq!(bodies(&s), ["Voice call with owner (gpt-live-1.2)", "spoken", "typed line"]);
        // Hung up: the server writes the end, and the final saves add nothing.
        ended(&s, &l, "w", id, "gpt-live-1.2", "Call ended after 0.1 minutes (close_requested).").await;
        attached(&s, Some(&l), id, false).await;
        from_save(&s, &l, "w", &rec(id, started, turns, true)).await;
        assert_eq!(bodies(&s).len(), 4, "{:?}", bodies(&s));
        assert!(!is_attached(id).await);
    }

    #[tokio::test]
    async fn a_tool_line_follows_the_sentence_that_asked_for_it() {
        let d = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(d.path());
        let (s, l, id) = (super::super::conversations::tests::test_state(d.path()), log(), "cv-log-order");
        let started = super::super::converse::now_ms() - 10_000;
        // The page saves the request while it is still being said, then the tool runs.
        let ask = json!({"role": "user", "text": "Message cedar", "t_ms": 1_000});
        from_save(&s, &l, "w", &rec(id, started, json!([ask]), false)).await;
        tool_at(d.path(), id, "c3", "message_worker", json!({"to": "cedar", "text": "hi"}), true, started + 5_000);
        let said = json!({"role": "worker", "text": "Sent.", "t_ms": 8_000});
        from_save(&s, &l, "w", &rec(id, started, json!([ask, said]), true)).await;
        let all = bodies(&s);
        assert_eq!(all[1..], ["Message cedar", "Used message_worker (cedar hi): done", "Sent.", "Call ended after 1.0 minutes."], "{all:?}");
    }

    #[tokio::test]
    async fn renaming_an_old_call_writes_no_log() {
        let d = tempfile::tempdir().unwrap();
        let s = super::super::conversations::tests::test_state(d.path());
        let mut r = rec("cv-log-old", 1, json!([{"role": "user", "text": "hi", "t_ms": 1}]), true);
        r["ended_at"] = json!(super::super::converse::now_ms() - OLD_MS - 1);
        from_save(&s, &log(), "w", &r).await;
        assert!(bodies(&s).is_empty());
    }
}
