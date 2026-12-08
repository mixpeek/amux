//! /api/velocity — where each worker's time goes, what wastes it, and what a
//! task is likely to cost, from the worker's own history.
//!
//! The reader is the worker first (Ethan, 2026-10-30: "more metrics for a
//! worker to be able to overcome its own bottlenecks ... figure out where
//! there's waste and automatically improve"), the owner second. Everything is
//! computed from `task_episodes` (one row per attempt at a card: worker,
//! start, end, outcome, reason) and `token_ledger` (tokens and cost per
//! turn, attributed to a card when known). No model call, so it is cheap
//! enough to compute on every read and it updates as each worker works.
//!
//! Waste is split by who can fix it. A release the harness made because the
//! lane was at its usage limit is amux's; a card the worker parked itself is
//! the worker's; a card parked on an unresolved dependency is the board's;
//! waiting in review or for input is the owner's. Measured 2026-10-30 over
//! 30 days: 248 attempts were auto-claim releases on lanes at their usage
//! limit, and tubescience-parity spent 19.2 h on attempts it parked against
//! 10.2 h on attempts it finished.
//!
//! - `GET /api/velocity?days=30` — every worker with enough attempts, most
//!   wasted hours first.
//! - `GET /api/velocity/{worker}?days=30&card=ID` — one worker: throughput,
//!   time by category, waste by owner with example cards, the top bottleneck,
//!   and (with `card`) an estimate for that card from the worker's similar
//!   finished cards, falling back to all its finished cards, then the fleet's.
//!   Every estimate says its basis and how many cards it rests on.
//! - `GET /api/velocity/{worker}/projection?include=backlog` — when the
//!   worker's open cards land: the one in doing, then todo in board order
//!   (and backlog with include=backlog), each estimated as above, ordered so a
//!   card follows the queued cards it depends on. Two answers: work time (the
//!   estimates summed, scaled by how the worker's past cards compared with
//!   their own estimates) and calendar time at the worker's recent pace. A
//!   dependency outside the queue that is not done is named, not dated.
//!
//! The fleet answer also carries `goals`: each worker with a goal checker,
//! its number now, an hour ago, at the start of today and its peak, from
//! `goal_samples`. The same trend reaches the worker as "# Your goal".

use super::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(fleet))
        .route("/optimize", get(optimize_handler))
        .route("/{worker}", get(worker))
        .route("/{worker}/projection", get(projection))
}

#[derive(Deserialize, Default)]
pub struct Q {
    days: Option<f64>,
    card: Option<String>,
    include: Option<String>,
}

/// Workers with fewer attempts than this are left out of the fleet view.
const MIN_ATTEMPTS: usize = 5;
/// An estimate from similar cards needs at least this many.
const MIN_SIMILAR: usize = 3;
/// Title similarity (Jaccard over words) that counts as similar.
const SIMILAR: f64 = 0.2;

#[derive(Clone, Debug)]
pub(crate) struct Attempt {
    pub card: String,
    pub worker: String,
    pub started_at: i64,
    pub ended_at: i64,
    pub outcome: String,
    pub reason: String,
    /// What the card said it waited on when the attempt closed (or, for an
    /// attempt recorded before that was captured, the card's fields now).
    pub waiting: String,
}

/// What an attempt's time went to, and who can fix it.
pub(crate) fn category(a: &Attempt) -> (&'static str, &'static str) {
    let r = a.reason.trim();
    match a.outcome.as_str() {
        "done" => ("finished", ""),
        "review" => ("review", "owner"),
        "needs_input" => ("needs_input", "owner"),
        _ if r.starts_with("auto-claim released") => ("harness_claim_release", "amux"),
        _ if r.starts_with("Auto-reclaimed: lease expired") => ("lease_expired", "worker"),
        _ if r.starts_with("Auto-parked from Doing") => ("blocked", "board"),
        "parked" | "released" | "discarded" if !a.waiting.trim().is_empty() => ("parked_waiting", "dependency"),
        "parked" | "released" | "discarded" => ("parked_no_reason", "worker"),
        _ => ("abandoned", "worker"),
    }
}

/// What each category means, for the reader who has to act on it.
fn advice(kind: &str) -> &'static str {
    match kind {
        "harness_claim_release" => "amux claimed cards it could not deliver (the lane was held, usually at its usage limit); amux should not claim for a held lane",
        "lease_expired" => "cards were held while the worker sat idle or was not running, until amux reclaimed them; release a card before going idle",
        "blocked" => "cards were started before their dependencies were done; pick cards whose depends_on are done",
        "parked_waiting" => "attempts parked on something the card names (another card, a build, a person); the reasons below say what, and clearing them is where this time comes back",
        "parked_no_reason" => "attempts the worker set aside without saying what it waits on; say it on the card when parking, and split cards that are too big",
        "abandoned" => "attempts that ended without an outcome",
        "needs_input" => "time waiting on the owner; batch questions and keep working on another card meanwhile",
        "review" => "time waiting in review",
        _ => "",
    }
}

fn words(s: &str) -> BTreeSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .map(|w| w.to_lowercase())
        .collect()
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(b).count() as f64 / a.union(b).count() as f64
}

/// The q-quantile (0..1) of sorted values, nearest rank.
fn quantile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let i = ((sorted.len() as f64 - 1.0) * q).round() as usize;
    sorted.get(i.min(sorted.len() - 1)).copied()
}

fn spread(mut v: Vec<f64>) -> Value {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    json!({"p25": quantile(&v, 0.25), "p50": quantile(&v, 0.5), "p75": quantile(&v, 0.75), "n": v.len()})
}

/// Minutes and tokens per finished card: one card's attempts summed.
pub(crate) struct DoneCard {
    pub card: String,
    pub minutes: f64,
    pub tokens: Option<f64>,
}

pub(crate) fn done_cards(attempts: &[Attempt], tokens: &HashMap<String, f64>) -> Vec<DoneCard> {
    let mut minutes: BTreeMap<&str, f64> = BTreeMap::new();
    let mut finished: BTreeSet<&str> = BTreeSet::new();
    for a in attempts {
        *minutes.entry(&a.card).or_default() += (a.ended_at - a.started_at).max(0) as f64 / 60.0;
        if a.outcome == "done" {
            finished.insert(&a.card);
        }
    }
    finished
        .into_iter()
        .map(|c| DoneCard { card: c.to_string(), minutes: minutes[c], tokens: tokens.get(c).copied() })
        .collect()
}

/// An estimate for a card with `title`, from `own` (the worker's finished
/// cards) and `fleet`, saying which it rests on.
pub(crate) fn estimate(title: &str, own: &[DoneCard], fleet: &[DoneCard], titles: &HashMap<String, String>) -> Value {
    let want = words(title);
    let mut scored: Vec<(f64, &DoneCard)> = own
        .iter()
        .map(|d| (jaccard(&want, &words(titles.get(&d.card).map(String::as_str).unwrap_or(""))), d))
        .filter(|(s, _)| *s >= SIMILAR)
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let (basis, set): (&str, Vec<&DoneCard>) = if scored.len() >= MIN_SIMILAR {
        ("similar cards this worker finished", scored.iter().take(10).map(|(_, d)| *d).collect())
    } else if own.len() >= MIN_SIMILAR {
        ("all cards this worker finished", own.iter().collect())
    } else {
        ("cards the whole fleet finished", fleet.iter().collect())
    };
    json!({
        "basis": basis,
        "n": set.len(),
        "minutes": spread(set.iter().map(|d| d.minutes).collect()),
        "tokens": spread(set.iter().filter_map(|d| d.tokens).collect()),
        "examples": set.iter().take(3).map(|d| d.card.clone()).collect::<Vec<_>>(),
    })
}

/// One worker's breakdown over its attempts in the window.
pub(crate) fn summarize(worker: &str, attempts: &[Attempt], tokens: &HashMap<String, f64>, days: f64) -> Value {
    let mine: Vec<&Attempt> = attempts.iter().filter(|a| a.worker == worker).collect();
    let mut by: BTreeMap<&str, (usize, f64, &str, Vec<String>)> = BTreeMap::new();
    let mut waits: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    let mut per_card: BTreeMap<&str, usize> = BTreeMap::new();
    let mut total_h = 0.0;
    for a in &mine {
        let h = (a.ended_at - a.started_at).max(0) as f64 / 3600.0;
        total_h += h;
        let (kind, owner) = category(a);
        let e = by.entry(kind).or_insert((0, 0.0, owner, Vec::new()));
        e.0 += 1;
        e.1 += h;
        if e.3.len() < 3 && !e.3.contains(&a.card) {
            e.3.push(a.card.clone());
        }
        *per_card.entry(&a.card).or_default() += 1;
        if kind == "parked_waiting" {
            let w: String = a.waiting.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
            let e = waits.entry(w).or_default();
            e.0 += 1;
            e.1 += h;
        }
    }
    let mut waited_on: Vec<(String, (usize, f64))> = waits.into_iter().collect();
    waited_on.sort_by(|a, b| b.1 .1.partial_cmp(&a.1 .1).unwrap_or(std::cmp::Ordering::Equal));
    let owned: Vec<Attempt> = mine.iter().map(|a| (*a).clone()).collect();
    let done = done_cards(&owned, tokens);
    let rework: usize = per_card.values().map(|n| n.saturating_sub(1)).sum();
    let waste: Vec<Value> = by
        .iter()
        .filter(|(k, _)| **k != "finished")
        .map(|(k, (n, h, owner, ex))| json!({"kind": k, "owner": owner, "attempts": n, "hours": (h * 10.0).round() / 10.0,
            "share_of_time": if total_h > 0.0 { ((h / total_h) * 100.0).round() } else { 0.0 }, "examples": ex, "what_it_means": advice(k)}))
        .collect();
    // The bottleneck is the waste that cost the most time; a category that
    // costs no time but happens a lot (claim releases) leads only by count.
    let top = waste
        .iter()
        .max_by(|a, b| {
            let key = |v: &Value| (v["hours"].as_f64().unwrap_or(0.0), v["attempts"].as_u64().unwrap_or(0));
            key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal)
        })
        .cloned();
    let finished_h = by.get("finished").map(|e| e.1).unwrap_or(0.0);
    json!({
        "worker": worker,
        "window_days": days,
        "measured": true,
        "n_considered": mine.len(),
        "attempts": mine.len(),
        "cards": per_card.len(),
        "finished_cards": done.len(),
        "finished_per_day": if days > 0.0 { ((done.len() as f64 / days) * 100.0).round() / 100.0 } else { 0.0 },
        "hours": {"total": (total_h * 10.0).round() / 10.0, "finished": (finished_h * 10.0).round() / 10.0},
        "finished_share_of_time": if total_h > 0.0 { ((finished_h / total_h) * 100.0).round() } else { 0.0 },
        "rework_attempts": rework,
        "attempts_per_card": if per_card.is_empty() { 0.0 } else { ((mine.len() as f64 / per_card.len() as f64) * 100.0).round() / 100.0 },
        "per_finished_card": {"minutes": spread(done.iter().map(|d| d.minutes).collect()),
                              "tokens": spread(done.iter().filter_map(|d| d.tokens).collect())},
        "waste": waste,
        "top_bottleneck": top,
        // What parked attempts were waiting on, costliest first.
        "waited_on": waited_on.iter().take(8).map(|(w, (n, h))| json!({"waiting": w, "attempts": n, "hours": (h * 10.0).round() / 10.0})).collect::<Vec<_>>(),
    })
}

struct Data {
    attempts: Vec<Attempt>,
    tokens: HashMap<String, f64>,
    titles: HashMap<String, String>,
    /// API-equivalent dollars per worker in the window (token_ledger.cost_usd).
    spend: HashMap<String, f64>,
    /// The part of `spend` joined to a card (token_ledger.task set), per
    /// worker (AGH-5): the rest was spent outside any card claim.
    on_cards: HashMap<String, f64>,
}

/// `part` as a whole percent of `whole`, None when there is no whole to divide.
fn pct(part: f64, whole: f64) -> Option<f64> {
    (whole > 0.0).then(|| ((part / whole) * 100.0).round())
}

fn table_exists(conn: &rusqlite::Connection, name: &str) -> bool {
    conn.query_row("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1", [name], |_| Ok(()))
        .is_ok()
}

fn load(conn: &rusqlite::Connection, since: i64) -> rusqlite::Result<Data> {
    // The episodes job creates task_episodes on its first tick, so a new
    // install has no history yet: an empty answer, not a 500.
    if !table_exists(conn, "task_episodes") {
        return Ok(Data { attempts: Vec::new(), tokens: HashMap::new(), titles: HashMap::new(), spend: HashMap::new(), on_cards: HashMap::new() });
    }
    let mut stmt = conn.prepare(
        "SELECT e.card, e.worker, e.started_at, e.ended_at, e.outcome, COALESCE(e.reason, ''),
                COALESCE(e.card_end, ''),
                TRIM(COALESCE(i.blocked_on, '') || ' ' || COALESCE(i.waiting_on, '') || ' ' || COALESCE(i.source_ref, ''))
         FROM task_episodes e LEFT JOIN issues i ON i.id = e.card
         WHERE e.started_at >= ?1 AND e.ended_at IS NOT NULL",
    )?;
    let attempts = stmt
        .query_map([since], |r| {
            let end: String = r.get(6)?;
            let now: String = r.get(7)?;
            Ok(Attempt { card: r.get(0)?, worker: r.get(1)?, started_at: r.get(2)?, ended_at: r.get(3)?,
                outcome: r.get::<_, Option<String>>(4)?.unwrap_or_default(), reason: r.get(5)?,
                waiting: waiting_from(&end).unwrap_or(now) })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let tokens = if table_exists(conn, "token_ledger") {
        let mut stmt = conn.prepare(
            "SELECT task, SUM(input + cache_write + output) FROM token_ledger WHERE task <> '' AND ts >= ?1 GROUP BY task",
        )?;
        let rows = stmt.query_map([since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))?.collect::<Result<HashMap<_, _>, _>>()?;
        rows
    } else {
        HashMap::new()
    };
    let ids: BTreeSet<&str> = attempts.iter().map(|a| a.card.as_str()).collect();
    let mut titles = HashMap::new();
    let mut stmt = conn.prepare("SELECT id, COALESCE(title, '') FROM issues WHERE id = ?1")?;
    for id in ids {
        if let Ok(t) = stmt.query_row([id], |r| r.get::<_, String>(1)) {
            titles.insert(id.to_string(), t);
        }
    }
    let (spend, on_cards) = if table_exists(conn, "token_ledger") {
        let mut stmt = conn.prepare(
            "SELECT session, SUM(cost_usd), SUM(CASE WHEN COALESCE(task, '') <> '' THEN cost_usd ELSE 0 END) \
             FROM token_ledger WHERE ts >= ?1 AND COALESCE(session, '') <> '' GROUP BY session")?;
        let (mut spend, mut on_cards) = (HashMap::new(), HashMap::new());
        for row in stmt.query_map([since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?.unwrap_or(0.0), r.get::<_, Option<f64>>(2)?.unwrap_or(0.0))))? {
            let (w, total, carded) = row?;
            spend.insert(w.clone(), total);
            on_cards.insert(w, carded);
        }
        (spend, on_cards)
    } else {
        (HashMap::new(), HashMap::new())
    };
    Ok(Data { attempts, tokens, titles, spend, on_cards })
}

/// What a card said it waited on, from the attempt's end snapshot; None when
/// the snapshot predates that capture.
fn waiting_from(card_end: &str) -> Option<String> {
    let v: Value = serde_json::from_str(card_end).ok()?;
    let w = v.get("waiting")?;
    let parts: Vec<&str> = ["blocked_on", "waiting_on", "depends_on", "source_ref"]
        .iter()
        .filter_map(|k| w.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    Some(parts.join(" | "))
}

/// The few lines a worker's scoped context carries about its own velocity
/// (step 4 of docs/design/worker-velocity.md): reach the worker by default,
/// not behind an endpoint it has to know to ask. Composed when the context
/// is (launch, rules change), so it says when; `amux velocity` reads it live.
/// Empty with too little history, so a new worker gets no noise.
pub(crate) fn context_section(worker: &str) -> String {
    let days = 30.0;
    let Some(d) = SECTION_LOAD.get(std::time::Instant::now(), || {
        let path = crate::config::ServerConfig::from_process_env().db_path;
        let conn = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
        load(&conn, chrono::Utc::now().timestamp() - (days * 86400.0) as i64)
    }) else {
        return String::new();
    };
    context_lines(&summarize(worker, &d.attempts, &d.tokens, days), &chrono::Local::now().format("%Y-%m-%d").to_string())
}

/// How long one fleet-wide [`load`] serves every worker's section.
const SECTION_LOAD_TTL: std::time::Duration = std::time::Duration::from_secs(120);

/// The fleet's 30 days of attempts and spend, loaded once for every worker's
/// section. Each section used to run the whole load itself, and a restart
/// composes every worker's context at once: about 50 workers ran the same
/// 30-day scans of task_episodes and token_ledger in parallel, the largest
/// single part of the server's 300%+ CPU after each deploy (stack sample,
/// 2026-11-29). A section is at most two minutes behind the attempts that end.
struct LoadMemo {
    slot: std::sync::Mutex<Option<(std::time::Instant, std::sync::Arc<Data>, u64)>>,
}

static SECTION_LOAD: LoadMemo = LoadMemo { slot: std::sync::Mutex::new(None) };

impl LoadMemo {
    /// The memoized data, loading it when there is none or it is older than
    /// the TTL. The lock is held across the load, so callers that arrive
    /// together wait for one load instead of each running their own.
    fn get(&self, now: std::time::Instant, f: impl FnOnce() -> rusqlite::Result<Data>) -> Option<std::sync::Arc<Data>> {
        let mut g = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, d, served)) = g.as_mut() {
            if now.saturating_duration_since(*at) < SECTION_LOAD_TTL {
                *served += 1;
                return Some(d.clone());
            }
        }
        let served_before = g.as_ref().map(|x| x.2).unwrap_or(0);
        let t0 = std::time::Instant::now();
        match f() {
            Ok(d) => {
                tracing::info!(verdict = "velocity_section_loaded", ms = t0.elapsed().as_millis() as u64,
                    attempts = d.attempts.len(), previous_load_served = served_before, measured = true,
                    n_considered = d.attempts.len(), "velocity: one fleet-wide load serves every worker's context section");
                let d = std::sync::Arc::new(d);
                *g = Some((now, d.clone(), 1));
                Some(d)
            }
            Err(e) => {
                tracing::warn!(verdict = "velocity_section_load_failed", error = %e, measured = false,
                    "velocity: the context section's load failed; sections read empty");
                None
            }
        }
    }
}

/// `context` with its "# Your velocity" section removed. The section's
/// numbers move whenever any attempt ends, so the after-update reconcile,
/// which re-sends a worker its instructions when they differ from its rules
/// file, compares contexts without it: with it, the first deploy after
/// 140ff3b8b told 14 running workers to re-read their context, and every
/// later deploy would have done the same for nearly all of them.
/// The "# Your goal" section is stripped the same way: its numbers move on
/// every checker run.
pub(crate) fn without_section(context: &str) -> String {
    let mut out = context.to_string();
    for header in ["# Your velocity (", "# Your goal ("] {
        let Some(start) = out.find(header) else { continue };
        let rest = &out[start..];
        let end = rest[1..].find("\n# ").map(|i| start + 1 + i + 1).unwrap_or(out.len());
        out = format!("{}{}", &out[..start], &out[end..]);
    }
    out
}

pub(crate) fn context_lines(s: &Value, as_of: &str) -> String {
    if s["attempts"].as_u64().unwrap_or(0) < MIN_ATTEMPTS as u64 {
        return String::new();
    }
    let mut out = format!(
        "# Your velocity (last 30 days, as of {as_of})\n\nYou finished {} of {} cards ({} a day); {}% of your attempt time went to attempts that finished, and you averaged {} attempts per card.",
        s["finished_cards"], s["cards"], s["finished_per_day"], s["finished_share_of_time"], s["attempts_per_card"]
    );
    if let Some(t) = s["top_bottleneck"].as_object() {
        out.push_str(&format!(
            "\nYour biggest waste: {} ({} attempts, {} h, {}% of your time). {}.",
            t.get("kind").and_then(Value::as_str).unwrap_or(""),
            t.get("attempts").cloned().unwrap_or_default(),
            t.get("hours").cloned().unwrap_or_default(),
            t.get("share_of_time").cloned().unwrap_or_default(),
            t.get("what_it_means").and_then(Value::as_str).unwrap_or("")
        ));
    }
    if let Some(w) = s["waited_on"].as_array().and_then(|a| a.first()) {
        out.push_str(&format!("\nParked work waited longest on: \"{}\" ({} h).", w["waiting"].as_str().unwrap_or(""), w["hours"]));
    }
    out.push_str("\n`amux velocity` shows this live with every category; `amux velocity --card <ID>` estimates a card's minutes and tokens from your finished cards like it.");
    out
}

/// An open card in a worker's queue.
#[derive(Clone, Debug)]
pub(crate) struct QCard {
    pub id: String,
    pub title: String,
    pub status: String,
    pub depends_on: Vec<String>,
    pub blocked_on: String,
    /// Start of the card's open attempt, when one is running.
    pub attempt_started_at: Option<i64>,
}

/// How a worker's finished cards compared with what this estimator would have
/// said for each, with that card held out: the median of actual / estimate.
/// None with fewer than MIN_SIMILAR + 1 finished cards.
pub(crate) fn calibration(own: &[DoneCard], titles: &HashMap<String, String>) -> Option<(f64, usize)> {
    if own.len() <= MIN_SIMILAR {
        return None;
    }
    let mut ratios: Vec<f64> = own
        .iter()
        .enumerate()
        .filter_map(|(i, d)| {
            let rest: Vec<DoneCard> = own.iter().enumerate().filter(|(j, _)| *j != i)
                .map(|(_, x)| DoneCard { card: x.card.clone(), minutes: x.minutes, tokens: x.tokens }).collect();
            let e = estimate(titles.get(&d.card).map(String::as_str).unwrap_or(""), &rest, &rest, titles);
            let p50 = e["minutes"]["p50"].as_f64()?;
            (p50 > 0.0).then_some(d.minutes / p50)
        })
        .collect();
    ratios.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    quantile(&ratios, 0.5).map(|r| (r, ratios.len()))
}

/// Order the queue so a card comes after the queued cards it depends on,
/// keeping board order otherwise.
fn dependency_order(queue: &[QCard]) -> Vec<QCard> {
    let ids: BTreeSet<&str> = queue.iter().map(|c| c.id.as_str()).collect();
    let mut placed: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    let mut left: Vec<QCard> = queue.to_vec();
    while !left.is_empty() {
        let at = left
            .iter()
            .position(|c| c.depends_on.iter().all(|d| !ids.contains(d.as_str()) || placed.contains(d)))
            .unwrap_or(0); // a cycle: take the next in board order
        let c = left.remove(at);
        placed.insert(c.id.clone());
        out.push(c);
    }
    out
}

/// The worker's recent pace: how many cards it finished in how many days,
/// and the moment the projection starts from.
#[derive(Clone, Copy)]
pub(crate) struct Pace {
    pub finished_cards: usize,
    pub days: f64,
    pub now: i64,
}

/// The projection for a worker's queue. `open_elsewhere` holds dependency ids
/// outside the queue that are not done.
pub(crate) fn project(
    queue: &[QCard],
    own: &[DoneCard],
    fleet: &[DoneCard],
    titles: &HashMap<String, String>,
    open_elsewhere: &BTreeSet<String>,
    pace_in: &Pace,
) -> Value {
    let Pace { finished_cards, days, now } = *pace_in;
    let order = dependency_order(queue);
    let cal = calibration(own, titles);
    let factor = cal.map(|c| c.0).unwrap_or(1.0);
    let (mut p50_sum, mut p75_sum) = (0.0, 0.0);
    let mut rows = Vec::new();
    for c in &order {
        let e = estimate(&c.title, own, fleet, titles);
        let p50 = e["minutes"]["p50"].as_f64().unwrap_or(0.0);
        let p75 = e["minutes"]["p75"].as_f64().unwrap_or(p50);
        p50_sum += p50;
        p75_sum += p75;
        let blocked_by: Vec<&String> = c.depends_on.iter().filter(|d| open_elsewhere.contains(*d)).collect();
        // Running past what the worker's similar cards took (Devin's session
        // cap, as a flag): the open attempt has run longer than the
        // pessimistic estimate, scaled by the worker's calibration.
        let over = c.attempt_started_at.and_then(|t| {
            let elapsed = (now - t).max(0) as f64 / 60.0;
            let limit = p75 * factor;
            (limit > 0.0 && elapsed > limit).then(|| json!({"elapsed_minutes": elapsed.round(), "expected_minutes_p75": limit.round()}))
        });
        if over.is_some() {
            tracing::info!(card = %c.id, verdict = "velocity_card_over_estimate", measured = true, n_considered = 1,
                "a card's open attempt has run past its estimate");
        }
        rows.push(json!({
            "over_estimate": over,
            "card": c.id, "title": c.title, "status": c.status,
            "minutes_p50": p50, "minutes_p75": p75, "basis": e["basis"], "n": e["n"],
            "work_done_after_minutes": (p50_sum * factor).round(),
            "blocked_by": blocked_by, "blocked_on": c.blocked_on,
        }));
    }
    // Calendar time at the worker's recent pace: days per finished card,
    // which already counts idle time, waiting and parked attempts.
    let pace = (finished_cards > 0).then(|| days / finished_cards as f64);
    let spread_ratio = if p50_sum > 0.0 { p75_sum / p50_sum } else { 1.0 };
    let at = |d: f64| chrono::DateTime::from_timestamp(now + (d * 86400.0) as i64, 0).map(|t| t.to_rfc3339());
    let blocked: BTreeSet<&String> = order.iter().flat_map(|c| c.depends_on.iter()).filter(|d| open_elsewhere.contains(*d)).collect();
    json!({
        "measured": true,
        "n_considered": order.len(),
        "cards": rows,
        "work_minutes": {"p50": (p50_sum * factor).round(), "p75": (p75_sum * factor).round(),
                          "uncalibrated_p50": p50_sum.round()},
        "calibration": cal.map(|(r, n)| json!({"actual_over_estimate": (r * 100.0).round() / 100.0, "cards": n,
            "meaning": "the worker's past finished cards took this many times the estimate, each estimated with itself held out"})),
        "pace": pace.map(|p| json!({"days_per_finished_card": (p * 100.0).round() / 100.0, "window_days": days, "finished_cards": finished_cards})),
        "finish_by": pace.map(|p| json!({"p50": at(p * order.len() as f64), "p75": at(p * order.len() as f64 * spread_ratio)})),
        "blocked_by_outside": blocked,
        "note": if blocked.is_empty() { "" } else { "cards wait on work outside this queue (blocked_by_outside); the dates assume it lands in time" },
    })
}

/// A worker's open cards, dependencies outside the queue that are not done,
/// and the queued cards' titles.
type QueueData = (Vec<QCard>, BTreeSet<String>, HashMap<String, String>);

async fn projection(State(state): State<AppState>, Path(worker): Path<String>, Query(q): Query<Q>) -> Response {
    let (days, since) = window(&q);
    let d = match with_data(&state, since).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let with_backlog = q.include.as_deref() == Some("backlog");
    let store = state.store.clone();
    let w = worker.clone();
    let loaded = tokio::task::spawn_blocking(move || -> anyhow::Result<QueueData> {
        let conn = store.read()?;
        let statuses = if with_backlog { "'doing','todo','backlog'" } else { "'doing','todo'" };
        let mut stmt = conn.prepare(&format!(
            "SELECT id, COALESCE(title,''), status, COALESCE(depends_on,''), COALESCE(blocked_on,''),
                    (SELECT MAX(started_at) FROM task_episodes e WHERE e.card = issues.id AND e.ended_at IS NULL) FROM issues
             WHERE session = ?1 AND status IN ({statuses}) AND COALESCE(archived,0) = 0 AND deleted IS NULL
             ORDER BY CASE status WHEN 'doing' THEN 0 WHEN 'todo' THEN 1 ELSE 2 END, pos"
        ))?;
        let queue: Vec<QCard> = stmt
            .query_map([&w], |r| {
                let deps: String = r.get(3)?;
                Ok(QCard { id: r.get(0)?, title: r.get(1)?, status: r.get(2)?,
                    depends_on: serde_json::from_str::<Vec<String>>(&deps).unwrap_or_default(), blocked_on: r.get(4)?,
                    attempt_started_at: r.get(5)? })
            })?
            .collect::<Result<_, _>>()?;
        let ids: BTreeSet<&str> = queue.iter().map(|c| c.id.as_str()).collect();
        let mut open = BTreeSet::new();
        let mut st = conn.prepare("SELECT status FROM issues WHERE id = ?1")?;
        for dep in queue.iter().flat_map(|c| c.depends_on.iter()).filter(|d| !ids.contains(d.as_str())) {
            let s: Option<String> = st.query_row([dep], |r| r.get(0)).ok();
            if !matches!(s.as_deref(), Some("done") | Some("verified") | Some("discarded")) {
                open.insert(dep.clone());
            }
        }
        let mut titles = HashMap::new();
        for c in &queue {
            titles.insert(c.id.clone(), c.title.clone());
        }
        Ok((queue, open, titles))
    })
    .await;
    let (queue, open, qtitles) = match loaded {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e:#}"), "measured": false, "n_considered": 0}))).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string(), "measured": false, "n_considered": 0}))).into_response(),
    };
    let mut titles = d.titles.clone();
    titles.extend(qtitles);
    let mine: Vec<Attempt> = d.attempts.iter().filter(|a| a.worker == worker).cloned().collect();
    let own = done_cards(&mine, &d.tokens);
    let fleet = done_cards(&d.attempts, &d.tokens);
    let mut out = project(&queue, &own, &fleet, &titles, &open, &Pace { finished_cards: own.len(), days, now: chrono::Utc::now().timestamp() });
    out["worker"] = json!(worker);
    out["include_backlog"] = json!(with_backlog);
    if queue.is_empty() {
        out["measured"] = json!(false);
        out["why_unmeasured"] = json!(format!("{worker} has no open cards in doing or todo{}", if with_backlog { " or backlog" } else { "" }));
    }
    Json(out).into_response()
}

fn window(q: &Q) -> (f64, i64) {
    let days = q.days.unwrap_or(30.0).clamp(1.0, 365.0);
    (days, chrono::Utc::now().timestamp() - (days * 86400.0) as i64)
}

async fn with_data(state: &AppState, since: i64) -> Result<Data, Response> {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Data> { let conn = store.read()?;
        Ok(load(&conn, since)?) }).await {
        Ok(Ok(d)) => Ok(d),
        Ok(Err(e)) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e:#}"), "measured": false, "n_considered": 0, "why_unmeasured": "the attempt history could not be read"}))).into_response()),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string(), "measured": false, "n_considered": 0}))).into_response()),
    }
}

fn usd(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Usage & Optimization (docs/design/usage-optimization.md): where the spend
/// went, what it produced, and what to change, each change with its evidence,
/// its estimated dollars a month and who can act on it. `groups` maps a worker
/// to its groups; `background` is /api/usage/attribution's answer.
fn optimize(d: &Data, days: f64, groups: &HashMap<String, Vec<String>>, background: Option<&Value>) -> Value {
    let month = 30.0 / days.max(1.0);
    let total_spend: f64 = d.spend.values().sum();
    let workers: BTreeSet<&str> = d.attempts.iter().map(|a| a.worker.as_str()).chain(d.spend.keys().map(String::as_str)).collect();
    let (mut finished, mut attempted, mut card_spend) = (0usize, 0usize, 0.0f64);
    let mut rows = Vec::new();
    let mut opportunities = Vec::new();
    for w in workers {
        let spend = d.spend.get(w).copied().unwrap_or(0.0);
        let s = summarize(w, &d.attempts, &d.tokens, days);
        let (fin, cards) = (s["finished_cards"].as_u64().unwrap_or(0) as usize, s["cards"].as_u64().unwrap_or(0) as usize);
        finished += fin;
        attempted += cards;
        if cards > 0 {
            card_spend += spend;
        }
        let unfinished_share = 1.0 - s["finished_share_of_time"].as_f64().unwrap_or(100.0) / 100.0;
        let carded = d.on_cards.get(w).copied().unwrap_or(0.0);
        rows.push(json!({
            "worker": w, "groups": groups.get(w).cloned().unwrap_or_default(), "spend_usd": usd(spend),
            "on_cards_usd": usd(carded), "on_cards_pct": pct(carded, spend),
            "cards": cards, "finished_cards": fin,
            "success_rate": if cards > 0 { ((fin as f64 / cards as f64) * 100.0).round() } else { 0.0 },
            "cost_per_success_usd": (fin > 0).then(|| usd(spend / fin as f64)),
            "attempts_per_card": s["attempts_per_card"], "top_bottleneck": s["top_bottleneck"]["kind"],
        }));
        if (s["attempts"].as_u64().unwrap_or(0) as usize) >= MIN_ATTEMPTS && spend > 0.0 && unfinished_share > 0.0 {
            let t = &s["top_bottleneck"];
            opportunities.push(json!({
                "kind": "unfinished_attempts", "worker": w, "owner": t["owner"], "category": t["kind"],
                "est_usd_month": usd(spend * unfinished_share * month),
                "evidence": format!("{w} spent ${:.2} in {days} days; {:.0}% of its attempt time ended without finishing, mostly {}",
                    spend, unfinished_share * 100.0, t["kind"].as_str().unwrap_or("-")),
                "action": t["what_it_means"],
                "estimate": "upper bound: assumes spend follows attempt time",
            }));
        }
    }
    if let Some(b) = background {
        let hours = b["window_hours"].as_f64().unwrap_or(24.0).max(1.0);
        for src in b["by_source"].as_array().into_iter().flatten().filter(|x| x["is_background"] == true).take(3) {
            let cost = src["cost_usd"].as_f64().unwrap_or(0.0);
            if cost <= 0.0 {
                continue;
            }
            opportunities.push(json!({
                "kind": "background_spend", "source": src["source"], "owner": "amux",
                "est_usd_month": usd(cost * 720.0 / hours),
                "evidence": format!("{}: ${:.2} over {} turns in the last {hours} h", src["label"].as_str().unwrap_or(""), cost, src["turns"]),
                "action": "amux started these turns, not a person: check each one moves a card, and make the trigger narrower if it does not",
                "estimate": "the full spend, scaled to a month; savings are what the change removes",
            }));
        }
    }
    opportunities.sort_by(|a, b| b["est_usd_month"].as_f64().partial_cmp(&a["est_usd_month"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    // The two families overlap (a nudge turn is also the nudged worker's
    // turn), so their sum counts some dollars twice: 2026-10-31 it read $497k
    // a month against $407k spent. Take the larger family.
    let family = |k: &str| opportunities.iter().filter(|o| o["kind"] == k).filter_map(|o| o["est_usd_month"].as_f64()).sum::<f64>();
    let savings = family("background_spend").max(family("unfinished_attempts"));
    let mut by_group: HashMap<String, f64> = HashMap::new();
    for (w, v) in &d.spend {
        match groups.get(w).filter(|g| !g.is_empty()) {
            Some(gs) => gs.iter().for_each(|g| *by_group.entry(g.clone()).or_default() += v),
            None => *by_group.entry("ungrouped".into()).or_default() += v,
        }
    }
    let mut by_group: Vec<Value> = by_group.into_iter().map(|(g, v)| json!({"group": g, "spend_usd": usd(v)})).collect();
    by_group.sort_by(|a, b| b["spend_usd"].as_f64().partial_cmp(&a["spend_usd"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    rows.sort_by(|a, b| b["spend_usd"].as_f64().partial_cmp(&a["spend_usd"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    let total_on_cards: f64 = d.on_cards.values().sum();
    tracing::info!(verdict = "spend_on_cards", measured = true, n_considered = d.spend.len(),
        spend_usd = usd(total_spend), on_cards_usd = usd(total_on_cards), on_cards_pct = pct(total_on_cards, total_spend),
        days, "share of spend joined to a card (AGH-5)");
    json!({
        "window_days": days, "measured": true, "n_considered": d.attempts.len(),
        "totals": {
            "spend_usd": usd(total_spend),
            "finished_cards": finished, "cards": attempted,
            "success_rate": if attempted > 0 { ((finished as f64 / attempted as f64) * 100.0).round() } else { 0.0 },
            "cost_per_success_usd": (finished > 0).then(|| usd(card_spend / finished as f64)),
            "potential_savings_usd_month": usd(savings),
            "potential_savings_basis": "the larger of background spend and unfinished-attempt spend, not their sum: a turn amux started is also inside a worker's spend",
            "spend_on_cards_usd": usd(total_on_cards),
            "spend_on_cards_pct": pct(total_on_cards, total_spend),
            "spend_on_cards_note": "spend joined to a card: token_ledger.task is set only while the worker has that card claimed. The rest was spent outside any card claim (AGH-5); /api/usage/attribution splits all spend by what started each turn, not by card. So cost_per_success divides more than the cards cost; isolated lanes have no board and are always 0",
        },
        "by_group": by_group,
        "by_group_note": "a worker in several groups counts in each",
        "opportunities": opportunities,
        "workers": rows,
        "spend_note": "API-equivalent dollars from token_ledger.cost_usd; on a subscription this is usage, not a bill",
    })
}

async fn optimize_handler(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let (days, since) = window(&q);
    let d = match with_data(&state, since).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let home = crate::api::session_verbs::home();
    let names: Vec<String> = d.attempts.iter().map(|a| a.worker.clone()).chain(d.spend.keys().cloned()).collect::<BTreeSet<_>>().into_iter().collect();
    let groups: HashMap<String, Vec<String>> = names.into_iter().map(|w| {
        let g = crate::api::scope::session_tags_of(&home, &w);
        (w, g)
    }).collect();
    let store = state.store.clone();
    // Seven days is enough to price background spend (the estimate is scaled
    // to a month either way) and a quarter of the 30-day scan's cost.
    let hours = (days * 24.0).clamp(1.0, 168.0) as i64;
    let background = tokio::task::spawn_blocking(move || store.read().and_then(|c| crate::api::usage::attribution(&c, hours)))
        .await
        .ok()
        .and_then(Result::ok);
    let mut out = optimize(&d, days, &groups, background.as_ref());
    if background.is_none() {
        out["background_unmeasured"] = json!("the usage attribution could not be read; background spend is not in the opportunities");
    }
    Json(out).into_response()
}

async fn fleet(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let (days, since) = window(&q);
    let d = match with_data(&state, since).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let workers: BTreeSet<&str> = d.attempts.iter().map(|a| a.worker.as_str()).collect();
    let mut rows: Vec<Value> = workers
        .into_iter()
        .filter(|w| d.attempts.iter().filter(|a| a.worker == *w).count() >= MIN_ATTEMPTS)
        .map(|w| {
            let s = summarize(w, &d.attempts, &d.tokens, days);
            let wasted = s["hours"]["total"].as_f64().unwrap_or(0.0) - s["hours"]["finished"].as_f64().unwrap_or(0.0);
            json!({"worker": w, "attempts": s["attempts"], "finished_cards": s["finished_cards"], "finished_per_day": s["finished_per_day"],
                   "finished_share_of_time": s["finished_share_of_time"], "attempts_per_card": s["attempts_per_card"],
                   "wasted_hours": (wasted * 10.0).round() / 10.0, "top_bottleneck": s["top_bottleneck"]["kind"]})
        })
        .collect();
    rows.sort_by(|a, b| b["wasted_hours"].as_f64().partial_cmp(&a["wasted_hours"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    let store = state.store.clone();
    let goals = tokio::task::spawn_blocking(move || match store.read() {
        Ok(conn) => goals(&conn),
        Err(e) => json!({"measured": false, "n_considered": 0, "why_unmeasured": format!("store unavailable: {e}"), "workers": []}),
    })
    .await
    .unwrap_or_else(|e| json!({"measured": false, "n_considered": 0, "why_unmeasured": e.to_string(), "workers": []}));
    Json(json!({"window_days": days, "measured": true, "n_considered": d.attempts.len(), "workers": rows, "goals": goals,
                "note": "per worker: GET /api/velocity/{worker}?card=ID"})).into_response()
}

async fn worker(State(state): State<AppState>, Path(worker): Path<String>, Query(q): Query<Q>) -> Response {
    let (days, since) = window(&q);
    let d = match with_data(&state, since).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let mut out = summarize(&worker, &d.attempts, &d.tokens, days);
    if out["attempts"].as_u64() == Some(0) {
        out["measured"] = json!(false);
        out["why_unmeasured"] = json!(format!("no finished attempts by {worker} in the last {days} days"));
    }
    if let Some(card) = q.card.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        let mine: Vec<Attempt> = d.attempts.iter().filter(|a| a.worker == worker).cloned().collect();
        let own = done_cards(&mine, &d.tokens);
        let fleet = done_cards(&d.attempts, &d.tokens);
        let title = match d.titles.get(card) {
            Some(t) => t.clone(),
            None => {
                let store = state.store.clone();
                let id = card.to_string();
                tokio::task::spawn_blocking(move || {
                    store.read().ok().and_then(|c| c.query_row("SELECT COALESCE(title,'') FROM issues WHERE id = ?1", [&id], |r| r.get::<_, String>(0)).ok())
                })
                .await
                .ok()
                .flatten()
                .unwrap_or_default()
            }
        };
        let mut e = estimate(&title, &own, &fleet, &d.titles);
        e["card"] = json!(card);
        e["title"] = json!(title);
        out["estimate"] = e;
    }
    Json(out).into_response()
}

// ── Goal trend ──────────────────────────────────────────────────────────────
// A worker with a goal checker (AMUX_GOAL_CHECK) gets its number over time:
// now, 1 h ago, at the start of today and the peak, from `goal_samples`, which
// `goal_check` writes on every run that prints a number. Shown in Metrics >
// Velocity (the `goals` array of GET /api/velocity) and in the worker's own
// context ("# Your goal"), so the worker reads its own trend without asking.
// Moved here from the retired Scoreboard page (MSG-107389).

/// How far a sample may sit before the moment it stands for. Past this the
/// value is a guess about a gap, so it reads as unmeasured.
const SAMPLE_TOLERANCE_S: f64 = 2.0 * 3600.0;
const HOUR_S: f64 = 3600.0;

/// One retained checker reading.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sample {
    pub at: f64,
    pub done: u64,
    pub total: Option<u64>,
}

/// Every worker's samples, oldest first; one worker's with `only`.
pub(crate) fn load_samples(conn: &rusqlite::Connection, only: Option<&str>) -> rusqlite::Result<BTreeMap<String, Vec<Sample>>> {
    let mut out: BTreeMap<String, Vec<Sample>> = BTreeMap::new();
    if !table_exists(conn, "goal_samples") {
        return Ok(out);
    }
    let mut stmt = conn.prepare(
        "SELECT session, at, done, total FROM goal_samples WHERE ?1 IS NULL OR session = ?1 ORDER BY session, at",
    )?;
    let rows = stmt.query_map([only], |r| {
        Ok((r.get::<_, String>(0)?, Sample {
            at: r.get(1)?,
            done: r.get::<_, i64>(2)?.max(0) as u64,
            total: r.get::<_, Option<i64>>(3)?.map(|t| t.max(0) as u64),
        }))
    })?;
    for row in rows {
        let (name, s) = row?;
        out.entry(name).or_default().push(s);
    }
    Ok(out)
}

/// Local midnight, as the "start of today" a person means.
pub(crate) fn local_day_start(now: f64) -> f64 {
    chrono::Local::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|d| d.and_local_timezone(chrono::Local).earliest())
        .map_or(now - 86_400.0, |d| d.timestamp() as f64)
}

fn point(s: &Sample) -> Value {
    json!({"measured": true, "done": s.done, "total": s.total, "at": s.at})
}

fn missing(why: &str) -> Value {
    json!({"measured": false, "why_unmeasured": why})
}

/// The reading that stood at `at`: the newest sample at or before it, unless
/// that is older than the tolerance. Samples are oldest first.
fn sample_at(samples: &[Sample], at: f64) -> Option<&Sample> {
    samples.iter().rev().find(|s| s.at <= at).filter(|s| at - s.at <= SAMPLE_TOLERANCE_S)
}

/// The worker's goal trend from its checker's latest run (`checker` is
/// `goal_check::view`) and its retained samples. None when the worker has no
/// checker or no sample yet, so a worker without a goal shows nothing. Pure.
pub(crate) fn goal_trend(checker: &Value, samples: &[Sample], now: f64, day_start: f64) -> Option<Value> {
    if checker["configured"] != true || samples.is_empty() {
        return None;
    }
    let current = match (checker["measured"] == true, checker["done"].as_u64()) {
        (true, Some(done)) => json!({"measured": true, "done": done, "total": checker["total"], "at": checker["checked_at"]}),
        (true, None) => missing("the checker's latest run gave a verdict with no N/M or done number"),
        (false, _) => missing(checker["why_unmeasured"].as_str().unwrap_or("the checker's latest run produced no verdict")),
    };
    let hour_ago = sample_at(samples, now - HOUR_S)
        .map_or_else(|| missing("no reading retained within 2 h before an hour ago"), point);
    let today_start = sample_at(samples, day_start)
        .or_else(|| samples.iter().find(|s| s.at >= day_start))
        .map_or_else(|| missing("no reading retained since midnight"), point);
    let mut peak = samples.iter().max_by_key(|s| s.done).map(point).unwrap_or_default();
    if let Some(d) = current["done"].as_u64() {
        if peak["done"].as_u64().is_none_or(|p| d > p) {
            peak = current.clone();
        }
    }
    let rate_1h = match (current["done"].as_f64(), current["at"].as_f64(), hour_ago["done"].as_f64(), hour_ago["at"].as_f64()) {
        (Some(b), Some(at_b), Some(a), Some(at_a)) if at_b > at_a => {
            json!({"measured": true, "per_h": ((b - a) / ((at_b - at_a) / HOUR_S) * 100.0).round() / 100.0})
        }
        _ => missing("needs a reading now and one an hour ago"),
    };
    let last = samples.last().map(point).unwrap_or_default();
    Some(json!({
        "measured": current["measured"],
        "why_unmeasured": current["why_unmeasured"],
        "met": checker["met"],
        "summary": checker["summary"],
        "command": checker["command"],
        "stalled": checker["stalled"],
        "now": current,
        "last_sample": last,
        "hour_ago": hour_ago,
        "today_start": today_start,
        "peak": peak,
        "rate_1h": rate_1h,
        "n_samples": samples.len(),
        "retention_days": crate::runtime_jobs::goal_check::SAMPLE_RETENTION_DAYS,
    }))
}

/// "44/56" or "44" for a measured point.
fn reading(p: &Value) -> Option<String> {
    let done = p["done"].as_u64().filter(|_| p["measured"] == true)?;
    Some(match p["total"].as_u64() {
        Some(t) => format!("{done}/{t}"),
        None => done.to_string(),
    })
}

/// The worker's "# Your goal" section from its trend. A clause whose reading
/// is unmeasured is left out rather than stated as a number. Pure.
pub(crate) fn goal_lines(t: &Value, as_of: &str) -> String {
    let what = t["command"].as_str().map(str::trim).filter(|c| !c.is_empty())
        .map_or_else(|| "Your goal checker".to_string(), |c| format!("Your goal checker (`{c}`)"));
    let mut parts = Vec::new();
    match reading(&t["now"]) {
        Some(r) => parts.push(format!("{r} now")),
        None => {
            let why = t["now"]["why_unmeasured"].as_str().unwrap_or("no number");
            let last = reading(&t["last_sample"]).map(|r| format!("; the last number it gave was {r}")).unwrap_or_default();
            parts.push(format!("no number on its latest run ({why}{last})"));
        }
    }
    if let Some(r) = reading(&t["hour_ago"]) {
        parts.push(format!("{r} an hour ago"));
    }
    if let Some(r) = reading(&t["today_start"]) {
        parts.push(format!("{r} at the start of today"));
    }
    let mut out = format!("# Your goal (as of {as_of})\n\n{what} reads {}", parts.join(", "));
    if let Some(r) = reading(&t["peak"]) {
        let days = t["retention_days"].as_f64().unwrap_or(0.0).round() as i64;
        out.push_str(&format!(" (peak {r} over the last {days} days)"));
    }
    out.push('.');
    if t["stalled"] == true {
        out.push_str(" It has not moved for longer than its stall window.");
    }
    out
}

/// The section composed into a worker's context. Empty when the worker has
/// no checker or no retained reading.
pub(crate) fn goal_context_section(worker: &str) -> String {
    let path = crate::config::ServerConfig::from_process_env().db_path;
    let Ok(conn) = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return String::new();
    };
    if let Err(e) = conn.busy_timeout(std::time::Duration::from_secs(2)) {
        tracing::warn!(target: "amux::velocity", verdict = "goal_context_busy_timeout_unset", measured = false,
            n_considered = 0, why_unmeasured = %e, "velocity: goal context reads without a busy timeout");
    }
    let mut samples = match load_samples(&conn, Some(worker)) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(target: "amux::velocity", worker = %worker, verdict = "goal_context_samples_unread",
                measured = false, n_considered = 0, why_unmeasured = %e, "velocity: no goal section, goal_samples could not be read");
            return String::new();
        }
    };
    let Some(samples) = samples.remove(worker) else { return String::new() };
    let now = crate::config::now_f64();
    let checker = crate::runtime_jobs::goal_check::view(&crate::api::session_verbs::home(), worker, now);
    goal_trend(&checker, &samples, now, local_day_start(now))
        .map(|t| goal_lines(&t, &chrono::Local::now().format("%Y-%m-%d %H:%M").to_string()))
        .unwrap_or_default()
}

/// Every worker with a checker and a retained reading, for Metrics > Velocity.
fn goals(conn: &rusqlite::Connection) -> Value {
    let samples = match load_samples(conn, None) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(target: "amux::velocity", verdict = "goal_samples_unread", measured = false,
                n_considered = 0, why_unmeasured = %e, "velocity: goal history could not be read");
            return json!({"measured": false, "n_considered": 0, "why_unmeasured": format!("goal_samples could not be read: {e}"), "workers": []});
        }
    };
    let (home, now) = (crate::api::session_verbs::home(), crate::config::now_f64());
    let day_start = local_day_start(now);
    let workers: Vec<Value> = samples
        .iter()
        .filter_map(|(name, s)| {
            let checker = crate::runtime_jobs::goal_check::view(&home, name, now);
            let mut t = goal_trend(&checker, s, now, day_start)?;
            t["worker"] = json!(name);
            Some(t)
        })
        .collect();
    json!({"measured": true, "n_considered": samples.len(), "workers": workers,
           "basis": "goal_samples (every checker run with a number), for workers whose AMUX_GOAL_CHECK is still set"})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(card: &str, worker: &str, minutes: i64, outcome: &str, reason: &str) -> Attempt {
        Attempt { card: card.into(), worker: worker.into(), started_at: 1_000, ended_at: 1_000 + minutes * 60, outcome: outcome.into(), reason: reason.into(), waiting: String::new() }
    }

    #[test]
    fn waste_is_split_by_who_can_fix_it_and_the_bottleneck_is_the_costliest() {
        let rows = vec![
            a("C1", "w", 30, "done", ""),
            a("C2", "w", 90, "parked", ""),
            a("C2", "w", 20, "done", ""),
            a("C3", "w", 0, "released", "auto-claim released: work prompt could not be queued (held: usage limit)"),
            a("C4", "w", 40, "abandoned", "Auto-reclaimed: lease expired (holder_idle_past_ttl), holder 'w'"),
            a("C5", "w", 10, "parked", "Auto-parked from Doing: unresolved depends_on=X-1[todo]"),
            a("C9", "other", 500, "parked", ""),
        ];
        let s = summarize("w", &rows, &HashMap::from([("C1".to_string(), 1000.0)]), 30.0);
        assert_eq!(s["attempts"], 6, "another worker's attempts are not counted");
        assert_eq!(s["finished_cards"], 2);
        assert_eq!(s["rework_attempts"], 1, "C2 took two attempts");
        let kind = |k: &str| s["waste"].as_array().unwrap().iter().find(|w| w["kind"] == k).cloned().unwrap();
        assert_eq!(kind("harness_claim_release")["owner"], "amux");
        assert_eq!(kind("lease_expired")["owner"], "worker");
        assert_eq!(kind("blocked")["owner"], "board");
        assert_eq!(kind("parked_no_reason")["hours"], 1.5);
        assert_eq!(s["top_bottleneck"]["kind"], "parked_no_reason", "the costliest waste leads");
        // A finished card's minutes include its rework: C2 is 90 + 20.
        assert_eq!(s["per_finished_card"]["minutes"]["p25"].as_f64(), Some(30.0));
        assert_eq!(s["per_finished_card"]["minutes"]["p75"].as_f64(), Some(110.0));
    }

    #[test]
    fn a_park_that_names_what_it_waits_on_is_told_apart_from_one_that_does_not() {
        let mut waiting = a("W1", "w", 60, "parked", "");
        waiting.waiting = "after the b13b roll serves on the TS shard".into();
        let rows = vec![waiting, a("W2", "w", 30, "parked", ""), a("W3", "w", 10, "done", "")];
        let s = summarize("w", &rows, &HashMap::new(), 30.0);
        let kind = |k: &str| s["waste"].as_array().unwrap().iter().find(|w| w["kind"] == k).cloned();
        assert_eq!(kind("parked_waiting").unwrap()["owner"], "dependency");
        assert_eq!(kind("parked_no_reason").unwrap()["hours"], 0.5);
        assert_eq!(s["waited_on"][0]["waiting"], "after the b13b roll serves on the TS shard", "what it waited on is listed");
        assert_eq!(waiting_from(r#"{"waiting":{"blocked_on":"MG-2292","source_ref":"shard hold","depends_on":""}}"#).as_deref(), Some("MG-2292 | shard hold"));
        assert_eq!(waiting_from(r#"{"status":"backlog"}"#), None, "an older snapshot falls back to the card's fields now");
    }

    #[test]
    fn the_context_section_names_the_biggest_waste_and_skips_a_thin_history() {
        let mut rows: Vec<Attempt> = (0..4).map(|i| a(&format!("D{i}"), "w", 20, "done", "")).collect();
        let mut parked = a("P1", "w", 180, "parked", "");
        parked.waiting = "MG-2292 shard hold".into();
        rows.push(parked);
        let text = context_lines(&summarize("w", &rows, &HashMap::new(), 30.0), "2026-10-30");
        assert!(text.contains("You finished 4 of 5 cards"), "{text}");
        assert!(text.contains("Your biggest waste: parked_waiting"), "{text}");
        assert!(text.contains("\"MG-2292 shard hold\""), "{text}");
        assert!(text.contains("amux velocity"), "{text}");
        assert_eq!(context_lines(&summarize("w", &rows[..2], &HashMap::new(), 30.0), "2026-10-30"), "", "too little history adds nothing");
    }

    #[test]
    fn a_projection_orders_by_dependency_names_outside_blockers_and_dates_at_the_workers_pace() {
        let q = |id: &str, deps: &[&str]| QCard { id: id.into(), title: format!("move {id}"), status: "todo".into(),
            depends_on: deps.iter().map(|d| d.to_string()).collect(), blocked_on: String::new(), attempt_started_at: None };
        // C depends on B, which comes later in board order; B waits on X outside the queue.
        let queue = vec![q("C", &["B"]), q("B", &["X"]), q("A", &[])];
        let own: Vec<DoneCard> = (0..4).map(|i| DoneCard { card: format!("D{i}"), minutes: 10.0, tokens: None }).collect();
        let titles = HashMap::new();
        let open = BTreeSet::from(["X".to_string()]);
        let p = project(&queue, &own, &own, &titles, &open, &Pace { finished_cards: 4, days: 8.0, now: 0 });
        let ids: Vec<&str> = p["cards"].as_array().unwrap().iter().map(|c| c["card"].as_str().unwrap()).collect();
        assert_eq!(ids, ["B", "C", "A"], "a card follows the queued card it depends on");
        assert_eq!(p["blocked_by_outside"][0], "X", "an outside dependency is named, not dated");
        assert_eq!(p["work_minutes"]["p50"].as_f64(), Some(30.0), "three cards at the worker's 10-minute median, calibration 1");
        assert_eq!(p["pace"]["days_per_finished_card"].as_f64(), Some(2.0), "4 finished in 8 days");
        assert_eq!(p["finish_by"]["p50"].as_str().map(|s| s.starts_with("1970-01-07")), Some(true), "three cards at 2 days each");
        // A card in doing whose open attempt ran 25 min against a 10 min p75 is flagged; 5 min is not.
        let mut doing = q("D", &[]);
        doing.attempt_started_at = Some(-25 * 60);
        let p = project(&[doing.clone()], &own, &own, &titles, &BTreeSet::new(), &Pace { finished_cards: 4, days: 8.0, now: 0 });
        assert_eq!(p["cards"][0]["over_estimate"]["elapsed_minutes"].as_f64(), Some(25.0));
        doing.attempt_started_at = Some(-5 * 60);
        let p = project(&[doing], &own, &own, &titles, &BTreeSet::new(), &Pace { finished_cards: 4, days: 8.0, now: 0 });
        assert!(p["cards"][0]["over_estimate"].is_null(), "inside its estimate");
    }

    #[test]
    fn the_reconcile_compares_contexts_without_the_velocity_numbers() {
        let a = "# Rules\n\nx\n\n# Your velocity (last 30 days, as of 2026-10-30)\n\nYou finished 4 of 5 cards.\n\n# Browser\n\ny";
        let b = "# Rules\n\nx\n\n# Your velocity (last 30 days, as of 2026-10-31)\n\nYou finished 9 of 9 cards.\n\n# Browser\n\ny";
        assert_eq!(without_section(a), without_section(b), "moving numbers are not a change of instructions");
        assert_ne!(without_section(a), without_section(&a.replace("# Browser", "# Browsers")), "a real change still is");
        assert_eq!(without_section("# Rules\n\nx"), "# Rules\n\nx");
    }

    fn gs(at: f64, done: u64) -> Sample {
        Sample { at, done, total: Some(56) }
    }
    fn checker(done: u64, at: f64) -> Value {
        json!({"configured": true, "measured": true, "done": done, "total": 56, "checked_at": at, "met": false, "command": "scripts/check.sh"})
    }

    #[test]
    fn the_goal_trend_reads_the_value_that_stood_at_each_moment() {
        const NOW: f64 = 100_000.0;
        const DAY: f64 = 60_000.0;
        let samples = [gs(DAY - 600.0, 40), gs(DAY + 600.0, 41), gs(NOW - 4000.0, 50), gs(NOW - 3000.0, 49)];
        let t = goal_trend(&checker(44, NOW), &samples, NOW, DAY).unwrap();
        assert_eq!(t["now"]["done"], 44);
        assert_eq!(t["hour_ago"]["done"], 50, "newest at or before now minus 1 h, {t}");
        assert_eq!(t["today_start"]["done"], 40, "the value standing at midnight");
        assert_eq!(t["peak"]["done"], 50, "the peak may be above the current number");
        assert_eq!(t["rate_1h"]["per_h"], -5.4, "6 down over 4000 s, {t}");
        let t = goal_trend(&checker(70, NOW), &samples, NOW, DAY).unwrap();
        assert_eq!(t["peak"]["done"], 70, "the current reading can be the new peak");
        // A gap reads as unmeasured, never as a number.
        let t = goal_trend(&checker(44, NOW), &[gs(DAY + 600.0, 41)], NOW + 9.0 * 3600.0, DAY).unwrap();
        assert_eq!(t["hour_ago"]["measured"], false, "{t}");
        assert!(t["hour_ago"]["done"].is_null());
        assert_eq!(t["today_start"]["done"], 41, "first reading today when none stood at midnight");
        // No checker, or no sample yet: nothing at all.
        assert!(goal_trend(&json!({"configured": false}), &samples, NOW, DAY).is_none());
        assert!(goal_trend(&checker(44, NOW), &[], NOW, DAY).is_none());
    }

    #[test]
    fn the_goal_section_states_the_trend_and_omits_what_it_could_not_read() {
        const NOW: f64 = 100_000.0;
        const DAY: f64 = 60_000.0;
        let samples = [gs(DAY - 600.0, 40), gs(NOW - 3700.0, 42)];
        let t = goal_trend(&checker(44, NOW), &samples, NOW, DAY).unwrap();
        let text = goal_lines(&t, "2026-11-12 10:00");
        assert!(text.starts_with("# Your goal (as of 2026-11-12 10:00)\n\n"), "{text}");
        assert!(text.contains("Your goal checker (`scripts/check.sh`) reads 44/56 now, 42/56 an hour ago, 40/56 at the start of today (peak 44/56 over the last 14 days)."), "{text}");
        // An hour with no reading drops its clause rather than inventing one.
        let t = goal_trend(&checker(44, NOW), &[gs(DAY - 600.0, 40)], NOW, DAY).unwrap();
        let text = goal_lines(&t, "x");
        assert!(!text.contains("an hour ago"), "{text}");
        // A failed latest run says so, with the last number it did give.
        let failed = json!({"configured": true, "measured": false, "why_unmeasured": "checker exited 2"});
        let text = goal_lines(&goal_trend(&failed, &samples, NOW, DAY).unwrap(), "x");
        assert!(text.contains("no number on its latest run (checker exited 2; the last number it gave was 42/56)"), "{text}");
    }

    #[test]
    fn the_reconcile_ignores_the_goal_numbers_too() {
        let a = "# Rules\n\nx\n\n# Your velocity (last 30 days, as of 2026-10-30)\n\nYou finished 4.\n\n# Your goal (as of 2026-10-30 09:00)\n\nreads 4/9 now.\n\n# Browser\n\ny";
        let b = "# Rules\n\nx\n\n# Your velocity (last 30 days, as of 2026-10-31)\n\nYou finished 9.\n\n# Your goal (as of 2026-10-31 10:00)\n\nreads 8/9 now.\n\n# Browser\n\ny";
        assert_eq!(without_section(a), without_section(b));
        assert_eq!(without_section(a), "# Rules\n\nx\n\n# Browser\n\ny");
        let only_goal = "# Rules\n\nx\n\n# Your goal (as of t)\n\nreads 1 now.";
        assert_eq!(without_section(only_goal), "# Rules\n\nx\n\n");
    }

    #[test]
    fn goal_samples_load_per_worker_and_a_missing_table_is_empty() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(load_samples(&conn, None).unwrap().is_empty());
        conn.execute_batch("CREATE TABLE goal_samples (session TEXT, at REAL, done INTEGER, total INTEGER, met INTEGER);
            INSERT INTO goal_samples VALUES ('a', 2.0, 5, 9, 0), ('a', 1.0, 4, NULL, 0), ('b', 1.0, 1, 2, 0);").unwrap();
        let all = load_samples(&conn, None).unwrap();
        assert_eq!(all["a"], vec![Sample { at: 1.0, done: 4, total: None }, Sample { at: 2.0, done: 5, total: Some(9) }]);
        let one = load_samples(&conn, Some("b")).unwrap();
        assert_eq!(one.keys().collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn a_new_install_with_no_attempt_history_reads_as_empty() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let d = load(&conn, 0).expect("no task_episodes table yet is an empty history, not an error");
        assert!(d.attempts.is_empty() && d.tokens.is_empty());
    }

    /// AGH-5: load() splits each worker's spend into the part joined to a card
    /// (task set) and the rest, from the ledger itself.
    /// Every worker's section in one window shares one load; a later window
    /// loads again. Restoring a load per section fails this.
    #[test]
    fn one_load_serves_every_section_until_it_is_stale() {
        let memo = LoadMemo { slot: std::sync::Mutex::new(None) };
        let loads = std::cell::Cell::new(0);
        let empty = || { loads.set(loads.get() + 1); Ok(Data { attempts: Vec::new(), tokens: HashMap::new(), titles: HashMap::new(), spend: HashMap::new(), on_cards: HashMap::new() }) };
        let t0 = std::time::Instant::now();
        for i in 0..50 {
            assert!(memo.get(t0 + std::time::Duration::from_millis(i), empty).is_some());
        }
        assert_eq!(loads.get(), 1, "fifty workers' sections, one load");
        assert!(memo.get(t0 + SECTION_LOAD_TTL + std::time::Duration::from_secs(1), empty).is_some());
        assert_eq!(loads.get(), 2, "past the TTL it loads again");
        let failed = LoadMemo { slot: std::sync::Mutex::new(None) };
        assert!(failed.get(t0, || Err(rusqlite::Error::InvalidQuery)).is_none(), "a failed load is an empty section");
    }

    #[test]
    fn load_splits_each_workers_spend_by_whether_a_card_holds_it() {
        // issues, token_ledger and task_episodes all come from the migrations.
        let conn = crate::db::migrate::test_memdb();
        conn.execute_batch(
            "INSERT INTO token_ledger (ts, session, conversation, task, input, output, cost_usd) VALUES
             (100,'w','c','C-1',1,1,3.0),(100,'w','c','',1,1,1.0),(100,'w','c','',1,1,1.0),(100,'iso','c','',1,1,4.0),(1,'w','c','C-1',1,1,99.0);",
        ).unwrap();
        let d = load(&conn, 50).unwrap();
        assert_eq!(d.spend.get("w"), Some(&5.0), "the window's spend, cards or not");
        assert_eq!(d.on_cards.get("w"), Some(&3.0), "only the row with a task");
        assert_eq!(d.on_cards.get("iso"), Some(&0.0));
    }

    #[test]
    fn optimize_prices_spend_per_success_and_ranks_opportunities_with_an_owner() {
        let mut rows: Vec<Attempt> = (0..4).map(|i| a(&format!("D{i}"), "w", 20, "done", "")).collect();
        rows.push(a("P1", "w", 180, "parked", ""));
        let d = Data { attempts: rows, tokens: HashMap::new(), titles: HashMap::new(),
            spend: HashMap::from([("w".to_string(), 30.0), ("idle".to_string(), 10.0)]),
            on_cards: HashMap::from([("w".to_string(), 12.0), ("idle".to_string(), 0.0)]) };
        let groups = HashMap::from([("w".to_string(), vec!["ops".to_string()])]);
        let bg = json!({"window_hours": 24, "by_source": [
            {"source": "steer:board-drive", "label": "amux nudged this lane about a card", "is_background": true, "cost_usd": 12.0, "turns": 40},
            {"source": "user", "label": "a person", "is_background": false, "cost_usd": 50.0, "turns": 10}]});
        let o = optimize(&d, 30.0, &groups, Some(&bg));
        assert_eq!(o["totals"]["spend_usd"].as_f64(), Some(40.0), "every worker's spend, cards or not");
        assert_eq!(o["totals"]["finished_cards"].as_u64(), Some(4));
        assert_eq!(o["totals"]["success_rate"].as_f64(), Some(80.0), "4 of 5 cards");
        assert_eq!(o["totals"]["cost_per_success_usd"].as_f64(), Some(7.5), "spend of workers with cards / finished");
        // AGH-5: how much of the spend is joined to a card, beside the totals.
        assert_eq!(o["totals"]["spend_on_cards_usd"].as_f64(), Some(12.0));
        assert_eq!(o["totals"]["spend_on_cards_pct"].as_f64(), Some(30.0), "12 of 40");
        let w = o["workers"].as_array().unwrap().iter().find(|r| r["worker"] == "w").unwrap();
        assert_eq!(w["on_cards_pct"].as_f64(), Some(40.0), "12 of the worker's 30");
        assert_eq!(o["by_group"][0], json!({"group": "ops", "spend_usd": 30.0}));
        assert!(o["by_group"].as_array().unwrap().iter().any(|g| g["group"] == "ungrouped"));
        let ops = o["opportunities"].as_array().unwrap();
        assert_eq!(ops[0]["kind"], "background_spend", "$12/day is $360/month and ranks first");
        let unfinished: f64 = ops.iter().filter(|x| x["kind"] == "unfinished_attempts").filter_map(|x| x["est_usd_month"].as_f64()).sum();
        assert_eq!(o["totals"]["potential_savings_usd_month"].as_f64(), Some(360.0f64.max(unfinished)), "the larger family, never the sum");
        assert_eq!(ops[0]["owner"], "amux");
        assert_eq!(ops[0]["est_usd_month"].as_f64(), Some(360.0));
        let un = ops.iter().find(|x| x["kind"] == "unfinished_attempts").expect("the worker's unfinished spend");
        assert_eq!(un["owner"], "worker", "parked without saying what it waits on: the worker can fix that");
        assert_eq!(un["category"], "parked_no_reason");
        assert!(!ops.iter().any(|x| x["source"] == "user"), "a person's own turns are not an opportunity");
    }

    #[test]
    fn an_estimate_uses_the_workers_similar_cards_then_its_own_then_the_fleets() {
        let titles: HashMap<String, String> = [
            ("A1", "fix the board drawer layout on phones"),
            ("A2", "fix the board drawer scroll on phones"),
            ("A3", "board drawer phones fix keyboard"),
            ("B1", "write the launch blog post"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let own = vec![
            DoneCard { card: "A1".into(), minutes: 20.0, tokens: None },
            DoneCard { card: "A2".into(), minutes: 30.0, tokens: None },
            DoneCard { card: "A3".into(), minutes: 40.0, tokens: None },
            DoneCard { card: "B1".into(), minutes: 300.0, tokens: None },
        ];
        let e = estimate("fix the board drawer on phones", &own, &own, &titles);
        assert_eq!(e["basis"], "similar cards this worker finished");
        assert_eq!(e["minutes"]["p50"].as_f64(), Some(30.0), "the unrelated 300-minute card is not in it");
        let e = estimate("rotate the TLS certificates", &own, &own, &titles);
        assert_eq!(e["basis"], "all cards this worker finished");
        let e = estimate("anything", &own[..1], &own, &titles);
        assert_eq!(e["basis"], "cards the whole fleet finished", "too little of its own history falls back to the fleet");
    }
}
