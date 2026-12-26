//! The priority of one change, from message to production (owner, 2026-12-25: "prioritize/
//! deprioritize individual releases or whatever from message to production in the UI").
//!
//! One record, the `release_priority` table, keyed by what a rebase leaves alone: the request a
//! commit cites (`MSG-7`), else the commit's patch-id. `~/.amux/pipelines/priority.json` is a copy
//! for the land scripts. A worker runs as the same macOS user and can edit that copy, so a script
//! applies a raise only after `?keys=` here confirms it, and [`sweep`] puts an edited copy back.
//!
//! **It changes order and nothing else.** No check, review, approval or freeze reads it. The rule
//! is one, here and in `scripts/release_priority.py` (`scripts/release-priority-cases.json` holds
//! both to it): a waiter's place is its arrival less a head start. What each stage does:
//!
//! - **Before a commit:** the page sends the worker one message for each change of setting.
//! - **The gate line:** read once, when the change joins it.
//! - **A runner:** read on every poll (`pool_order` in `scripts/land_gate.py`).
//! - **The queue for main:** [`sweep`] leaves a marker for each live ticket and its waiter renames
//!   itself, so nothing restarts.
//! - **On main:** everything there goes live together. First and High make the builder look at
//!   once; Low has no effect.
//!
//! **`AMUX_RELEASE_PRIORITY=0`** in `~/.amux/server.env` turns all of it off, a worker's own head
//! start in the runner line too: every line goes by arrival. The server and the land scripts each
//! read the file when they are about to order something, so it needs no deploy, no restart and no
//! server. What is set stays set, and counts again when it is back on.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

use super::pipelines_data as data;
use super::AppState;

/// The words, from first to last, each with its head start in seconds.
const STATES: [(&str, i64); 4] = [("first", 10 * 365 * 86400), ("high", STEP_S), ("normal", 0), ("low", -STEP_S)];
/// How far High goes ahead, and how long a low change lets others pass. After that, nothing that
/// arrives goes ahead of it. The queue for main is told it in each marker, and the page in its data.
const STEP_S: i64 = 6 * 3600;
/// A setting nobody has touched for this long is of a change that is long gone.
const KEEP_S: f64 = 30.0 * 86400.0;
/// Who set what is kept half a year. `put` drops older rows of `release_priority_log` as it writes,
/// so the table holds what people and workers set in that time and nothing more.
const LOG_KEEP_S: f64 = 180.0 * 86400.0;
/// The start of the message a worker gets, so it is never read as a new thing the owner asked for.
pub(crate) const NOTE: &str = "[Priority]";

pub(crate) fn head_start(state: &str) -> Option<i64> {
    STATES.iter().find(|(s, _)| *s == state).map(|(_, n)| *n)
}

/// The switch, by the rule the land scripts use: the file alone, so nobody's shell and no value a
/// running process began with can make two readers of one line disagree.
pub(crate) fn on(home: &Path) -> bool {
    use crate::environment::{resolve_in, Scope};
    let v = resolve_in(home, Scope::Global, "AMUX_RELEASE_PRIORITY", None);
    !v.is_some_and(|r| matches!(r.value.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// What the page needs to offer priorities, or to say that they are off.
pub(crate) fn offered(home: &Path) -> Value {
    json!({"on": on(home), "step_h": STEP_S / 3600})
}

fn path(home: &Path) -> PathBuf {
    home.join("pipelines/priority.json")
}

/// What the table says, for the home this server runs on. None until it has been read once.
type Truth = Option<(PathBuf, Map<String, Value>)>;
static TRUTH: LazyLock<Mutex<Truth>> = LazyLock::new(Default::default);

fn known(v: &Value) -> bool {
    v["state"].as_str().is_some_and(|s| head_start(s).is_some())
}

fn on_disk(home: &Path) -> Option<Map<String, Value>> {
    serde_json::from_str::<Value>(&std::fs::read_to_string(path(home)).ok()?).ok()?["set"].as_object().cloned()
}

/// Every setting in force, by key. The table's, never the copy's, so an edited copy shows nowhere.
/// None while priorities are off.
pub(crate) fn read(home: &Path) -> Map<String, Value> {
    if !on(home) {
        return Map::new();
    }
    TRUTH.lock().ok().and_then(|t| t.as_ref().filter(|(h, _)| h == home).map(|(_, m)| m.clone())).unwrap_or_default()
}

/// Held from a change of the table to its copy, so nobody finds the two apart and calls it an edit.
static WRITE: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

async fn settled(store: &crate::db::SharedStore, home: &Path) -> anyhow::Result<Map<String, Value>> {
    let _one = WRITE.lock().await;
    publish(store, home, false).await
}

/// Read the table, remember it, and write the copy when it differs. Says so when somebody edited it.
async fn publish(store: &crate::db::SharedStore, home: &Path, wrote_here: bool) -> anyhow::Result<Map<String, Value>> {
    let rows = store.read_async(|c| {
        let mut st = c.prepare("SELECT key, state, set_by, set_at, why FROM release_priority")?;
        let v = st.query_map([], |r| Ok((r.get::<_, String>(0)?, json!({"state": r.get::<_, String>(1)?, "by": r.get::<_, String>(2)?, "at": r.get::<_, f64>(3)?, "why": r.get::<_, String>(4)?}))))?.collect::<Result<Vec<_>, _>>()?;
        Ok(v)
    }).await?;
    let all: Map<String, Value> = rows.into_iter().filter(|(_, v)| known(v)).collect();
    if let Ok(mut t) = TRUTH.lock() {
        *t = Some((home.to_path_buf(), all.clone()));
    }
    let copy = on_disk(home);
    if copy.as_ref() != Some(&all) && !(copy.is_none() && all.is_empty()) {
        if let Some(c) = copy.filter(|_| !wrote_here) {
            let odd: Vec<&String> = c.iter().filter(|(k, v)| all.get(*k) != Some(*v)).map(|(k, _)| k).chain(all.keys().filter(|k| !c.contains_key(*k))).take(20).collect();
            tracing::warn!(keys = ?odd, measured = true, n_considered = c.len(), verdict = "release_priority_copy_mismatch", "the priority file the land scripts read did not match the server's record; it was put back");
        }
        let tmp = path(home).with_extension(format!("{}.tmp", std::process::id()));
        std::fs::create_dir_all(home.join("pipelines"))?;
        std::fs::write(&tmp, format!("{:#}", json!({"set": all})))?;
        std::fs::rename(&tmp, path(home))?;
    }
    Ok(all)
}

/// The setting of a change with these keys: the newest, with the key it is under.
pub(crate) fn of<'a>(all: &'a Map<String, Value>, keys: impl IntoIterator<Item = &'a str>) -> Option<(&'a str, &'a Value)> {
    keys.into_iter().filter_map(|k| all.get_key_value(k)).map(|(k, v)| (k.as_str(), v)).max_by(|a, b| {
        let at = |v: &Value| v["at"].as_f64().unwrap_or(0.0);
        at(a.1).total_cmp(&at(b.1)).then(a.0.cmp(b.0))
    })
}

/// How a row shows it: `{state, by, at, why, key}`, or null when nothing is set.
pub(crate) fn shown<'a>(all: &'a Map<String, Value>, keys: impl IntoIterator<Item = &'a str>) -> Value {
    of(all, keys).map_or(Value::Null, |(k, v)| json!({"state": v["state"], "by": v["by"], "at": v["at"], "why": v["why"], "key": k}))
}

/// A waiter's head start: its change's own setting, else its worker's priority.
pub(crate) fn start_of(home: &Path, all: &Map<String, Value>, keys: &[String], worker: &str, now: i64) -> i64 {
    if !on(home) {
        return 0;
    }
    if let Some(n) = of(all, keys.iter().map(String::as_str)).and_then(|(_, v)| head_start(v["state"].as_str()?)) {
        return n;
    }
    use crate::tool_host::Priority;
    match crate::tool_host::priority_setting(home, worker, now).priority {
        Priority::High => 6 * 3600,
        Priority::Normal => 0,
        Priority::Low => -3600,
        Priority::Background => -2 * 3600,
    }
}

/// Who may do it. A person who runs the workspace may set anything. A worker may only lower its own
/// change: going ahead of others needs a person, as `amux land --priority` needs a grant.
fn allowed(owner: bool, worker: Option<&str>, mine: bool, from: i64, to: i64) -> Result<(), &'static str> {
    match worker {
        _ if owner => Ok(()),
        Some(_) if !mine => Err("a worker can only lower its own change"),
        Some(_) if to > from => Err("a worker can lower its change and never raise it; ask the owner"),
        Some(_) => Ok(()),
        None => Err("only the owner, or an admin of this workspace, can set a priority"),
    }
}

/// What the page sends the worker, for work that has no commit yet.
fn note(state: Option<&str>, msg: &str) -> String {
    let what = match state {
        Some("first") => "do this before everything else you have open",
        Some("high") => "do this before your other open requests",
        Some("low") => "do this after your other open requests",
        _ => "back to normal: take it in its ordinary turn",
    };
    format!("{NOTE} {msg}: {what}. This changes order only. Every check, review and approval still applies, and there is no need to reply.")
}

fn bad(code: StatusCode, name: &str, why: &str) -> Response {
    (code, Json(json!({"ok": false, "code": name, "error": why}))).into_response()
}

/// `GET /api/pipelines/priority`: what is set and the last changes. With `?keys=MSG-7,<patch-id>`,
/// only what the table says of those, which is what a land script asks before it applies a raise.
/// Any caller on this machine may ask that, an isolated worker's own land included.
pub(crate) async fn list(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let home = crate::config::amux_home();
    // Off, no raise is confirmed and nothing is written for the scripts.
    let all = match if on(&home) { settled(&state.store, &home).await } else { Ok(Map::new()) } {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "release_priority_unread", "the priorities could not be read");
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "measured": false, "n_considered": 0, "error": "the priorities could not be read"}))).into_response();
        }
    };
    if let Some(keys) = q.get("keys") {
        let set: Map<String, Value> = keys.split(',').take(100).filter_map(|k| all.get_key_value(k.trim())).map(|(k, v)| (k.clone(), json!({"state": v["state"], "at": v["at"]}))).collect();
        return Json(json!({"measured": true, "n_considered": set.len(), "set": set})).into_response();
    }
    if super::org::local_member_scope(&headers).is_some_and(|s| !s.is_global()) || super::session_verbs::session_is_isolated(&super::session_verbs::hdr_worker(&headers)) {
        return bad(StatusCode::FORBIDDEN, "outside_your_access", "priorities cover the whole workspace, which is outside your access");
    }
    let changes = state.store.read_async(|c| {
        let mut st = c.prepare("SELECT at, set_by, keys, worker, old, new, why FROM release_priority_log ORDER BY id DESC LIMIT 50")?;
        let v = st.query_map([], |r| {
            let keys: Value = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or(Value::Null);
            Ok(json!({"at": r.get::<_, f64>(0)?, "by": r.get::<_, String>(1)?, "keys": keys, "worker": r.get::<_, String>(3)?, "old": r.get::<_, Option<String>>(4)?, "new": r.get::<_, Option<String>>(5)?, "why": r.get::<_, String>(6)?}))
        })?.collect::<Result<Vec<_>, _>>()?;
        Ok(v)
    }).await.map(Value::from).unwrap_or_else(|e| {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "release_priority_log_unread", "who set which priority could not be read");
        Value::Null
    });
    Json(json!({"measured": true, "n_considered": all.len(), "set": all, "changes": changes, "log_days": (LOG_KEEP_S / 86400.0) as i64, "offered": offered(&home)})).into_response()
}

/// What a request names: its keys, the worker it belongs to, and whether it has a commit.
struct Change {
    keys: Vec<String>,
    worker: String,
    has_commit: bool,
}

/// `PUT /api/pipelines/priority` `{message: "MSG-7"}` or `{sha, repo}`, with `state` (first, high,
/// normal, low, or null for none) and `why`.
pub(crate) async fn put(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Json(body): Json<Value>) -> Response {
    let to = body["state"].as_str();
    if !body["state"].is_null() && to.and_then(head_start).is_none() {
        return bad(StatusCode::BAD_REQUEST, "bad_state", "state is first, high, normal or low, or null to take it off");
    }
    let home = crate::config::amux_home();
    if !on(&home) {
        return bad(StatusCode::CONFLICT, "priorities_off", "release priorities are off on this server (AMUX_RELEASE_PRIORITY=0), so nothing was set");
    }
    let change = match find(&state, &home, &body).await {
        Ok(c) => c,
        Err(why) => return bad(StatusCode::NOT_FOUND, "no_such_change", &why),
    };
    // A request that names a worker is that worker's, whatever else it carries.
    let named = super::land_approvals::worker_origin(&headers);
    let admin = super::org::local_member_is_admin(&headers) && super::org::local_member_scope(&headers).is_none_or(|s| s.is_global());
    let owner = named.is_none() && (admin || super::land_approvals::owner_only(&state, &headers, &uri, "release_priority_refused", "set the priority of a change").is_ok());
    let by = named.clone().unwrap_or_else(|| super::attribution::decider(&headers));

    let _one = WRITE.lock().await;
    let all = match publish(&state.store, &home, false).await {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(error = %e, measured = false, n_considered = 1, verdict = "release_priority_unsaved", "the priorities could not be read, so none was changed");
            return bad(StatusCode::INTERNAL_SERVER_ERROR, "unsaved", "the priorities could not be read, so nothing was changed");
        }
    };
    let was = shown(&all, change.keys.iter().map(String::as_str));
    let start = |s: Option<&str>| s.and_then(head_start).unwrap_or(0);
    let mine = named.as_deref().is_some_and(|w| w == change.worker);
    if let Err(why) = allowed(owner, named.as_deref(), mine, start(was["state"].as_str()), start(to)) {
        tracing::warn!(who = %by, worker = %change.worker, to = to.unwrap_or("none"), measured = true, n_considered = 1, verdict = "release_priority_refused", "a change of priority was refused");
        return bad(StatusCode::FORBIDDEN, "not_yours_to_raise", why);
    }
    let same = was["state"].as_str() == to;
    if !same {
        let now = crate::config::now_f64();
        let why: String = body["why"].as_str().unwrap_or("").trim().chars().take(300).collect();
        // Under one key: the first request it cites, else its patch. The others are cleared.
        let (keys, to_set) = (change.keys.clone(), to.map(str::to_string));
        let log = (serde_json::to_string(&change.keys).unwrap_or_default(), change.worker.clone(), was["state"].as_str().map(str::to_string));
        let (who, reason) = (by.clone(), why.clone());
        let wrote = state.store.write_async(move |c| {
            prune(c, now)?;
            for k in &keys {
                c.execute("DELETE FROM release_priority WHERE key = ?1", [k])?;
            }
            if let (Some(s), Some(k)) = (&to_set, keys.first()) {
                c.execute("INSERT INTO release_priority (key, state, set_by, set_at, why) VALUES (?1,?2,?3,?4,?5)", rusqlite::params![k, s, who, now, reason])?;
            }
            c.execute("INSERT INTO release_priority_log (at, set_by, keys, worker, old, new, why) VALUES (?1,?2,?3,?4,?5,?6,?7)", rusqlite::params![now, who, log.0, log.1, log.2, to_set, reason])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await;
        let done = match wrote {
            Ok(_) => publish(&state.store, &home, true).await.map(|_| ()),
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            tracing::error!(error = %e, measured = false, n_considered = 1, verdict = "release_priority_unsaved", "a priority could not be written");
            return bad(StatusCode::INTERNAL_SERVER_ERROR, "unsaved", "the priority could not be saved");
        }
        super::pipelines_snapshot::clear();
        let item = change.keys.first().cloned().unwrap_or_default();
        super::attribution::note(&state.store, "release_priority", &item, to.unwrap_or("none"), &by, Some(format!("{} -> {}; {why}", was["state"], body["state"]))).await;
        tracing::info!(by = %by, key = %item, worker = %change.worker, old = %was["state"], new = %body["state"], why = %why, measured = true, n_considered = change.keys.len(), verdict = "release_priority_set", "a change's priority was set");
        tokio::spawn(sweep(state.clone(), home.clone()));
    }
    // One message for each change of setting, and only for work with no commit: a land is moved here.
    let tell = (!same && !change.has_commit && owner && !change.worker.is_empty())
        .then(|| json!({"worker": change.worker, "text": note(to, change.keys.first().map_or("", String::as_str))}));
    let now_set = shown(&read(&home), change.keys.iter().map(String::as_str));
    Json(json!({"ok": true, "changed": !same, "priority": now_set, "was": was["state"], "keys": change.keys, "tell": tell})).into_response()
}

/// Both tables are bounded by age, in the write that adds to them.
fn prune(c: &rusqlite::Connection, now: f64) -> rusqlite::Result<usize> {
    Ok(c.execute("DELETE FROM release_priority WHERE set_at < ?1", [now - KEEP_S])? + c.execute("DELETE FROM release_priority_log WHERE at < ?1", [now - LOG_KEEP_S])?)
}

async fn find(state: &AppState, home: &Path, body: &Value) -> Result<Change, String> {
    if let Some(m) = body["message"].as_str() {
        let id: i64 = m.strip_prefix("MSG-").and_then(|n| n.parse().ok()).ok_or("message is MSG- and a number")?;
        let worker = state.store.read_async(move |c| {
            let mut st = c.prepare("SELECT COALESCE(session,'') FROM cmd_history WHERE id=?1")?;
            let w = st.query_map([id], |r| r.get::<_, String>(0))?.next().transpose()?;
            Ok(w)
        }).await.map_err(|e| format!("the message history could not be read: {e}"))?.ok_or_else(|| format!("{m} is not in the message history"))?;
        let made = history(home).await.is_some_and(|h| h.repos.iter().flat_map(|r| &r.recent).any(|c| c.requests.iter().any(|r| r == m)));
        return Ok(Change { keys: vec![format!("MSG-{id}")], worker: data::read_workers(home).current(&worker).to_string(), has_commit: made });
    }
    let sha = body["sha"].as_str().filter(|s| s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit())).ok_or("name a message, or a commit by its sha")?;
    let workers = data::read_workers(home);
    let history = history(home).await.ok_or("no repository has been read yet; try again in a few seconds")?;
    for r in history.repos.iter().filter(|r| body["repo"].as_str().is_none_or(|n| n == r.name)) {
        let Some(c) = data::commits_by_sha(r, &[sha.to_string()]).await.remove(sha) else { continue };
        let mut keys = c.requests.clone();
        if keys.is_empty() {
            keys.extend(patch_id(&r.git_dir, sha).await);
        }
        if keys.is_empty() {
            return Err("this commit cites no message and its patch could not be read".into());
        }
        return Ok(Change { keys, worker: workers.current(&c.worker).to_string(), has_commit: true });
    }
    Err("no repository on this server has that commit".into())
}

/// The commit's `git patch-id --stable`, the id the land gate's receipts use.
pub(crate) async fn patch_id(git_dir: &str, sha: &str) -> Option<String> {
    let (dir, sha) = (git_dir.to_string(), sha.to_string());
    let run = tokio::task::spawn_blocking(move || data::patch_ids(&dir, &[sha]));
    let got = match tokio::time::timeout(Duration::from_secs(20), run).await {
        Ok(r) => r.unwrap_or_else(|e| Err(format!("the read ended early: {e}"))),
        Err(_) => Err("git did not answer in 20 s".into()),
    };
    got.map_err(|e| tracing::warn!(repo = git_dir, error = %e, measured = false, n_considered = 1, verdict = "release_priority_patch_unread", "a commit's patch-id could not be read")).ok()?.into_iter().next().map(|(_, p)| p)
}

/// The history the page reads, asked for the same way: other keys would read the whole year again.
async fn history(home: &Path) -> Option<data::History> {
    let h = home.to_path_buf();
    let (workers, keys) = tokio::task::spawn_blocking(move || (data::read_workers(&h), data::read_logs(&h).keys())).await.ok()?;
    data::history(home, &workers, keys).await
}

/// Tickets already told, `(queue, pid) -> state`, and commits the builder was already asked for.
static TOLD: LazyLock<Mutex<HashMap<(String, i32), String>>> = LazyLock::new(Default::default);
static KICKED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// What each live ticket in a queue for main should be told: `(marker's file, state, by, key)`.
/// `keys` gives a ticket's request ids and patch-ids. A ticket is told once for each state, and one
/// whose setting was taken off goes back to its arrival.
fn orders(home: &Path, all: &Map<String, Value>, told: &mut HashMap<(String, i32), String>, keys: &dyn Fn(&str, &str) -> Vec<String>) -> Vec<(PathBuf, String, String, String)> {
    let mut out = Vec::new();
    let mut live: HashSet<(String, i32)> = HashSet::new();
    let locks = home.join("locks");
    for d in std::fs::read_dir(&locks).into_iter().flatten().flatten() {
        let name = d.file_name().to_string_lossy().into_owned();
        if !name.strip_prefix("land-").and_then(|n| n.strip_suffix(".q")).is_some_and(|k| k.len() == 16) {
            continue;
        }
        let files: Vec<String> = std::fs::read_dir(d.path()).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        for t in files.iter().filter(|t| !t.starts_with('.')) {
            let Some(pid) = t.rsplit_once('-').and_then(|(_, p)| p.parse::<i32>().ok()) else { continue };
            let id = (name.clone(), pid);
            live.insert(id.clone());
            let text = std::fs::read_to_string(d.path().join(t)).unwrap_or_default();
            let mut l = text.lines().skip(1);
            let (sha, clone) = (l.next().unwrap_or("").trim(), l.next().unwrap_or("").trim());
            let mine = if sha.is_empty() || all.is_empty() { Vec::new() } else { keys(clone, sha) };
            let found = of(all, mine.iter().map(String::as_str));
            let (state, by, key) = found.map_or(("normal", "", ""), |(k, v)| (v["state"].as_str().unwrap_or("normal"), v["by"].as_str().unwrap_or("?"), k));
            // Never told and nothing set: its own place, which may be a grant of its own, stands.
            if told.get(&id).map(String::as_str) == Some(state) || (found.is_none() && !told.contains_key(&id)) {
                continue;
            }
            out.push((d.path().join(format!(".place-{pid}")), state.to_string(), if by.is_empty() { "nobody now".into() } else { by.to_string() }, key.to_string()));
            told.insert(id, state.to_string());
        }
        // A marker whose waiter has gone would meet the next process with its number.
        for m in files.iter().filter_map(|f| f.strip_prefix(".place-")) {
            if m.parse::<i32>().is_ok_and(|p| !live.contains(&(name.clone(), p))) {
                if let Err(e) = std::fs::remove_file(d.path().join(format!(".place-{m}"))) {
                    tracing::debug!(error = %e, measured = true, n_considered = 1, verdict = "release_priority_marker_left", "a finished land's marker was not removed");
                }
            }
        }
    }
    told.retain(|k, _| live.contains(k));
    out
}

/// The keys of the commits a ticket would land. Remembered: a sha never changes what it holds.
fn ticket_keys(clone: &str, sha: &str, patches: bool) -> Vec<String> {
    type Seen = HashMap<(String, bool), Vec<String>>;
    static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(Default::default);
    let id = (sha.to_string(), patches);
    if let Some(k) = SEEN.lock().ok().and_then(|m| m.get(&id).cloned()) {
        return k;
    }
    let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(clone).args(args).stderr(std::process::Stdio::null()).output().ok().filter(|o| o.status.success());
    let range = format!("origin/main..{sha}");
    let unread = |why: &str| {
        // Asked for again on every sweep, so said once an hour for a land.
        if data::say_again(&format!("ticket {sha}"), 3600) {
            tracing::warn!(clone, sha, error = why, measured = false, n_considered = 1, verdict = "release_priority_ticket_unread", "a land in the queue for main could not be read, so a priority set on its change does not move it");
        }
    };
    let Some(o) = git(&["log", "--max-count=50", "--format=%H%x1f%(trailers:key=Amux-Request,valueonly,separator=%x2C)", &range]) else {
        unread("git log failed on its commits");
        return Vec::new();
    };
    let (mut keys, mut shas) = (Vec::new(), Vec::new());
    for l in String::from_utf8_lossy(&o.stdout).lines() {
        let (h, req) = l.split_once('\u{1f}').unwrap_or((l, ""));
        keys.extend(data::request_ids(req));
        shas.push(h.to_string());
    }
    if patches && !shas.is_empty() {
        match data::patch_ids(clone, &shas) {
            Ok(got) => keys.extend(got.into_iter().map(|(_, p)| p)),
            Err(e) => {
                unread(&e);
                return keys;
            }
        }
    }
    if let Ok(mut m) = SEEN.lock() {
        if m.len() > 500 {
            m.clear();
        }
        m.insert(id, keys.clone());
    }
    keys
}

/// A marker: the state, who set it, the key it is under, and how long Low yields, in seconds.
fn marker(state: &str, by: &str, key: &str) -> String {
    format!("{state}\n{by}\n{key}\n{STEP_S}\n")
}

/// Bring the queues for main, and the builder, to what is set.
async fn sweep(state: AppState, home: PathBuf) {
    if !on(&home) {
        // Each waiter puts itself back; told again from the start when this is back on.
        if let Ok(mut t) = TOLD.lock() {
            t.clear();
        }
        return;
    }
    let all = match settled(&state.store, &home).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "release_priority_unread", "the priorities could not be read, so no line was changed");
            return;
        }
    };
    let nothing_told = TOLD.try_lock().is_ok_and(|t| t.is_empty());
    if all.is_empty() && nothing_told {
        return;
    }
    let (h, a) = (home.clone(), all.clone());
    let moved = tokio::task::spawn_blocking(move || {
        let patches = a.keys().any(|k| !k.starts_with("MSG-"));
        let Ok(mut told) = TOLD.lock() else { return 0 };
        let all_orders = orders(&h, &a, &mut told, &|clone, sha| ticket_keys(clone, sha, patches));
        for (file, state, by, key) in &all_orders {
            match std::fs::write(file, marker(state, by, key)) {
                Ok(()) => tracing::info!(marker = %file.display(), %state, %by, %key, measured = true, n_considered = 1, verdict = "release_priority_ticket", "a land in the queue for main was told its place"),
                Err(e) => tracing::warn!(marker = %file.display(), error = %e, measured = false, n_considered = 1, verdict = "release_priority_ticket_unwritten", "a land in the queue for main could not be told its place"),
            }
        }
        all_orders.len()
    }).await.unwrap_or(0);
    tracing::trace!(moved, "release priority sweep");

    // On main and not live: everything there goes together, so asking once for the newest is enough.
    let urgent = |c: &data::Commit| of(&all, c.requests.iter().map(String::as_str)).is_some_and(|(_, v)| matches!(v["state"].as_str(), Some("first" | "high")));
    if !all.values().any(|v| matches!(v["state"].as_str(), Some("first" | "high"))) {
        return;
    }
    let Some(deploys) = data::read_deploys(&home) else { return };
    let Some(history) = history(&home).await else { return };
    for r in &history.repos {
        let Some(live) = data::live_times(&r.marks, &deploys) else { continue };
        let waits: HashSet<u64> = r.marks.iter().zip(&live).filter(|(_, l)| **l == data::Live::NotYet).map(|(m, _)| m.key).collect();
        let ask = r.recent.iter().find(|c| waits.contains(&data::sha_key(&c.sha)) && urgent(c));
        let Some(c) = ask.filter(|c| KICKED.lock().is_ok_and(|mut k| { if k.len() > 500 { k.clear(); } k.insert(c.sha.clone()) })) else { continue };
        let got = super::self_update::kick_builder().await;
        tracing::info!(sha = %c.sha, kicked = %got["kicked"], why = %got["why"], measured = true, n_considered = waits.len(), verdict = "release_priority_build", "a prioritised change is on main, so the builder was asked to look now");
    }
}

/// Every 10 s, for a land that joined a queue, or a change that reached main, after it was set.
pub(crate) fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            sweep(state.clone(), crate::config::amux_home()).await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cases() -> Value {
        serde_json::from_str(include_str!("../../../../scripts/release-priority-cases.json")).expect("cases")
    }
    fn settings(v: &Value) -> Map<String, Value> {
        let mut m = v.as_object().cloned().unwrap_or_default();
        m.retain(|_, v| v["state"].as_str().is_some_and(|s| head_start(s).is_some()));
        m
    }
    fn strs(v: &Value) -> Vec<String> {
        v.as_array().into_iter().flatten().filter_map(|k| k.as_str().map(str::to_string)).collect()
    }

    #[test]
    fn the_cases_the_scripts_answer_too() {
        let c = cases();
        let all = settings(&c["settings"]);
        for case in c["cases"].as_array().into_iter().flatten() {
            let keys = strs(&case["keys"]);
            let got = of(&all, keys.iter().map(String::as_str)).map(|(_, v)| v["state"].clone()).unwrap_or(Value::Null);
            assert_eq!(got, case["state"], "{case}");
            if let Some(s) = got.as_str() {
                assert_eq!(head_start(s), case["head_start"].as_i64(), "{case}");
            }
        }
        let home = tempfile::tempdir().expect("tempdir");
        let mut w: Vec<(i64, String)> = c["order"]["waiting"].as_array().into_iter().flatten()
            .map(|x| (x[1].as_i64().unwrap_or(0) - start_of(home.path(), &all, &strs(&x[2]), "", 0), x[0].as_str().unwrap_or("").to_string())).collect();
        w.sort();
        assert_eq!(w.into_iter().map(|x| x.1).collect::<Vec<_>>(), strs(&c["order"]["served"]));
    }

    #[test]
    fn off_is_the_order_of_arrival_and_nothing_is_told() {
        let c = cases();
        let all = settings(&c["settings"]);
        let home = tempfile::tempdir().expect("tempdir");
        assert!(on(home.path()), "on unless somebody turned it off");
        for (v, want) in [("1", true), ("", true), ("0", false), ("off", false), (" No ", false)] {
            std::fs::write(home.path().join("server.env"), format!("AMUX_RELEASE_PRIORITY={v}\n")).expect("server.env");
            assert_eq!(on(home.path()), want, "{v:?}");
        }
        std::fs::create_dir_all(home.path().join("sessions")).expect("sessions");
        std::fs::write(home.path().join("sessions/w.env"), "AMUX_WORKER_PRIORITY=high\n").expect("worker");
        for w in c["order"]["waiting"].as_array().into_iter().flatten() {
            assert_eq!(start_of(home.path(), &all, &strs(&w[2]), "w", 0), 0, "{w}: no head start, its worker's neither");
        }
        *TRUTH.lock().expect("truth") = Some((home.path().to_path_buf(), all));
        assert!(read(home.path()).is_empty(), "nothing set is shown, and a raise is not confirmed");
        assert_eq!(offered(home.path()), json!({"on": false, "step_h": 6}));
    }

    #[tokio::test]
    async fn off_the_sweep_writes_nothing() {
        let state = crate::api::standing_approvals::tests::test_state();
        let home = tempfile::tempdir().expect("tempdir");
        let q = home.path().join("locks/land-0123456789abcdef.q");
        std::fs::create_dir_all(&q).expect("queue");
        std::fs::write(q.join("001798000001-12"), "b\nbbbbbbb\n/r\n").expect("ticket");
        state.store.write_async(|c| {
            c.execute("INSERT INTO release_priority (key, state, set_by, set_at, why) VALUES ('MSG-7','first','owner',1.0,'')", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await.expect("set");
        std::fs::write(home.path().join("server.env"), "AMUX_RELEASE_PRIORITY=0\n").expect("server.env");
        sweep(state.clone(), home.path().to_path_buf()).await;
        let names = |d: &Path| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(names(&q), ["001798000001-12"], "no marker");
        assert!(!home.path().join("pipelines").exists(), "and no copy for the scripts");
        std::fs::write(home.path().join("server.env"), "").expect("server.env");
        sweep(state, home.path().to_path_buf()).await;
        assert!(home.path().join("pipelines/priority.json").exists(), "the same sweep writes when it is on");
    }

    #[tokio::test]
    async fn both_tables_are_bounded_by_age() {
        let state = crate::api::standing_approvals::tests::test_state();
        let now = 1_800_000_000.0;
        let left = state.store.write_async(move |c| {
            for (days, key) in [(1.0, "MSG-1"), (29.0, "MSG-2"), (31.0, "MSG-3"), (179.0, "MSG-4"), (181.0, "MSG-5")] {
                let at = now - days * 86400.0;
                c.execute("INSERT INTO release_priority (key, state, set_by, set_at, why) VALUES (?1,'high','owner',?2,'')", rusqlite::params![key, at])?;
                c.execute("INSERT INTO release_priority_log (at, set_by, keys, worker, old, new, why) VALUES (?1,'owner',?2,'w',NULL,'high','')", rusqlite::params![at, key])?;
            }
            assert_eq!(prune(c, now)?, 3 + 1, "three settings past 30 days, one row past 180");
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await;
        left.expect("pruned");
        let n = state.store.read_async(|c| Ok((c.query_row("SELECT count(*) FROM release_priority", [], |r| r.get::<_, i64>(0))?, c.query_row("SELECT count(*) FROM release_priority_log", [], |r| r.get::<_, i64>(0))?))).await.expect("counts");
        assert_eq!(n, (2, 4));
    }

    #[test]
    fn a_workers_own_head_start_is_the_one_the_scripts_use() {
        let home = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(home.path().join("sessions")).expect("sessions");
        for (p, s) in cases()["workers"].as_object().into_iter().flatten() {
            std::fs::write(home.path().join("sessions/w.env"), format!("AMUX_WORKER_PRIORITY={p}\n")).expect("worker");
            assert_eq!(Some(start_of(home.path(), &Map::new(), &[], "w", 0)), s.as_i64(), "{p}");
        }
    }

    #[test]
    fn a_marker_carries_how_long_low_yields() {
        assert_eq!(marker("low", "owner", "MSG-7").lines().collect::<Vec<_>>(), ["low", "owner", "MSG-7", cases()["low_yields_s"].to_string().as_str()]);
    }

    #[test]
    fn a_worker_lowers_its_own_change_and_never_raises_it() {
        let (n, h, l) = (0, STEP_S, -STEP_S);
        assert!(allowed(false, Some("w"), true, n, l).is_ok());
        assert!(allowed(false, Some("w"), true, h, n).is_ok(), "giving up a head start is lowering");
        assert!(allowed(false, Some("w"), true, n, h).is_err());
        assert!(allowed(false, Some("w"), true, l, n).is_err(), "undoing low is raising");
        assert!(allowed(false, Some("w"), false, n, l).is_err(), "another worker's change is not its own");
        assert!(allowed(false, None, false, n, l).is_err(), "nobody proven");
        assert!(allowed(true, None, false, l, h).is_ok());
    }

    #[test]
    fn a_live_ticket_is_told_once_for_each_setting_and_put_back() {
        let t = tempfile::tempdir().expect("tempdir");
        let q = t.path().join("locks/land-0123456789abcdef.q");
        std::fs::create_dir_all(&q).expect("queue");
        for (name, body) in [("001798000000-11", "a\naaaaaaa\n/r\n"), ("001798000001-12", "b\nbbbbbbb\n/r\n"), (".place-99", "low\n")] {
            std::fs::write(q.join(name), body).expect("ticket");
        }
        let keys = |_: &str, sha: &str| if sha.starts_with('b') { vec!["MSG-7".to_string()] } else { Vec::new() };
        let set = |s: &str| settings(&json!({"MSG-7": {"state": s, "at": 1, "by": "owner"}}));
        let mut told = HashMap::new();
        let mut go = |all: &Map<String, Value>| orders(t.path(), all, &mut told, &keys).into_iter().map(|(f, s, by, k)| (f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), s, by, k)).collect::<Vec<_>>();
        let want = |s: &str, by: &str, k: &str| vec![(".place-12".to_string(), s.to_string(), by.to_string(), k.to_string())];
        assert_eq!(go(&set("high")), want("high", "owner", "MSG-7"), "and the ticket with nothing set is left as it is");
        assert!(go(&set("high")).is_empty(), "told once");
        assert_eq!(go(&set("low")), want("low", "owner", "MSG-7"));
        assert_eq!(go(&Map::new()), want("normal", "nobody now", ""), "taken off: back to its arrival");
        assert!(go(&Map::new()).is_empty());
        assert!(!q.join(".place-99").exists(), "a marker of a land that ended is cleared");
    }

    #[test]
    fn the_message_says_it_is_order_only() {
        let n = note(Some("low"), "MSG-7");
        assert!(n.starts_with(NOTE) && n.contains("MSG-7") && n.contains("after your other open requests") && n.contains("still applies"), "{n}");
        assert!(note(None, "MSG-7").contains("back to normal"));
    }
}
