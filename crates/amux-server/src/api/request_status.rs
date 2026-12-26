//! Where one owner message stands, read from facts amux already keeps (Vision
//! A2, A4, A5, A13). Owner, 2026-12-24: "I need a way to always be updating
//! the status in a way that doesn't interfere with the model doing its thing".
//!
//! `GET /api/requests/{MSG-n}` answers for one message: what was asked, its
//! card, a state (received, working, waiting on owner, landed, live, closed),
//! the commits that cite it (`Amux-Request: MSG-n`, matched exactly) with the
//! files they changed, the card's latest progress lines and evidence, the
//! worker's activity when it is on this card, and links into the logs. The
//! board card detail renders it as its Request section.
//!
//! Everything is derived: no model call, nothing typed into a worker, so it
//! stays current at no cost to the worker (ethos rule 9). Every part that can
//! read empty says whether it was measured (ethos rule 4).
//!
//! `GET /api/requests?card=ID` lists the messages linked to one card, newest
//! first, so the card detail knows which message to show.

use super::AppState;
use axum::{
    extract::{Path as AxPath, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/requests", get(list_for_card))
        .route("/api/requests/rollup", get(rollup_read))
        .route("/api/requests/unreleased", get(unreleased))
        .route("/api/requests/{id}", get(one))
}

/// Hook events that mean the worker stopped to wait for a person.
const WAITING_EVENTS: [&str; 2] = ["Notification", "PermissionRequest"];

/// One commit that cites the message.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct CitingCommit {
    pub sha: String,
    pub ts: i64,
    pub subject: String,
    pub trace: String,
    pub conversation: String,
    pub session: String,
    pub files: Vec<String>,
}

/// The facts the state is derived from.
#[derive(Debug, Clone, Default)]
pub(crate) struct Facts {
    /// Closed by hand (`amux requests close`), with its reason.
    pub closed: Option<String>,
    /// For each citing commit on origin/main: Some(true) when the running
    /// build contains it, Some(false) when it does not, None when unknown
    /// (the repo is not the one this server deploys).
    pub commits_live: Vec<Option<bool>>,
    pub card_status: Option<String>,
    pub card_evidence: Option<String>,
    pub card_waiting_on_owner: bool,
    /// The worker started a turn at or after the message arrived.
    pub picked_up: bool,
    /// The worker holds this card's lease right now.
    pub worker_on_card: bool,
    /// The worker's newest hook report, after it picked the message up, says
    /// it is waiting for input (a permission prompt or a notification).
    pub worker_waiting: bool,
    /// The message is a question and the worker's own turn for it ended
    /// before the owner's next message (the ledger's "answered", AF-1059).
    pub answered: bool,
}

/// The state and a one-line reason for it. A commit on main outranks every
/// card status: what shipped is the strongest fact about a request.
pub(crate) fn derive_state(f: &Facts) -> (&'static str, String) {
    let n = f.commits_live.len();
    if n > 0 {
        let live = f.commits_live.iter().filter(|l| **l == Some(true)).count();
        if live > 0 {
            return ("live", format!("{live} of {n} citing commit(s) are in the running build"));
        }
        let why = if f.commits_live.iter().all(Option::is_none) {
            "on origin/main; this server does not deploy that repo, so live is not known"
        } else {
            "on origin/main, not yet in the running build"
        };
        return ("landed", format!("{n} citing commit(s) {why}"));
    }
    if let Some(reason) = &f.closed {
        return ("closed", if reason.is_empty() { "closed with amux requests close".into() } else { reason.clone() });
    }
    if let Some(s @ ("done" | "verified" | "discarded")) = f.card_status.as_deref() {
        let ev = f.card_evidence.as_deref().map(str::trim).filter(|e| !e.is_empty());
        return ("closed", match ev {
            Some(e) => format!("card {s}: {}", e.chars().take(200).collect::<String>()),
            None => format!("card {s}, no commit cites the message"),
        });
    }
    if f.card_waiting_on_owner {
        return ("waiting_on_owner", "the card is waiting on the owner".into());
    }
    if f.worker_waiting {
        return ("waiting_on_owner", "the worker is waiting for input".into());
    }
    if f.answered {
        return ("closed", "answered in the worker's turn for it".into());
    }
    if f.worker_on_card {
        return ("working", "the worker holds this card".into());
    }
    if matches!(f.card_status.as_deref(), Some("doing" | "review")) {
        return ("working", format!("the card is {}", f.card_status.as_deref().unwrap_or_default()));
    }
    if f.picked_up {
        return ("working", "the worker started a turn after the message arrived".into());
    }
    ("received", "delivered; the worker has not started on it yet".into())
}

/// The git log format [`parse_citing`] reads: each record starts with \x1e,
/// fields are \x1f-separated, and `--name-only` appends the files after the
/// last field.
pub(crate) const LOG_FORMAT: &str = "%x1e%H%x1f%ct%x1f%s%x1f%(trailers:key=Amux-Trace,valueonly,separator=%x2c)%x1f%(trailers:key=Amux-Conversation,valueonly,separator=%x2c)%x1f%(trailers:key=Amux-Session,valueonly,separator=%x2c)%x1f%B%x1f";

/// Commits from `git log --format=LOG_FORMAT --name-only` whose message cites
/// `MSG-<id>` exactly: `MSG-1659341` does not cite MSG-165934.
pub(crate) fn parse_citing(log: &str, id: i64) -> Vec<CitingCommit> {
    static MSG: std::sync::LazyLock<Option<regex::Regex>> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"MSG-(\d+)").ok());
    let mut out = Vec::new();
    let Some(msg_re) = MSG.as_ref() else { return out };
    for rec in log.split('\x1e') {
        let f: Vec<&str> = rec.split('\x1f').collect();
        if f.len() < 8 {
            continue;
        }
        // Only the Amux-Request trailer is a citation. A body that names a
        // message in prose ("MSG-165934's feature read as backlog") is
        // describing it, and was listed as landing it.
        let cites = f[6].lines().filter_map(|l| {
            let t = l.trim();
            t.get(..13).filter(|h| h.eq_ignore_ascii_case("amux-request:")).map(|_| &t[13..])
        }).any(|v| msg_re.captures_iter(v).any(|c| c[1].parse::<i64>().ok() == Some(id)));
        if !cites {
            continue;
        }
        let first = |s: &str| s.split(',').next().unwrap_or("").trim().to_string();
        out.push(CitingCommit {
            sha: f[0].trim().to_string(),
            ts: f[1].trim().parse().unwrap_or(0),
            subject: f[2].trim().to_string(),
            trace: first(f[3]),
            conversation: first(f[4]),
            session: first(f[5]),
            files: f[7].lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect(),
        });
    }
    out
}

/// Card log lines worth showing as progress: the newest `n`, with the day
/// they fall on, authorization noise dropped. The log is "`YYYY-MM-DD`" day
/// lines followed by "`HH:MM` text" lines.
pub(crate) fn progress_lines(log: &str, n: usize) -> Vec<Value> {
    let mut day = String::new();
    let mut all = Vec::new();
    for line in log.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix('`') else { continue };
        let Some((stamp, text)) = rest.split_once('`') else { continue };
        let text = text.trim();
        if text.is_empty() {
            if stamp.len() == 10 {
                day = stamp.to_string();
            }
            continue;
        }
        if text.starts_with("authz:") {
            continue;
        }
        all.push(json!({"day": day, "time": stamp, "text": text.chars().take(400).collect::<String>()}));
    }
    let skip = all.len().saturating_sub(n);
    all.into_iter().skip(skip).collect()
}

fn parse_id(raw: &str) -> Option<i64> {
    let t = raw.trim();
    let t = t.strip_prefix("MSG-").or_else(|| t.strip_prefix("msg-")).unwrap_or(t);
    t.parse().ok().filter(|n: &i64| *n > 0)
}

fn bad(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({"error": msg, "measured": false, "n_considered": 0}))).into_response()
}

/// GET /api/requests?card=ID: the messages linked to a card, newest first. A
/// message split into several cards is linked to their epic, so a child card
/// answers with its epic's messages when it has none of its own.
async fn list_for_card(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(card) = q.get("card").map(|c| c.trim().to_string()).filter(|c| !c.is_empty()) else {
        return bad(StatusCode::BAD_REQUEST, "card is required");
    };
    let c2 = card.clone();
    let rows = state.store.read_async(move |c| {
        let mut st = c.prepare(&format!(
            "SELECT id, ts, COALESCE(session,''), substr(COALESCE(text,''),1,300), {} FROM cmd_history WHERE card_id=?1 ORDER BY ts DESC LIMIT 50",
            super::history::sender_sql()
        ))?;
        let own: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM cmd_history WHERE card_id=?1)", [&c2], |r| r.get(0))?;
        let c2 = if own { c2 } else {
            c.query_row("SELECT epic FROM issues WHERE id=?1", [&c2], |r| r.get::<_, Option<String>>(0)).optional()?.flatten()
                .filter(|e| !e.is_empty()).unwrap_or(c2)
        };
        let rows = st.query_map([&c2], |r| Ok(json!({"id": r.get::<_, i64>(0)?, "msg": format!("MSG-{}", r.get::<_, i64>(0)?),
            "ts": r.get::<_, i64>(1)?, "session": r.get::<_, String>(2)?, "text": r.get::<_, String>(3)?,
            "sender": r.get::<_, Option<String>>(4)?})))?.flatten().collect::<Vec<_>>();
        Ok(rows)
    }).await;
    match rows {
        Ok(rows) => Json(json!({"measured": true, "n_considered": rows.len(), "card": card, "messages": rows})).into_response(),
        Err(e) => bad(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    }
}

/// What one message's row and card hold.
struct Row {
    session: String,
    ts: i64,
    text: String,
    sender: Option<String>,
    delivered: Option<String>,
    delivered_at: Option<i64>,
    card_id: Option<String>,
    trace_id: Option<String>,
}

/// The answers for one message, kept 30 s: the card detail polls while open.
static CACHE: std::sync::LazyLock<std::sync::Mutex<HashMap<i64, (std::time::Instant, Value)>>> =
    std::sync::LazyLock::new(Default::default);

/// `GET /api/requests/unreleased?worker=NAME`: commits of a worker's that are not on main,
/// what stopped them and what comes next. A worker reads its own; `amux unreleased` prints it.
async fn unreleased(headers: axum::http::HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let caller = headers.get("x-amux-session").and_then(|v| v.to_str().ok()).map(str::to_string);
    let worker = caller.or_else(|| q.get("worker").cloned()).filter(|w| !w.is_empty());
    let r = tokio::task::spawn_blocking(|| crate::runtime_jobs::release_keeper::read(&super::session_verbs::home())).await.unwrap_or_default();
    let rows: Vec<_> = r.workers.iter().filter(|u| worker.as_ref().is_none_or(|w| *w == u.worker)).collect();
    Json(json!({"worker": worker, "unreleased": rows, "measured": r.measured, "measured_at": r.measured_at, "n_considered": r.n_considered,
        "why_unmeasured": (!r.measured).then_some("no pass has finished since this server was installed (runtime job release-keeper)")})).into_response()
}

async fn one(State(state): State<AppState>, AxPath(raw): AxPath<String>) -> Response {
    let Some(id) = parse_id(&raw) else {
        return bad(StatusCode::BAD_REQUEST, "id is MSG-<number> or a number");
    };
    if let Some((at, v)) = CACHE.lock().ok().and_then(|c| c.get(&id).cloned()) {
        if at.elapsed() < std::time::Duration::from_secs(30) {
            let mut v = v;
            v["cached_age_s"] = json!(at.elapsed().as_secs());
            return Json(v).into_response();
        }
    }
    match build(&state, id).await {
        Ok(Some(v)) => {
            if let Ok(mut c) = CACHE.lock() {
                if c.len() > 500 {
                    c.clear();
                }
                c.insert(id, (std::time::Instant::now(), v.clone()));
            }
            Json(v).into_response()
        }
        Ok(None) => bad(StatusCode::NOT_FOUND, "no such message"),
        Err(e) => bad(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    }
}

/// The citing commits, whether each is live, the repo path and its web address.
type GitRead = (Vec<CitingCommit>, Vec<Option<bool>>, String, Option<String>);

async fn build(state: &AppState, id: i64) -> anyhow::Result<Option<Value>> {
    let row = state.store.read_async(move |c| {
        Ok(c.query_row(&format!(
            "SELECT COALESCE(session,''), COALESCE(ts,0), COALESCE(text,''), {}, COALESCE(submit_verdict, delivery), delivered_at, card_id FROM cmd_history WHERE id=?1",
            super::history::sender_sql()
        ), [id], |r| Ok(Row {
            session: r.get(0)?, ts: r.get(1)?, text: r.get(2)?, sender: r.get(3)?,
            delivered: r.get(4)?, delivered_at: r.get(5)?, card_id: r.get(6)?, trace_id: None,
        })).optional()?
        // trace_id exists only where tracing added it (api/trace.rs probes the
        // same way), so a database without it still answers.
        .map(|mut row| {
            row.trace_id = c.query_row("SELECT trace_id FROM cmd_history WHERE id=?1", [id], |r| r.get(0)).ok().flatten();
            row
        }))
    }).await?;
    let Some(row) = row else { return Ok(None) };
    let session = row.session.clone();
    let card_id = row.card_id.clone().filter(|c| !c.is_empty());
    let msg_s = row.ts as f64 / 1000.0;

    // The card, its other messages, the worker's lease and turn events.
    let (card, others, picked, last_event, next_ms, stop) = {
        let card_id = card_id.clone();
        let session = session.clone();
        let row_ts = row.ts;
        state.store.read_async(move |c| {
            let card = match &card_id {
                Some(cid) => c.query_row(
                    "SELECT id, title, status, COALESCE(session,''), COALESCE(log,''), evidence, ask_question, waiting_on, lease_owner, lease_heartbeat_at, lease_expires_at, archived, deleted FROM issues WHERE id=?1",
                    [cid], |r| Ok(json!({
                        "id": r.get::<_, String>(0)?, "title": r.get::<_, Option<String>>(1)?, "status": r.get::<_, Option<String>>(2)?,
                        "session": r.get::<_, String>(3)?, "log": r.get::<_, String>(4)?, "evidence": r.get::<_, Option<String>>(5)?,
                        "ask_question": r.get::<_, Option<String>>(6)?, "waiting_on": r.get::<_, Option<String>>(7)?,
                        "lease_owner": r.get::<_, Option<String>>(8)?, "lease_heartbeat_at": r.get::<_, Option<f64>>(9)?,
                        "lease_expires_at": r.get::<_, Option<f64>>(10)?, "archived": r.get::<_, Option<i64>>(11)?.unwrap_or(0) != 0,
                        "deleted": !matches!(r.get_ref(12)?, rusqlite::types::ValueRef::Null),
                    }))).optional()?,
                None => None,
            };
            let others: i64 = match &card_id {
                Some(cid) => c.query_row("SELECT COUNT(*) FROM cmd_history WHERE card_id=?1 AND id<>?2", rusqlite::params![cid, id], |r| r.get(0))?,
                None => 0,
            };
            let picked: Option<f64> = c.query_row(
                "SELECT ts FROM session_events WHERE session=?1 AND type='session.native_status' AND ts>=?2 \
                 AND json_extract(data,'$.event')='UserPromptSubmit' ORDER BY ts LIMIT 1",
                rusqlite::params![session, msg_s - 5.0], |r| r.get(0)).optional()?;
            let last: Option<(f64, String, Option<String>)> = c.query_row(
                "SELECT ts, COALESCE(json_extract(data,'$.event'),''), json_extract(data,'$.tool_name') FROM session_events \
                 WHERE session=?1 AND type='session.native_status' ORDER BY ts DESC LIMIT 1",
                [&session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            // The owner's next message to this worker bounds the message's own turn.
            let human = super::history::HUMAN_TYPES.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(",");
            let next_ms: Option<i64> = c.query_row(&format!(
                "SELECT ts FROM cmd_history WHERE session=?1 AND ts>?2 AND COALESCE(type,'') IN ({human}) AND {}='owner' ORDER BY ts LIMIT 1",
                super::history::sender_sql()), rusqlite::params![session, row_ts], |r| r.get(0)).optional()?;
            let stop: Option<f64> = match picked {
                Some(p) => c.query_row(
                    "SELECT ts FROM session_events WHERE session=?1 AND type='session.native_status' AND ts>?2 \
                     AND json_extract(data,'$.event')='Stop' ORDER BY ts LIMIT 1",
                    rusqlite::params![session, p], |r| r.get(0)).optional()?,
                None => None,
            };
            Ok((card, others, picked, last, next_ms, stop))
        }).await?
    };

    // requests-closed.json: a hand close, with an optional sha.
    let closed: Option<(String, Option<String>)> = std::fs::read_to_string(super::session_verbs::home().join("requests-closed.json")).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get(id.to_string()).cloned())
        .map(|c| (c["reason"].as_str().unwrap_or("").to_string(), c["sha"].as_str().map(str::to_string)));

    // Commits on origin/main that cite the message, the files they changed,
    // and which are in the running build.
    let sess = session.clone();
    let closed_sha = closed.as_ref().and_then(|c| c.1.clone());
    let since = (msg_s as i64 - 3600).max(0);
    let git = tokio::task::spawn_blocking(move || -> Result<GitRead, String> {
        let repo = super::sessions_legacy::worker_repo(&sess).ok_or_else(|| "the worker has no git checkout".to_string())?;
        let budget = super::sessions_legacy::TASK_GIT_BUDGET;
        let base = crate::base_ref::remote_of(&repo);
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(&repo).args(["log", &base, "--max-count=50", "--name-only"])
            .arg(format!("--format={LOG_FORMAT}"))
            .arg(format!("--grep=MSG-{id}"))
            .arg(format!("--since=@{since}"))
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let out = super::sessions_legacy::run_bounded_output(cmd, budget, "request-status")
            .filter(|o| o.status.success())
            .ok_or_else(|| format!("git log did not finish within {}s", budget.as_secs()))?;
        let mut commits = parse_citing(&String::from_utf8_lossy(&out.stdout), id);
        // A hand close that names a sha on origin/main counts as its commit.
        if let Some(sha) = closed_sha.filter(|s| !commits.iter().any(|c| c.sha.starts_with(s.as_str()))) {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&repo).args(["log", "-1", "--name-only"]).arg(format!("--format={LOG_FORMAT}")).arg(&sha)
                .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
            let mut anc = std::process::Command::new("git");
            anc.arg("-C").arg(&repo).args(["merge-base", "--is-ancestor", &sha, &base])
                .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            if super::sessions_legacy::run_bounded_output(anc, budget, "request-status").is_some_and(|o| o.status.success()) {
                if let Some(o) = super::sessions_legacy::run_bounded_output(cmd, budget, "request-status") {
                    let text = String::from_utf8_lossy(&o.stdout);
                    // The closed sha need not cite the message; take its record as is.
                    for rec in text.split('\x1e') {
                        let f: Vec<&str> = rec.split('\x1f').collect();
                        if f.len() >= 8 {
                            commits.push(CitingCommit { sha: f[0].trim().into(), ts: f[1].trim().parse().unwrap_or(0), subject: f[2].trim().into(),
                                trace: f[3].trim().into(), conversation: f[4].trim().into(), session: f[5].trim().into(),
                                files: f[7].lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect() });
                        }
                    }
                }
            }
        }
        let build = crate::activation::served().full.trim().to_string();
        let deploys = repo.join("crates").join("amux-server").is_dir() && !build.is_empty();
        let live = commits.iter().map(|c| {
            if !deploys {
                return None;
            }
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&repo).args(["merge-base", "--is-ancestor", &c.sha, &build])
                .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            super::sessions_legacy::run_bounded_output(cmd, budget, "request-status").map(|o| o.status.success())
        }).collect();
        let remote = {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&repo).args(["remote", "get-url", "origin"])
                .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
            super::sessions_legacy::run_bounded_output(cmd, budget, "request-status")
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .and_then(|u| web_url(&u))
        };
        Ok((commits, live, repo.display().to_string(), remote))
    }).await.unwrap_or_else(|e| Err(e.to_string()));

    let (commits, live, repo, remote, git_why) = match git {
        Ok((c, l, r, u)) => (c, l, Some(r), u, None),
        Err(e) => {
            tracing::info!(target: "amux::requests", message_id = id, session = %session, error = %e, measured = false,
                verdict = "request_status_commits_unmeasured", "a request's citing commits could not be read");
            (vec![], vec![], None, None, Some(e))
        }
    };

    let card_v = card.clone().unwrap_or(Value::Null);
    let lease_mine = card.as_ref().is_some_and(|c| {
        c["lease_owner"].as_str() == Some(session.as_str())
            && c["lease_expires_at"].as_f64().is_some_and(|t| t > chrono::Utc::now().timestamp() as f64)
    });
    let card_status = card.as_ref().and_then(|c| c["status"].as_str().map(str::to_string));
    let facts = Facts {
        closed: closed.as_ref().map(|c| c.0.clone()),
        commits_live: live.clone(),
        card_status: card_status.clone(),
        card_evidence: card.as_ref().and_then(|c| c["evidence"].as_str().map(str::to_string)),
        card_waiting_on_owner: card_status.as_deref() == Some("needsyou"),
        picked_up: picked.is_some(),
        worker_on_card: lease_mine,
        worker_waiting: worker_waiting(picked, last_event.as_ref().map(|(at, ev, _)| (*at, ev.as_str()))),
        answered: super::sessions_legacy::is_question(&row.text)
            && stop.is_some_and(|st| next_ms.is_none_or(|n| st < n as f64 / 1000.0)),
    };
    let (state_name, state_why) = derive_state(&facts);

    let progress = card.as_ref().map(|c| progress_lines(c["log"].as_str().unwrap_or(""), 8)).unwrap_or_default();
    let mut files: Vec<String> = commits.iter().flat_map(|c| c.files.iter().cloned()).collect();
    files.sort();
    files.dedup();
    let commits_json: Vec<Value> = commits.iter().zip(live.iter().chain(std::iter::repeat(&None))).map(|(c, l)| json!({
        "sha": c.sha, "short": c.sha.chars().take(9).collect::<String>(), "ts": c.ts, "subject": c.subject,
        "on_main": true, "live": l, "session": c.session, "trace": (!c.trace.is_empty()).then_some(&c.trace),
        "conversation": (!c.conversation.is_empty()).then_some(&c.conversation), "files": c.files,
        "url": remote.as_ref().map(|u| format!("{u}/commit/{}", c.sha)),
    })).collect();

    // Timeline: what happened, in order. Each step carries its time in unix seconds.
    let mut timeline = vec![json!({"at": msg_s, "what": "sent", "text": format!("Sent to {session}")})];
    if let Some(at) = row.delivered_at {
        timeline.push(json!({"at": at as f64 / 1000.0, "what": "delivered", "text": row.delivered.clone().unwrap_or_else(|| "delivered".into())}));
    }
    if let Some(at) = picked {
        timeline.push(json!({"at": at, "what": "picked_up", "text": "The worker started a turn"}));
    }
    if let Some(at) = stop {
        timeline.push(json!({"at": at, "what": "turn_ended", "text": "The worker's turn ended"}));
    }
    for c in &commits {
        timeline.push(json!({"at": c.ts as f64, "what": "landed", "text": format!("{} {}", c.sha.chars().take(9).collect::<String>(), c.subject)}));
    }
    timeline.sort_by(|a, b| a["at"].as_f64().partial_cmp(&b["at"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));

    let activity = if lease_mine || matches!(card_status.as_deref(), Some("doing" | "review")) {
        match &last_event {
            Some((at, ev, tool)) => json!({"measured": true, "on_this_card": true, "how": if lease_mine { "lease" } else { "card status" },
                "last_event": ev, "tool": tool, "at": at,
                "lease_heartbeat_at": card_v["lease_heartbeat_at"]}),
            None => json!({"measured": false, "on_this_card": true, "why_unmeasured": "the worker has reported no turn events"}),
        }
    } else {
        json!({"measured": true, "on_this_card": false, "note": "shown only while the worker is on this card"})
    };

    let conversation = commits.iter().find_map(|c| (!c.conversation.is_empty()).then(|| c.conversation.clone()));
    let links = json!({
        "messages": format!("MSG-{id}"),
        "worker": session,
        "trace": row.trace_id.as_ref().map(|t| format!("/api/trace/{t}")),
        "commit_traces": commits.iter().filter(|c| !c.trace.is_empty()).map(|c| format!("/api/trace/{}", c.trace)).collect::<Vec<_>>(),
        "conversation": conversation,
        "transcript_path": conversation.as_deref().and_then(super::sessions_legacy::transcript_for).map(|p| p.display().to_string()),
    });
    let card_out = card.as_ref().map(|c| json!({
        "id": c["id"], "title": c["title"], "status": c["status"], "session": c["session"], "archived": c["archived"],
        "evidence": c["evidence"], "ask_question": c["ask_question"], "other_messages": others,
    }));
    Ok(Some(json!({
        "measured": true,
        "n_considered": 1 + commits_json.len(),
        "id": id, "msg": format!("MSG-{id}"),
        "message": {"text": row.text, "sender": row.sender, "ts": row.ts, "session": row.session, "delivered": row.delivered},
        "card": card_out,
        "card_measured": true,
        "card_note": if card_id.is_none() { Some("no card is linked to this message") } else { None },
        "state": state_name, "state_why": state_why,
        "closed": closed.as_ref().map(|c| json!({"reason": c.0, "sha": c.1})),
        "commits": commits_json,
        "commits_measured": git_why.is_none(),
        "commits_why_unmeasured": git_why,
        "commits_note": "commits on origin/main of the worker's repo whose message cites this MSG id, from an hour before it was sent",
        "repo": repo,
        "files": files,
        "progress": progress,
        "progress_measured": card.is_some(),
        "activity": activity,
        "timeline": timeline,
        "links": links,
        "derived": "no model call; read from cmd_history, the card, turn events and git",
    })))
}

/// Whether the worker's newest hook report, made after it picked the message
/// up, is a wait for a person.
pub(crate) fn worker_waiting(picked: Option<f64>, last: Option<(f64, &str)>) -> bool {
    match (picked, last) {
        (Some(p), Some((at, ev))) => at >= p && WAITING_EVENTS.contains(&ev),
        _ => false,
    }
}

/// One of a worker's requests, as the hourly rollup sees it.
#[derive(Debug, Clone, Default)]
pub(crate) struct RollupItem {
    pub id: i64,
    pub text: String,
    /// The ledger's status (`amux requests`): open, on-main, live, answered, closed.
    pub ledger: String,
    pub card: Option<String>,
    pub card_status: Option<String>,
    pub ask: Option<String>,
    pub picked_up: bool,
    pub worker_waiting: bool,
}

/// moving, waiting or done, and what it waits on.
pub(crate) fn rollup_bucket(r: &RollupItem) -> (&'static str, String) {
    match r.ledger.as_str() {
        "live" => return ("done", "live".into()),
        "on-main" => return ("done", "on main".into()),
        "answered" => return ("done", "answered".into()),
        "closed" => return ("done", "closed".into()),
        _ => {}
    }
    match r.card_status.as_deref() {
        Some(s @ ("done" | "verified" | "discarded")) => return ("done", format!("card {s}")),
        Some("needsyou") => {
            let ask = r.ask.as_deref().map(str::trim).filter(|a| !a.is_empty()).unwrap_or("a decision");
            return ("waiting", format!("you: {}", ask.chars().take(140).collect::<String>()));
        }
        _ => {}
    }
    if r.worker_waiting {
        return ("waiting", "you: the worker is waiting for input".into());
    }
    if matches!(r.card_status.as_deref(), Some("doing" | "review")) || r.picked_up {
        let how = if r.card_status.as_deref() == Some("review") { "in review" } else { "being worked" };
        return ("moving", how.into());
    }
    ("waiting", "the worker: not started".into())
}

/// The summary of one worker's requests, every line stamped with when it was
/// measured. Open lines first (waiting, then moving), then the newest done.
pub(crate) fn rollup_summary(session: &str, items: &[RollupItem], measured_at: i64) -> Value {
    let mut lines: Vec<(u8, Value)> = items.iter().map(|r| {
        let (bucket, on) = rollup_bucket(r);
        let rank = match bucket { "waiting" => 0, "moving" => 1, _ => 2 };
        (rank, json!({"msg": format!("MSG-{}", r.id), "bucket": bucket, "on": on, "card": r.card,
            "text": r.text.chars().take(160).collect::<String>(), "measured_at": measured_at}))
    }).collect();
    let count = |b: &str| lines.iter().filter(|(_, l)| l["bucket"] == b).count();
    let counts = json!({"moving": count("moving"), "waiting": count("waiting"), "done": count("done")});
    lines.sort_by_key(|(rank, _)| *rank);
    let mut done_kept = 0;
    let lines: Vec<Value> = lines.into_iter().filter(|(rank, _)| {
        if *rank < 2 { return true; }
        done_kept += 1;
        done_kept <= 5
    }).map(|(_, l)| l).collect();
    json!({"measured": true, "n_considered": items.len(), "session": session, "measured_at": measured_at,
        "counts": counts, "lines": lines, "window_days": ROLLUP_DAYS,
        "derived": "the request ledger (amux requests) plus each request's card and the worker's hook reports; no model call"})
}

/// The ledger window the rollup reads.
pub(crate) const ROLLUP_DAYS: f64 = 7.0;

fn rollup_path() -> std::path::PathBuf {
    super::session_verbs::home().join("request-rollups.json")
}

fn rollups_read() -> serde_json::Map<String, Value> {
    std::fs::read_to_string(rollup_path()).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Roll one worker's requests up from the ledger, its cards and its hook reports.
pub(crate) async fn rollup_worker(state: &AppState, session: &str) -> Option<Value> {
    let ledger = super::sessions_legacy::owner_requests_now(state.clone(), session.to_string(), ROLLUP_DAYS).await?;
    if ledger["measured"] != json!(true) {
        return None;
    }
    let rows: Vec<(i64, String, String)> = ledger["requests"].as_array().into_iter().flatten().filter_map(|r| {
        let id = r["id"].as_str().and_then(parse_id)?;
        Some((id, r["status"].as_str().unwrap_or("open").to_string(), r["text"].as_str().unwrap_or("").to_string()))
    }).collect();
    let who = session.to_string();
    let items = state.store.read_async(move |c| {
        let last: Option<(f64, String)> = c.query_row(
            "SELECT ts, COALESCE(json_extract(data,'$.event'),'') FROM session_events WHERE session=?1 AND type='session.native_status' ORDER BY ts DESC LIMIT 1",
            [&who], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let mut out = Vec::new();
        let mut newest_open: Option<usize> = None;
        for (id, ledger, text) in rows {
            let mut item = RollupItem { id, text, ledger: ledger.clone(), ..Default::default() };
            if ledger == "open" {
                let (ts, card): (i64, Option<String>) = c.query_row("SELECT COALESCE(ts,0), card_id FROM cmd_history WHERE id=?1", [id],
                    |r| Ok((r.get(0)?, r.get(1)?))).optional()?.unwrap_or((0, None));
                if let Some(cid) = card.filter(|c| !c.is_empty()) {
                    let (st, ask): (Option<String>, Option<String>) = c.query_row("SELECT status, ask_question FROM issues WHERE id=?1", [&cid],
                        |r| Ok((r.get(0)?, r.get(1)?))).optional()?.unwrap_or((None, None));
                    item.card = Some(cid);
                    item.card_status = st;
                    item.ask = ask;
                }
                let picked: Option<f64> = c.query_row(
                    "SELECT ts FROM session_events WHERE session=?1 AND type='session.native_status' AND ts>=?2 \
                     AND json_extract(data,'$.event')='UserPromptSubmit' ORDER BY ts LIMIT 1",
                    rusqlite::params![who, ts as f64 / 1000.0 - 5.0], |r| r.get(0)).optional()?;
                item.picked_up = picked.is_some();
                if item.picked_up && newest_open.is_none() {
                    // The ledger lists newest first; a wait belongs to the newest picked-up request.
                    item.worker_waiting = worker_waiting(picked, last.as_ref().map(|(at, ev)| (*at, ev.as_str())));
                    newest_open = Some(out.len());
                }
            }
            out.push(item);
        }
        Ok(out)
    }).await.ok()?;
    Some(rollup_summary(session, &items, chrono::Utc::now().timestamp()))
}

/// One pass of the hourly rollup: every worker whose board is on and whose
/// summary is older than `every_s`. The file is rewritten whole by rename, so
/// a reader never sees half of it.
pub(crate) async fn rollup_pass(state: &AppState, every_s: i64) -> (usize, usize) {
    let home = super::session_verbs::home();
    let drain = crate::environment::process(crate::runtime_jobs::board_drive::DISPATCH_BACKLOG_KEY);
    let mut all = rollups_read();
    let now = chrono::Utc::now().timestamp();
    let mut considered = 0;
    let mut written = 0;
    for e in std::fs::read_dir(home.join("sessions")).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("env") {
            continue;
        }
        let Some(name) = p.file_stem().and_then(|s| s.to_str()).map(String::from) else { continue };
        let env = super::session_verbs::EnvFile::load(&p);
        if super::session_verbs::env_flag_on(env.get("CC_ARCHIVED"))
            || super::board_lifecycle::board_unused_in(&home, &name, drain.as_deref()) {
            continue;
        }
        considered += 1;
        let fresh = all.get(&name).and_then(|v| v["measured_at"].as_i64()).is_some_and(|t| now - t < every_s);
        if fresh {
            continue;
        }
        if let Some(v) = rollup_worker(state, &name).await {
            all.insert(name, v);
            written += 1;
        }
    }
    let tmp = rollup_path().with_extension("json.tmp");
    if written > 0 {
        let ok = std::fs::write(&tmp, Value::Object(all).to_string()).and_then(|_| std::fs::rename(&tmp, rollup_path()));
        if let Err(e) = ok {
            tracing::warn!(target: "amux::requests", error = %e, measured = true, n_considered = considered,
                verdict = "request_rollup_write_failed", "the request rollups could not be written");
        }
    }
    (considered, written)
}

/// GET /api/requests/rollup?session=X or ?sessions=a,b: the stored hourly
/// summaries. A worker with none says so: its board is off, it has no
/// requests in the window, or the job has not reached it yet.
async fn rollup_read(Query(q): Query<HashMap<String, String>>) -> Response {
    let names: Vec<String> = q.get("sessions").or_else(|| q.get("session")).map(|s| s.split(',').map(str::trim)
        .filter(|n| !n.is_empty()).take(500).map(str::to_string).collect()).unwrap_or_default();
    if names.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "session or sessions is required");
    }
    let all = rollups_read();
    let mut by = serde_json::Map::new();
    for n in &names {
        by.insert(n.clone(), all.get(n).cloned().unwrap_or_else(|| json!({"measured": false, "n_considered": 0,
            "why_unmeasured": "no rollup yet: the worker's board is off, or the hourly job has not reached it"})));
    }
    Json(json!({"measured": true, "n_considered": names.len(), "by": by,
        "cadence": "hourly, runtime job request-rollup"})).into_response()
}

/// A remote's web address: `git@github.com:o/r.git` and
/// `https://x@github.com/o/r.git` both read `https://github.com/o/r`.
pub(crate) fn web_url(remote: &str) -> Option<String> {
    let r = remote.trim().trim_end_matches(".git");
    if let Some(rest) = r.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        return Some(format!("https://{host}/{path}"));
    }
    let rest = r.strip_prefix("https://").or_else(|| r.strip_prefix("http://"))?;
    let rest = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    Some(format!("https://{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts::default()
    }

    #[test]
    fn a_message_moves_from_received_to_working_to_landed_to_live() {
        let mut f = facts();
        assert_eq!(derive_state(&f).0, "received");
        f.picked_up = true;
        assert_eq!(derive_state(&f).0, "working");
        f.card_status = Some("needsyou".into());
        f.card_waiting_on_owner = true;
        assert_eq!(derive_state(&f).0, "waiting_on_owner");
        f.commits_live = vec![Some(false)];
        assert_eq!(derive_state(&f).0, "landed");
        f.commits_live = vec![Some(false), Some(true)];
        assert_eq!(derive_state(&f).0, "live");
        f.commits_live = vec![None];
        let (s, why) = derive_state(&f);
        assert_eq!(s, "landed");
        assert!(why.contains("not known"), "{why}");
    }

    #[test]
    fn a_commit_outranks_a_backlog_card_and_a_close_outranks_the_card() {
        // MSG-165934: its card read backlog while its commit was on main.
        let mut f = facts();
        f.card_status = Some("backlog".into());
        f.commits_live = vec![Some(true)];
        assert_eq!(derive_state(&f).0, "live");
        let mut f = facts();
        f.card_status = Some("doing".into());
        f.closed = Some("not work: a question".into());
        assert_eq!(derive_state(&f), ("closed", "not work: a question".to_string()));
        let mut f = facts();
        f.card_status = Some("done".into());
        f.card_evidence = Some("answered in Messages".into());
        assert_eq!(derive_state(&f).0, "closed");
        let mut f = facts();
        f.card_status = Some("doing".into());
        assert_eq!(derive_state(&f).0, "working");
        let mut f = facts();
        f.worker_on_card = true;
        assert_eq!(derive_state(&f).0, "working");
    }

    #[test]
    fn a_commit_matches_only_its_exact_message_id() {
        let rec = |sha: &str, body: &str, files: &str| format!("\x1e{sha}\x1f1700000000\x1fsubj {sha}\x1ftr1\x1fconv1\x1fw1\x1f{body}\x1f\n{files}\n");
        let log = rec("aaa", "feat: x\n\nAmux-Request: MSG-165934\n", "src/a.rs\nsrc/b.rs")
            + &rec("bbb", "fix: y\n\nAmux-Request: MSG-1659341\n", "src/c.rs")
            + &rec("ccc", "fix: z\n\nAmux-Request: MSG-1, MSG-165934\n", "")
            + &rec("ddd", "fix: w\n\nMSG-165934's feature read as a backlog card.\n\nAmux-Request: MSG-2\n", "");
        let got = parse_citing(&log, 165934);
        assert_eq!(got.iter().map(|c| c.sha.as_str()).collect::<Vec<_>>(), vec!["aaa", "ccc"], "a prose mention is not a citation");
        assert_eq!(got[0].files, vec!["src/a.rs", "src/b.rs"]);
        assert_eq!(got[0].trace, "tr1");
        assert_eq!(got[0].conversation, "conv1");
        assert_eq!(got[0].ts, 1700000000);
        assert!(parse_citing(&log, 16593).is_empty());
    }

    #[test]
    fn progress_keeps_the_newest_lines_with_their_day_and_drops_authz() {
        let log = "`2026-12-23`\n`20:55` command MSG-1: create (x)\n`2026-12-24`\n`07:12` authz: card=silent\n`07:13` amux: todo -> doing\n`08:00` STATUS: half done\n";
        let p = progress_lines(log, 2);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0]["text"], "amux: todo -> doing");
        assert_eq!(p[0]["day"], "2026-12-24");
        assert_eq!(p[1]["time"], "08:00");
    }

    #[test]
    fn a_board_off_message_gets_its_state_from_hook_reports() {
        // No card at all: what the hooks report still moves the state.
        let mut f = facts();
        f.picked_up = true;
        assert_eq!(derive_state(&f).0, "working");
        f.worker_waiting = true;
        assert_eq!(derive_state(&f).0, "waiting_on_owner");
        let mut f = facts();
        f.picked_up = true;
        f.answered = true;
        assert_eq!(derive_state(&f).0, "closed");
        assert!(worker_waiting(Some(10.0), Some((11.0, "Notification"))));
        assert!(!worker_waiting(Some(10.0), Some((9.0, "Notification"))), "a wait from before the pickup is not this message's");
        assert!(!worker_waiting(Some(10.0), Some((11.0, "PostToolUse"))));
        assert!(!worker_waiting(None, Some((11.0, "Notification"))));
    }

    #[test]
    fn the_rollup_sorts_requests_into_moving_waiting_and_done() {
        let item = |id: i64, ledger: &str, card: Option<&str>, picked: bool| RollupItem {
            id, text: format!("req {id}"), ledger: ledger.into(), card_status: card.map(str::to_string), picked_up: picked, ..Default::default()
        };
        let mut needs = item(4, "open", Some("needsyou"), true);
        needs.ask = Some("which account?".into());
        let mut waiting = item(6, "open", None, true);
        waiting.worker_waiting = true;
        let items = vec![
            item(1, "live", None, true), item(2, "open", Some("doing"), false), item(3, "open", Some("todo"), false),
            needs, item(5, "open", Some("done"), true), waiting, item(7, "open", None, true),
        ];
        let v = rollup_summary("w", &items, 1_700_000_000);
        assert_eq!(v["counts"], json!({"moving": 2, "waiting": 3, "done": 2}));
        let lines = v["lines"].as_array().unwrap();
        assert_eq!(lines[0]["bucket"], "waiting", "waiting comes first");
        assert!(lines.iter().any(|l| l["on"] == "you: which account?"));
        assert!(lines.iter().any(|l| l["on"] == "the worker: not started"));
        assert!(lines.iter().all(|l| l["measured_at"] == 1_700_000_000), "every line says when it was measured");
        let many: Vec<RollupItem> = (0..9).map(|i| item(i, "on-main", None, true)).collect();
        assert_eq!(rollup_summary("w", &many, 0)["lines"].as_array().unwrap().len(), 5, "done lines are capped");
    }

    /// The live read once named a column cmd_history does not have
    /// (`delivered`), so every request read answered 503. Run the real query
    /// path against a real database.
    #[tokio::test]
    async fn the_request_read_runs_against_the_real_schema() {
        let temp = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(crate::db::Store::open(&temp.path().join("req.db")).unwrap());
        db.write_async(|c| {
            c.execute("INSERT INTO cmd_history(id,session,text,type,ts,card_id,delivery,delivered_at) VALUES (7,'w','fix the thing','user',1000,'W-1','direct',2000)", [])?;
            c.execute("INSERT INTO issues(id,title,status,session,created,updated,log) VALUES ('W-1','fix the thing','doing','w',1,1,'`2026-12-24`\n`10:00` w: todo -> doing\n')", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let state = AppState {
            store: db,
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let v = build(&state, 7).await.unwrap().expect("the message exists");
        assert_eq!(v["state"], "working", "{v}");
        assert_eq!(v["card"]["id"], "W-1");
        assert_eq!(v["message"]["delivered"], "direct");
        assert_eq!(v["progress"][0]["text"], "w: todo -> doing");
        assert_eq!(v["commits_measured"], false, "no checkout, so commits say they were not read");
        assert!(build(&state, 8).await.unwrap().is_none());
    }

    #[test]
    fn ids_and_remotes_parse() {
        assert_eq!(parse_id("MSG-12"), Some(12));
        assert_eq!(parse_id("12"), Some(12));
        assert_eq!(parse_id("MSG-x"), None);
        assert_eq!(web_url("git@github.com:o/r.git").as_deref(), Some("https://github.com/o/r"));
        assert_eq!(web_url("https://tok@github.com/o/r.git").as_deref(), Some("https://github.com/o/r"));
    }
}
