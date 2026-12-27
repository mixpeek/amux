//! The Ledger tab's API (docs/design/ledger-tab.md; Vision A4, A5, A10, A13, A15).
//!
//! For anything that happened in amux: who did it, on whose authority, based
//! on what, and what it produced. The record is `_amux_ledger` (ledger.rs);
//! this reads it, joins the evidence each row points at, and adds nothing to
//! it except that someone looked.
//!
//! | Route | Answers |
//! |---|---|
//! | `/api/ledger/overview` | the state of the whole system in one screen |
//! | `/api/ledger/outcomes` | what was finished, waiting or stopped |
//! | `/api/ledger/story?ref=` | one outcome, step by step |
//! | `/api/ledger/events` | every recorded action, searched and filtered |
//! | `/api/ledger/event?id=` | one action: authority, evidence, before and after |
//! | `/api/ledger/graph` | the whole action graph behind an outcome or a request (ledger_graph.rs) |
//! | `/api/ledger/tools` | the tool calls one graph node counts |
//! | `POST /api/ledger/ask` | a question about a graph or one step, answered from its record |
//! | `/api/ledger/image?id=` | a screenshot a step kept |
//! | `/api/ledger/package` | a file an auditor can check alone (ledger_package.rs) |
//!
//! WHO SEES WHAT ([`Viewer`]). The owner, an admin and an auditor see all of
//! it. A member with a narrower grant sees the workers in the grant, and steps
//! by anyone else keep their place in a story without their details. A request
//! that names a worker sees that worker, and no message text. Every look is a
//! ledger row (`ledger.view`), at most one per reader and page in ten minutes.

use super::ledger_outcomes::{self as outcomes, text_block};
use super::ledger_words::{self as words, Row};
use super::{governance, human_proof, ledger, org, AppState};
use crate::db::WriteOutcome;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

const DAY_H: f64 = 24.0;
const MAX_H: f64 = 24.0 * 366.0;
/// Rows one events page reads before it stops and says how far back it got.
const SCAN: i64 = 3_000;
const SCANS: usize = 6;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/ledger/overview", get(overview_route))
        .route("/api/ledger/outcomes", get(outcomes_route))
        .route("/api/ledger/story", get(story_route))
        .route("/api/ledger/events", get(events_route))
        .route("/api/ledger/event", get(event_route))
        .route("/api/ledger/image", get(image_route))
        .route("/api/ledger/graph", get(super::ledger_graph::route))
        .route("/api/ledger/tools", get(super::ledger_graph::tools_route))
        .route("/api/ledger/ask", axum::routing::post(super::ledger_graph::ask_route))
        .route("/api/ledger/package", get(super::ledger_package::route))
}

/// Asking changes nothing: it reads what the reader may already see.
pub const ASK: &str = "/api/ledger/ask";

/// The routes a member with a narrow grant may call (org.rs): the ones that
/// filter by [`Viewer`].
pub fn member_paths(path: &str) -> bool {
    matches!(
        path,
        "/api/ledger/graph" | "/api/ledger/tools" |
        "/api/ledger/overview" | "/api/ledger/outcomes" | "/api/ledger/story" | "/api/ledger/events" | "/api/ledger/event" | "/api/ledger/image"
    )
}

// ── Who is looking ──────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Viewer {
    /// `None`: everything. Otherwise these actors (`worker:<name>`, and the
    /// reader themselves).
    pub only: Option<BTreeSet<String>>,
    /// May read what was said, not only that something was.
    pub text: bool,
}

impl Viewer {
    pub fn all() -> Self {
        Viewer { only: None, text: true }
    }
    pub fn sees(&self, actor: &str) -> bool {
        self.only.as_ref().is_none_or(|o| o.contains(actor))
    }
    /// An action by, or on, someone this reader may see.
    pub fn sees_row(&self, r: &Row) -> bool {
        self.sees(&words::who(r).0) || r.resource.as_deref().is_some_and(|x| self.sees(x.split('/').next().unwrap_or(x)))
    }

    /// `None`: this request may not read the ledger.
    pub fn of(h: &HeaderMap) -> Option<Viewer> {
        if let Some(scope) = org::local_member_scope(h) {
            if governance::can_read(h) || scope.is_global() {
                return Some(Viewer::all());
            }
            let mut only: BTreeSet<String> = org::scoped_worker_names(&scope).into_iter().map(|w| format!("worker:{w}")).collect();
            only.extend(org::local_member_actor(h).map(str::to_string));
            return Some(Viewer { only: Some(only), text: true });
        }
        // A request that names a worker is that worker's, whatever credential
        // came with it (decision_record.rs).
        if let Some(w) = super::email::hdr_worker(h) {
            return Some(Viewer { only: Some([format!("worker:{w}")].into()), text: false });
        }
        // Where the server holds no owner credential, the owner arrives unproven.
        (governance::can_read(h) || !human_proof::owner_credential_configured()).then(Viewer::all)
    }
}

pub fn refuse(status: StatusCode, code: &str, why: &str) -> Response {
    (status, Json(json!({"ok": false, "code": code, "error": why}))).into_response()
}

pub fn not_yours() -> Response {
    refuse(StatusCode::FORBIDDEN, "ledger_read_refused", "Sign in to read the ledger. The owner, an admin or an auditor sees all of it; a member sees the workers they were given.")
}

pub fn not_found() -> Response {
    // The same answer for "no such thing" and "not yours", so a guess learns nothing.
    refuse(StatusCode::NOT_FOUND, "ledger_not_found", "Nothing in the ledger you can see has that name.")
}

/// Looking at the record is itself recorded. Never fails the read (A11).
pub async fn looked(state: &AppState, h: &HeaderMap, action: &str, what: &str) {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static SEEN: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
    let p = super::attribution::current().map(|w| w.principal).unwrap_or_else(|| ledger::principal(&crate::config::amux_home(), h));
    if action == "ledger.view" {
        let key = format!("{}|{}|{what}", p.actor, p.claimed.as_deref().unwrap_or(""));
        if let Ok(mut m) = SEEN.lock() {
            let m = m.get_or_insert_with(HashMap::new);
            m.retain(|_, t| t.elapsed() < Duration::from_secs(600));
            if m.insert(key.clone(), Instant::now()).is_some_and(|t| t.elapsed() < Duration::from_secs(600)) {
                return;
            }
        }
    }
    let trace = super::trace::current();
    let ev = ledger::Event {
        event_id: format!("gov:{action}:{}", ulid::Ulid::new()),
        ts_ms: chrono::Utc::now().timestamp_millis(),
        kind: "governance".into(),
        action: Some(action.into()),
        resource: Some(format!("ledger:{what}")),
        decision: Some("allow".into()),
        outcome: Some("applied".into()),
        trace_id: trace.as_ref().map(|t| t.trace_id.clone()),
        parent_span_id: trace.as_ref().map(|t| t.span_id.clone()),
        trace_source: trace.as_ref().map(|t| t.source.to_string()),
        ..Default::default()
    }
    .with_principal(&p);
    let res = state
        .store
        .write_async(move |c| {
            ledger::append(c, &ev);
            Ok(WriteOutcome { applied: false, events: vec![] })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(action, what, error = %e, measured = true, n_considered = 1, verdict = "ledger_view_unrecorded",
            "someone read the ledger and that was not recorded");
    }
}

/// Run a read and answer with it, or say it could not be measured.
pub async fn read<F>(state: &AppState, f: F) -> Result<Option<Value>, Response>
where
    F: FnOnce(&Connection) -> rusqlite::Result<Option<Value>> + Send + 'static,
{
    let t0 = std::time::Instant::now();
    let out = state.store.read_async(move |c| Ok(f(c)?)).await.map_err(|e| {
        tracing::warn!(error = %e, measured = false, verdict = "ledger_view_unread", "the Ledger tab could not read the ledger");
        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "The ledger could not be read.", "measured": false,
            "n_considered": 0, "why_unmeasured": e.to_string()}))).into_response()
    })?;
    let ms = t0.elapsed().as_millis() as u64;
    if ms > 3_000 {
        tracing::warn!(ms, measured = true, n_considered = 1, verdict = "ledger_view_slow", "a Ledger tab read took over 3 s");
    }
    Ok(out)
}

fn window(since_h: Option<f64>) -> (i64, i64) {
    let h = since_h.filter(|h| h.is_finite() && *h > 0.0).unwrap_or(DAY_H).min(MAX_H);
    let now = chrono::Utc::now().timestamp_millis();
    (now - (h * 3_600_000.0) as i64, now)
}

// ── The first screen ────────────────────────────────────────────────────────

/// A worker's team: the first of its groups, by name.
fn team_of(home: &Path, worker: &str) -> String {
    let mut g = super::scope::session_tags_of(home, worker);
    g.sort();
    g.into_iter().next().unwrap_or_default()
}

#[derive(Default)]
struct Split {
    agents: i64,
    people: i64,
    other: i64,
}

impl Split {
    fn add(&mut self, kind: &str, n: i64) {
        match kind {
            "worker" => self.agents += n,
            "person" => self.people += n,
            _ => self.other += n,
        }
    }
    fn json(&self) -> Value {
        json!({"agents": self.agents, "people": self.people, "other": self.other, "total": self.agents + self.people + self.other})
    }
}

/// The stopped things, the same one repeated shown once with a count.
fn stops(c: &Connection, since: i64, v: &Viewer) -> rusqlite::Result<(Vec<Value>, i64)> {
    // The planner is told to start from the short list of stops.
    let rows = {
        let cols = words::COLS.split(',').map(|x| format!("l.{}", x.trim())).collect::<Vec<_>>().join(", ");
        let mut st = c.prepare_cached(&format!(
            "SELECT {cols} FROM _amux_ledger_stops s CROSS JOIN _amux_ledger l ON l.seq = s.seq WHERE s.ts >= ?1 ORDER BY s.ts DESC LIMIT 5000"
        ))?;
        let r: Vec<Row> = st.query_map([since], Row::read)?.collect::<rusqlite::Result<_>>()?;
        r
    };
    let mut total = 0;
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<Value> = vec![];
    for r in rows.iter().filter(|r| v.sees_row(r)) {
        total += 1;
        let mut b = words::brief(r, &super::attribution::label);
        let key = format!("{}|{}|{}", b["who"], b["what"], b["authority"]);
        if let Some(i) = at.get(&key) {
            out[*i]["count"] = json!(out[*i]["count"].as_i64().unwrap_or(1) + 1);
            out[*i]["first_at"] = json!(r.ts);
            continue;
        }
        at.insert(key, out.len());
        b["count"] = json!(1);
        b["first_at"] = json!(r.ts);
        out.push(b);
    }
    Ok((out, total))
}

pub fn overview(c: &Connection, home: &Path, since: i64, until: i64, v: &Viewer) -> rusqlite::Result<Value> {
    let from = since - since.rem_euclid(words::HOUR_MS);
    let state: Option<(i64, i64, Option<i64>)> = c
        .query_row("SELECT hi, lo, lo_ts FROM _amux_ledger_rollup_state WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let (first, top): (Option<i64>, i64) =
        c.query_row("SELECT (SELECT ts FROM _amux_ledger ORDER BY seq LIMIT 1), (SELECT COALESCE(MAX(seq), 0) FROM _amux_ledger)", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut workers = BTreeSet::new();
    let mut persons = BTreeSet::new();
    let (mut actions, mut proven, mut named, mut nobody, mut checks) = (0i64, 0i64, 0i64, 0i64, 0i64);
    let mut by_kind: BTreeMap<&'static str, Split> = BTreeMap::new();
    let mut by_team: BTreeMap<String, (Split, BTreeSet<String>)> = BTreeMap::new();
    let mut teams: HashMap<String, String> = HashMap::new();
    let mut st = c.prepare_cached("SELECT actor, category, trust, SUM(n) FROM _amux_ledger_rollup WHERE hour >= ?1 GROUP BY actor, category, trust")?;
    let rows = st.query_map([from], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?)))?;
    for r in rows {
        let (actor, cat, trust, n) = r?;
        if !v.sees(&actor) {
            continue;
        }
        let kind = words::kind_of(&actor);
        match kind {
            "worker" => drop(workers.insert(actor.clone())),
            "person" => drop(persons.insert(actor.clone())),
            _ => {}
        }
        if cat == "check" {
            checks += n;
            continue;
        }
        actions += n;
        match trust.as_str() {
            "proven" => proven += n,
            "named" => named += n,
            _ => nobody += n,
        }
        if let Some(k) = words::CATEGORIES.iter().find(|k| k.0 == cat) {
            by_kind.entry(k.0).or_default().add(kind, n);
        }
        let team = teams.entry(actor.clone()).or_insert_with(|| match kind {
            "worker" => match team_of(home, actor.trim_start_matches("worker:")) {
                t if t.is_empty() => "No team".into(),
                t => t,
            },
            "person" => "People".into(),
            "unknown" => "Nobody named".into(),
            _ => "Automation and apps".into(),
        });
        let t = by_team.entry(team.clone()).or_default();
        t.0.add(kind, n);
        t.1.insert(actor);
    }
    let (all, unread) = outcomes::list(c, home, since, until, "");
    let seen: Vec<_> = all.iter().filter(|o| v.sees(&o.who)).collect();
    let (mut left, mut person, mut rule) = (0i64, 0i64, 0i64);
    let mut states: BTreeMap<&str, i64> = BTreeMap::new();
    for o in &seen {
        *states.entry(o.state).or_default() += 1;
        // A thing that left amux: it is done, and it is of a kind that goes out.
        if o.leaves() && o.state == "done" {
            left += 1;
            match outcomes::signoff(c, o)["by"].as_str() {
                Some("person") => person += 1,
                Some("rule") => rule += 1,
                _ => {}
            }
        }
    }
    let waiting: Vec<Value> = outcomes::waiting(c)?.iter().filter(|o| v.sees(&o.who)).map(|o| o.json(Value::Null)).collect();
    let (stopped, stopped_n) = stops(c, since, v)?;
    let cards: i64 = if v.only.is_none() {
        c.query_row("SELECT COUNT(*) FROM issues WHERE status = 'needsyou' AND deleted IS NULL AND archived = 0", [], |r| r.get(0)).unwrap_or(0)
    } else {
        0
    };
    let mut kinds: Vec<Value> = by_kind.iter().map(|(k, s)| {
        let mut j = s.json();
        (j["key"], j["label"]) = (json!(k), json!(words::category_label(k)));
        j
    }).collect();
    kinds.sort_by_key(|k| std::cmp::Reverse(k["total"].as_i64()));
    let mut team_rows: Vec<Value> = by_team.iter().map(|(name, (s, who))| {
        let mut j = s.json();
        (j["team"], j["members"]) = (json!(name), json!(who.len()));
        j
    }).collect();
    team_rows.sort_by_key(|k| std::cmp::Reverse(k["total"].as_i64()));
    let seal = super::ledger_checkpoint::latest(c)?.map(|k| json!({"at": k.ts, "seq": k.seq, "rows": k.n_rows, "signed": k.signature_ok()}));
    // How much of the range the totals cover, so a half-counted week never reads as a quiet one.
    let counted_from = state.and_then(|s| s.2);
    let reaches = first.is_none_or(|f| counted_from.is_some_and(|c| c <= f.max(from)));
    Ok(json!({
        "since": since, "until": until,
        "workers_active": workers.len(), "people_active": persons.len(),
        "actions": actions, "checks": checks,
        "attributed": {"proven": proven, "named": named, "nobody": nobody},
        "signoff": {"left_amux": left, "person": person, "rule": rule, "neither": left - person - rule},
        "outcomes": states, "waiting": waiting, "waiting_cards": cards,
        "stopped": stopped.iter().take(50).collect::<Vec<_>>(), "stopped_total": stopped_n, "stopped_groups": stopped.len(),
        "by_kind": kinds, "by_team": team_rows, "seal": seal, "scoped": v.only.is_some(), "unread": unread,
        "totals": {"complete": reaches, "counted_from": counted_from, "rows_behind": state.map(|s| (top - s.0).max(0))},
        "measured": state.is_some(), "n_considered": actions + checks,
        "why_unmeasured": if state.is_some() { Value::Null } else { match crate::runtime_jobs::fleet_isolation_reason(crate::runtime_jobs::registry::ids::LEDGER_ROLLUP) {
            Some(switch) => json!(format!("Counting is switched off on this server ({switch}), so there are no totals. Outcomes and Actions still show everything.")),
            None => json!("The totals have not been counted yet. They start within a minute of the server starting."),
        } },
    }))
}

#[derive(Deserialize, Default)]
struct RangeQ {
    since_h: Option<f64>,
}

async fn overview_route(State(state): State<AppState>, h: HeaderMap, Query(q): Query<RangeQ>) -> Response {
    let Some(v) = Viewer::of(&h) else { return not_yours() };
    let (since, until) = window(q.since_h);
    let home = crate::config::amux_home();
    let out = read(&state, move |c| overview(c, &home, since, until, &v).map(Some)).await;
    looked(&state, &h, "ledger.view", "overview").await;
    match out {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => not_found(),
        Err(r) => r,
    }
}

// ── Outcomes ────────────────────────────────────────────────────────────────

#[derive(Deserialize, Default)]
struct OutcomesQ {
    since_h: Option<f64>,
    kind: Option<String>,
    state: Option<String>,
    who: Option<String>,
    team: Option<String>,
    q: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// A code change says what it changed. The queue keeps only the commit id, so
/// the subject is read from the repository, once per commit.
async fn name_changes(items: Option<&mut Vec<Value>>) {
    use std::sync::Mutex;
    static KNOWN: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
    let Some(items) = items else { return };
    let mut want: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let known = |sha: &str| KNOWN.lock().ok().and_then(|k| k.as_ref().and_then(|m| m.get(sha).cloned()));
    for i in items.iter() {
        if let (Some(repo), Some(sha)) = (i["repo"].as_str(), i["sha"].as_str()) {
            if known(sha).is_none() && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                want.entry(repo.into()).or_default().insert(sha.into());
            }
        }
    }
    for (repo, shas) in want {
        let mut args = vec!["-C", repo.as_str(), "log", "--no-walk", "--ignore-missing", "--format=%H%x1f%s"];
        args.extend(shas.iter().map(String::as_str));
        let out = super::session_verbs::run_cmd("git", &args, std::time::Duration::from_secs(5)).await;
        let text = out.filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        if let Ok(mut k) = KNOWN.lock() {
            let k = k.get_or_insert_with(HashMap::new);
            if k.len() > 5_000 {
                k.clear();
            }
            for (sha, subject) in text.lines().filter_map(|l| l.split_once('\u{1f}')) {
                for w in shas.iter().filter(|w| sha.starts_with(w.as_str())) {
                    k.insert(w.clone(), subject.to_string());
                }
            }
        }
    }
    for i in items.iter_mut() {
        if let Some(s) = i["sha"].as_str().and_then(known) {
            i["detail"] = i["title"].take();
            i["title"] = json!(outcomes::clip(&s, 140));
        }
    }
}

fn outcome_json(c: &Connection, o: &outcomes::Outcome) -> Value {
    let mut j = o.json(outcomes::signoff(c, o));
    if o.kind == "land" {
        (j["repo"], j["sha"]) = (json!(o.repo), json!(o.fin));
    }
    j
}

async fn outcomes_route(State(state): State<AppState>, h: HeaderMap, Query(q): Query<OutcomesQ>) -> Response {
    let Some(v) = Viewer::of(&h) else { return not_yours() };
    let (since, until) = window(q.since_h);
    let home = crate::config::amux_home();
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or(0);
    let out = read(&state, move |c| {
        let s = |v: &Option<String>| v.as_deref().unwrap_or("").trim().to_string();
        let (kind, st, who, team, text) = (s(&q.kind), s(&q.state), s(&q.who), s(&q.team), s(&q.q).to_lowercase());
        let (all, unread) = outcomes::list(c, &home, since, until, &kind);
        let mut teams: HashMap<String, String> = HashMap::new();
        let hits: Vec<_> = all
            .into_iter()
            .filter(|o| v.sees(&o.who) && (st.is_empty() || o.state == st) && (who.is_empty() || o.who == words::norm(&who)))
            .filter(|o| text.is_empty() || format!("{} {} {}", o.title, o.id, o.who).to_lowercase().contains(&text) || o.fin.to_lowercase().contains(&text))
            .filter(|o| team.is_empty() || *teams.entry(o.who.clone()).or_insert_with(|| team_of(&home, o.who.trim_start_matches("worker:"))) == team)
            .collect();
        let total = hits.len();
        let page: Vec<Value> = hits.iter().skip(offset).take(limit).map(|o| outcome_json(c, o)).collect();
        Ok(Some(json!({"outcomes": page, "total": total, "next_offset": if offset + limit < total { Some(offset + limit) } else { None },
            "kinds": outcomes::KINDS.iter().map(|k| (k.0, k.2)).collect::<Vec<_>>(),
            "unread": unread, "measured": true, "n_considered": total})))
    })
    .await;
    looked(&state, &h, "ledger.view", "outcomes").await;
    match out {
        Ok(Some(mut v)) => {
            name_changes(v["outcomes"].as_array_mut()).await;
            Json(v).into_response()
        }
        Ok(None) => not_found(),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct StoryQ {
    #[serde(rename = "ref")]
    reference: String,
}

/// One outcome's story for a reader, or `None` when there is none they may see.
pub fn story(c: &Connection, home: &Path, reference: &str, v: &Viewer) -> rusqlite::Result<Option<Value>> {
    let Some(o) = outcomes::find(c, home, reference)?.filter(|o| v.sees(&o.who)) else { return Ok(None) };
    let mut s = outcomes::story(c, &o, &|w| v.sees(w), v.text)?;
    s["outcome"] = outcome_json(c, &o);
    Ok(Some(s))
}

/// [`story`], with a code change's own words for a title.
pub async fn named_story(state: &AppState, reference: String, v: Viewer) -> Result<Option<Value>, Response> {
    let home = crate::config::amux_home();
    let mut out = read(state, move |c| story(c, &home, &reference, &v)).await?;
    if let Some(s) = out.as_mut() {
        let mut one = vec![s["outcome"].take()];
        name_changes(Some(&mut one)).await;
        s["outcome"] = one.remove(0);
    }
    Ok(out)
}

async fn story_route(State(state): State<AppState>, h: HeaderMap, Query(q): Query<StoryQ>) -> Response {
    let Some(v) = Viewer::of(&h) else { return not_yours() };
    let what = q.reference.chars().take(120).collect::<String>();
    match named_story(&state, q.reference, v).await {
        Ok(Some(s)) => {
            looked(&state, &h, "ledger.view", &what).await;
            Json(s).into_response()
        }
        Ok(None) => not_found(),
        Err(r) => r,
    }
}

// ── Every action ────────────────────────────────────────────────────────────

#[derive(Deserialize, Default, Clone)]
pub struct EventsQ {
    pub since_h: Option<f64>,
    /// Epoch ms, exclusive: the next page.
    pub before: Option<i64>,
    pub who: Option<String>,
    pub team: Option<String>,
    pub category: Option<String>,
    pub verdict: Option<String>,
    pub trust: Option<String>,
    pub trace: Option<String>,
    pub connector: Option<String>,
    pub q: Option<String>,
    /// `1` includes amux's own checks.
    pub checks: Option<String>,
    pub limit: Option<usize>,
}

pub fn events(c: &Connection, home: &Path, q: &EventsQ, v: &Viewer) -> rusqlite::Result<Value> {
    let s = |v: &Option<String>| v.as_deref().unwrap_or("").trim().to_string();
    let (since, _) = window(q.since_h);
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let (who, team, cat, verdict, trust, trace, conn, text) =
        (s(&q.who), s(&q.team), s(&q.category), s(&q.verdict), s(&q.trust), s(&q.trace), s(&q.connector).to_lowercase(), s(&q.q).to_lowercase());
    let checks = s(&q.checks) == "1" || cat == "check";
    let who = if who.is_empty() { who } else { words::norm(&who) };
    let mut teams: HashMap<String, bool> = HashMap::new();
    let mut keep = |r: &Row| {
        let (actor, t) = words::who(r);
        v.sees_row(r)
            && (who.is_empty() || actor == who)
            && (trust.is_empty() || t.as_str() == trust)
            && (verdict.is_empty() || words::verdict(r) == verdict)
            && { let k = words::category(r); (cat.is_empty() || k == cat) && (checks || k != "check") }
            && (conn.is_empty() || words::connector(r).is_some_and(|x| x.to_lowercase() == conn))
            && (team.is_empty() || *teams.entry(actor.clone()).or_insert_with(|| team_of(home, actor.trim_start_matches("worker:")) == team))
            && (text.is_empty()
                || [Some(&actor), r.action.as_ref(), r.resource.as_ref(), r.outcome.as_ref(), r.trace_id.as_ref()]
                    .into_iter().flatten().any(|x| x.to_lowercase().contains(&text))
                || words::phrase(r).to_lowercase().contains(&text))
    };
    // Receipts that only say "allowed" are three rows in four; they are left in
    // the table unless asked for.
    let quiet = if checks { "" } else { " AND NOT (kind = 'policy' AND decision = 'allow')" };
    // One index walk per name an actor is stored under.
    let mut walks: Vec<(&str, String)> = vec![];
    if !trace.is_empty() {
        walks.push(("trace_id = ?1", trace));
    } else if !who.is_empty() {
        for name in [Some(who.as_str()), who.strip_prefix("worker:"), (who == "owner").then_some("owner-token"), (who == "anonymous").then_some("api-anonymous")].into_iter().flatten() {
            walks.push(("actor = ?1", name.into()));
            if name != "anonymous" {
                walks.push(("claimed = ?1", name.into()));
            }
        }
    } else {
        walks.push(("?1 = ''", String::new()));
    }
    let mut before = q.before.unwrap_or(i64::MAX);
    let mut hits: Vec<Row> = vec![];
    let (mut read, mut ended) = (0usize, false);
    for _ in 0..SCANS {
        let mut batch: Vec<Row> = vec![];
        let mut floor = i64::MIN;
        for (pred, key) in &walks {
            let got = words::rows(c, &format!("{pred} AND ts >= ?2 AND ts < ?3{quiet} ORDER BY ts DESC LIMIT ?4"), &[key, &since, &before, &SCAN])?;
            if got.len() as i64 == SCAN {
                // This walk stopped early: nothing older than here is complete.
                floor = floor.max(got.last().map(|r| r.ts).unwrap_or(i64::MIN));
            }
            batch.extend(got);
        }
        // A millisecond cut in half is read again by the next scan.
        batch.retain(|r| r.ts > floor);
        batch.sort_by_key(|r| std::cmp::Reverse((r.ts, r.seq)));
        batch.dedup_by_key(|r| r.seq);
        read += batch.len();
        hits.extend(batch.into_iter().filter(|r| keep(r)));
        if floor == i64::MIN {
            ended = true;
            break;
        }
        before = floor + 1;
        if hits.len() > limit {
            break;
        }
    }
    let mut next = (!ended).then_some(before);
    if hits.len() > limit {
        // Never end a page inside one millisecond: the cursor is a time.
        let cut = hits[limit - 1].ts;
        let n = hits.iter().position(|r| r.ts < cut).unwrap_or(hits.len());
        if n < hits.len() || !ended {
            next = Some(cut);
        }
        hits.truncate(n);
    }
    Ok(json!({
        "events": hits.iter().map(|r| words::brief(r, &super::attribution::label)).collect::<Vec<_>>(),
        "next_before": next, "searched_back_to": if ended { since } else { before },
        "categories": words::CATEGORIES,
        "measured": true, "n_considered": read,
    }))
}

async fn events_route(State(state): State<AppState>, h: HeaderMap, Query(q): Query<EventsQ>) -> Response {
    let Some(v) = Viewer::of(&h) else { return not_yours() };
    let home = crate::config::amux_home();
    let out = read(&state, move |c| events(c, &home, &q, &v).map(Some)).await;
    looked(&state, &h, "ledger.view", "events").await;
    match out {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => not_found(),
        Err(r) => r,
    }
}

// ── One action ──────────────────────────────────────────────────────────────

fn gone(what: &str, why: &str) -> Value {
    json!({"title": what, "kind": "gone", "text": why})
}

/// What changed on a record: the fields that differ between two snapshots.
fn changed(before: &Value, after: &Value) -> Vec<Value> {
    let (Some(a), Some(b)) = (before.as_object(), after.as_object()) else { return vec![] };
    let show = |v: Option<&Value>| match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    };
    b.keys()
        .chain(a.keys().filter(|k| !b.contains_key(*k)))
        .filter(|k| a.get(*k) != b.get(*k) && !matches!(k.as_str(), "rev" | "version" | "updated" | "updated_at"))
        .map(|k| json!({"title": k.replace('_', " "), "kind": "diff",
            "before": super::session_verbs::redact_secrets(&show(a.get(k))), "after": super::session_verbs::redact_secrets(&show(b.get(k)))}))
        .take(20)
        .collect()
}

/// What the actor saw and did, from the store that keeps it.
pub fn evidence(c: &Connection, r: &Row, text_ok: bool) -> rusqlite::Result<Vec<Value>> {
    let mut out = vec![];
    let id = r.source_id.as_deref().unwrap_or("");
    let working = "The working copy of this has aged out. The record of who, what and when stays, with the hash of the answer.";
    match r.source_table.as_deref() {
        Some("_amux_interactions") => {
            type Kept = (String, String, Option<i64>, String);
            let kept: Option<Kept> = c
                .query_row("SELECT method, path, status, acknowledgement FROM _amux_interactions WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .optional()?;
            match kept {
                None => out.push(gone("The request and its answer", working)),
                Some((method, path, status, ack)) => {
                    let same = r.output_hash.as_deref().map(|h| h == ledger::sha256_hex(ack.as_bytes()));
                    let mut b = text_block("The request and its answer", &format!("{method} {path}\nAnswered {}\n{ack}", status.map(|s| s.to_string()).unwrap_or_else(|| "nothing".into())));
                    b["matches_record"] = json!(same);
                    out.push(b);
                }
            }
            let mut st = c.prepare_cached(
                "SELECT s.id, s.entity_type, s.entity_id, s.payload, s.mutation FROM _amux_interaction_effects e
                   JOIN _amux_state_events s ON s.id = e.event_id WHERE e.interaction_id = ?1 ORDER BY s.id LIMIT 20",
            )?;
            type Effect = (i64, String, String, Option<String>, String);
            let effects: Vec<Effect> = st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
            for (eid, kind, entity, payload, _) in effects.into_iter().filter(|_| text_ok) {
                let Some(after) = payload.and_then(|p| serde_json::from_str::<Value>(&p).ok()) else { continue };
                let before: Option<String> = c
                    .query_row(
                        "SELECT payload FROM _amux_state_events WHERE entity_type = ?1 AND entity_id = ?2 AND id < ?3 AND payload IS NOT NULL ORDER BY id DESC LIMIT 1",
                        params![kind, entity, eid],
                        |r| r.get(0),
                    )
                    .optional()?;
                match before.and_then(|b| serde_json::from_str::<Value>(&b).ok()) {
                    Some(b) => out.extend(changed(&b, &after).into_iter().map(|mut d| {
                        d["title"] = json!(format!("{} {entity}: {}", words::item_word(&kind), d["title"].as_str().unwrap_or("")));
                        d
                    })),
                    None => out.push(text_block(&format!("{kind} {entity}, as it was saved"), &serde_json::to_string_pretty(&after).unwrap_or_default())),
                }
            }
        }
        Some("_amux_policy_receipts") => {
            let why: Option<String> = c.query_row("SELECT rationale FROM _amux_policy_receipts WHERE id = ?1", [id], |r| r.get(0)).optional()?;
            out.push(why.map(|w| text_block("Why the policy decided this", &w)).unwrap_or_else(|| gone("Why the policy decided this", working)));
        }
        Some("schedule_audit") => {
            let kept: Option<(String, String, String)> = c
                .query_row("SELECT field, COALESCE(old_value,''), COALESCE(new_value,'') FROM schedule_audit WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            match kept {
                Some((field, before, after)) if text_ok => out.push(json!({"title": format!("What changed: {}", field.replace('_', " ")), "kind": "diff", "before": before, "after": after})),
                Some(_) => {}
                None => out.push(gone("What changed", working)),
            }
        }
        _ => {}
    }
    if let Some((kind, item)) = r.resource.as_deref().and_then(|x| x.strip_prefix("item:")).and_then(|x| x.split_once(':')) {
        let mut st = c.prepare_cached(
            "SELECT proposal, final, reason, content_captured, review FROM decision_records WHERE kind = ?1 AND item_id = ?2
              ORDER BY ABS(decided_at * 1000 - ?3) LIMIT 1",
        )?;
        type Rec = (String, String, String, bool, String);
        let rec: Option<Rec> = st.query_row(params![kind, item, r.ts], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).optional()?;
        if let Some((proposal, fin, reason, captured, review)) = rec.filter(|_| text_ok) {
            if captured && !fin.is_empty() && fin != proposal {
                out.push(json!({"title": "What was proposed and what was decided", "kind": "diff", "before": proposal, "after": fin}));
            } else if captured && !proposal.is_empty() {
                out.push(text_block("What was decided on", &proposal));
            }
            if !reason.is_empty() {
                out.push(text_block("The reason given", &reason));
            }
            let shown = serde_json::from_str::<Value>(&review).ok().and_then(|v| v["shown_ms"].as_i64());
            if let Some(ms) = shown {
                out.push(text_block("How long it was on their screen", &format!("{:.0} seconds, as their screen reported it", ms as f64 / 1000.0)));
            }
        }
    }
    if let (true, Some(span)) = (text_ok && outcomes::has_sent(c), r.span_id.as_deref()) {
        // A send's delivery is the span under the send.
        let mut st = c.prepare_cached("SELECT id, session, text FROM cmd_history WHERE trace_id = ?1 AND parent_span_id = ?2 LIMIT 5")?;
        let sent: Vec<(i64, String, String)> = st.query_map(params![r.trace_id, span], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
        out.extend(sent.iter().map(|(id, to, text)| text_block(&format!("The message to {to} (MSG-{id})"), text)));
    }
    if words::category(r) == "browser" {
        let who = words::who(r).0;
        let (at, w) = (r.ts as f64 / 1000.0, who.trim_start_matches("worker:"));
        let mut st = c.prepare_cached(
            "SELECT id, type, data FROM session_events WHERE ts BETWEEN ?1 AND ?2 AND +session = ?3 AND type >= 'browser.' AND type < 'browser/'
              ORDER BY ABS(ts - ?4) LIMIT 12",
        )?;
        let seen: Vec<(i64, String, Option<String>)> =
            st.query_map(params![at - 45.0, at + 15.0, w, at], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
        if seen.is_empty() {
            out.push(gone("The page", "No page state was kept for this step."));
        }
        let mut pages = vec![];
        for (id, kind, data) in seen {
            let d: Value = data.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null);
            if d["screenshot"].is_string() {
                out.push(json!({"title": "The page at that moment", "kind": "image", "id": id, "text": d["url"]}));
            }
            let url = d["url_after"].as_str().or(d["url"].as_str()).unwrap_or("");
            pages.push(format!("{} {url} {}", kind.trim_start_matches("browser."), d["title"].as_str().unwrap_or("")).trim().to_string());
        }
        if !pages.is_empty() && text_ok {
            out.push(text_block("Browser steps within a minute of this", &pages.join("\n")));
        }
    }
    Ok(out)
}

pub fn event(c: &Connection, id: &str, v: &Viewer) -> rusqlite::Result<Option<Value>> {
    let Some(r) = words::rows(c, "event_id = ?1", &[&id])?.into_iter().next().filter(|r| v.sees_row(r)) else { return Ok(None) };
    let label = |a: &str| super::attribution::label(a);
    let link = |r: &Row| {
        if v.sees_row(r) {
            words::brief(r, &label)
        } else {
            json!({"at": r.ts, "who_label": "Someone outside your access", "what": format!("took a step ({})", words::category_label(words::category(r)).to_lowercase()), "hidden": true})
        }
    };
    let (mut back, mut on) = (vec![], vec![]);
    let mut asked = Value::Null;
    if let Some(t) = &r.trace_id {
        if let Some(p) = &r.parent_span_id {
            back = words::rows(c, "trace_id = ?1 AND span_id = ?2 AND event_id <> ?3 LIMIT 3", &[t, p, &r.event_id])?;
            let m: Option<(i64, i64, String, String, String)> = if outcomes::has_sent(c) && v.text {
                c.query_row("SELECT id, ts, session, text, COALESCE(NULLIF(source_ref,''), source_kind, '') FROM cmd_history WHERE trace_id = ?1 AND span_id = ?2 LIMIT 1", [t, p],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                .optional()?
            } else {
                None
            };
            if let Some((id, at, to, text, from)) = m {
                asked = json!({"at": at, "to": to, "from": from, "message": text_block(&format!("The message this follows from (MSG-{id})"), &text)});
            }
        }
        if let Some(s) = &r.span_id {
            on = words::rows(c, "trace_id = ?1 AND parent_span_id = ?2 ORDER BY ts LIMIT 50", &[t, s])?;
        }
    }
    if let Some(p) = &r.parent_event_id {
        back.extend(words::rows(c, "event_id = ?1", &[p])?);
    }
    let covering: Option<(i64, i64)> = c
        .query_row("SELECT seq, ts FROM _amux_ledger_checkpoints WHERE seq >= ?1 ORDER BY seq LIMIT 1", [r.seq], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let proof = ledger::proof(c, r.seq)?.unwrap_or(Value::Null);
    let origin = r.parent_span_id.is_none() && r.parent_event_id.is_none();
    Ok(Some(json!({
        "event": words::brief(&r, &label),
        "raw": {"kind": r.kind, "action": r.action, "resource": r.resource, "actor": r.actor, "claimed": r.claimed,
                "authority": r.authority, "decision": r.decision, "outcome": r.outcome, "trace_id": r.trace_id},
        "came_from": back.iter().map(link).collect::<Vec<_>>(), "asked": asked, "is_origin": origin,
        "led_to": on.iter().filter(|x| words::category(x) != "check").map(link).collect::<Vec<_>>(),
        "evidence": evidence(c, &r, v.text)?,
        "proof": {"hash": proof["hash"], "matches": proof["matches"], "redacted": proof["redacted"],
                  "sealed": !proof["hash"].is_null(), "signed_at": covering.map(|c| c.1)},
        "measured": true, "n_considered": 1,
    })))
}

#[derive(Deserialize)]
struct IdQ {
    id: String,
}

async fn event_route(State(state): State<AppState>, h: HeaderMap, Query(q): Query<IdQ>) -> Response {
    let Some(v) = Viewer::of(&h) else { return not_yours() };
    let what = format!("event {}", q.id.chars().take(80).collect::<String>());
    match read(&state, move |c| event(c, &q.id, &v)).await {
        Ok(Some(e)) => {
            looked(&state, &h, "ledger.view", &what).await;
            Json(e).into_response()
        }
        Ok(None) => not_found(),
        Err(r) => r,
    }
}

/// A screenshot a browser step kept: only a file its own event names, only
/// inside the screenshots folder.
pub fn image_path(c: &Connection, home: &Path, id: i64, v: &Viewer) -> rusqlite::Result<Option<PathBuf>> {
    let row: Option<(String, Option<String>)> =
        c.query_row("SELECT session, data FROM session_events WHERE id = ?1 AND type >= 'browser.' AND type < 'browser/'", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((_, data)) = row.filter(|r| v.text && v.sees(&format!("worker:{}", r.0))) else { return Ok(None) };
    let d: Value = data.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null);
    let root = home.join("browser-screenshots").canonicalize().ok();
    Ok(d["screenshot"].as_str().and_then(|p| Path::new(p).canonicalize().ok()).filter(|p| root.is_some_and(|r| p.starts_with(r))))
}

async fn image_route(State(state): State<AppState>, h: HeaderMap, Query(q): Query<IdQ>) -> Response {
    let Some(v) = Viewer::of(&h) else { return not_yours() };
    let id = q.id.parse::<i64>().unwrap_or(-1);
    let home = crate::config::amux_home();
    let path = match state.store.read_async(move |c| Ok(image_path(c, &home, id, &v)?)).await {
        Ok(Some(p)) => p,
        Ok(None) => return not_found(),
        Err(e) => return refuse(StatusCode::SERVICE_UNAVAILABLE, "ledger_unread", &e.to_string()),
    };
    let kind = if path.extension().is_some_and(|e| e == "png") { "image/png" } else { "image/jpeg" };
    match tokio::fs::read(&path).await {
        Ok(b) => ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "private, max-age=600")], b).into_response(),
        Err(_) => not_found(),
    }
}

#[cfg(test)]
#[path = "ledger_view_tests.rs"]
mod tests;
