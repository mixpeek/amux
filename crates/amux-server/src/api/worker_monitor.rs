//! A worker's Monitoring tab: what it used, what it did and what failed, over one
//! range, from readings amux already stores. Nothing here starts a probe.
//!
//! `GET /api/sessions/{name}/monitoring?since_h=24` has one column per graph, the
//! totals and the latest failures. `.../monitoring/moment?from=&to=` is what the
//! worker was running in a stretch of it.
//!
//! The paths sit under the worker, not under `/api/metrics`, so a person limited
//! to some workers reads theirs and is refused the rest by the rule every other
//! worker path already has (`org::authorize_local_member_request`).
//!
//! Three sources, each with its own `measured`: a worker whose CLI sends no
//! telemetry has no tool calls to count, and that must not read as "none failed".

use super::measured::{measured, unmeasured};
use super::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};

/// `worker_resource_samples` keeps seven days.
const MAX_H: f64 = 168.0;
const PROBLEMS: usize = 12;
const DOING: usize = 20;

/// A tool call is one row: the CLI's own `tool_result`, or the hook's row, which
/// has no event name and absorbs the `tool_result` of the same call
/// (`cli_telemetry.rs`). A call that failed never reaches the hook.
const IS_CALL: &str = "COALESCE(event_name,'') IN ('','tool_result')";

/// `json_extract` fails the whole read on one row that is not JSON, and SQLite does
/// not promise to test `json_valid` first in a WHERE, so the test is in the value.
const DETAIL: &str = "(CASE WHEN json_valid(detail) THEN detail ELSE '{}' END)";

/// Seconds per point: about 150 points whatever the range.
fn step_for(hours: f64) -> i64 {
    if hours <= 3.0 {
        60
    } else if hours <= 24.0 {
        600
    } else {
        3600
    }
}

fn rfc(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).unwrap_or_default().to_rfc3339()
}

fn round(v: f64, places: i32) -> f64 {
    let k = 10f64.powi(places);
    (v * k).round() / k
}

/// One range cut into equal steps.
struct Range {
    from: i64,
    to: i64,
    step: i64,
}

impl Range {
    fn len(&self) -> usize {
        ((self.to - self.from) / self.step) as usize + 1
    }
    fn at(&self, ts: i64) -> Option<usize> {
        (ts >= self.from && ts <= self.to).then(|| ((ts - self.from) / self.step) as usize)
    }
}

fn source(n: rusqlite::Result<usize>, none: &str) -> Value {
    match n {
        Ok(0) => unmeasured(json!({}), none),
        Ok(n) => measured(json!({}), n),
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "worker_monitor_source_unread",
                "a source of a worker's Monitoring tab could not be read");
            unmeasured(json!({}), &format!("not readable: {e}"))
        }
    }
}

fn resources(c: &Connection, w: &str, r: &Range, out: &mut Value) -> rusqlite::Result<usize> {
    let (mut cores, mut mem, mut procs) = (vec![None; r.len()], vec![None; r.len()], vec![None; r.len()]);
    // The highest reading of each step: an average hides the spike the graph is read for.
    let mut st = c.prepare(
        "SELECT (CAST(strftime('%s',ts) AS INTEGER)-?3)/?4, MAX(cpu_pct), MAX(rss_kb), MAX(n_procs), COUNT(*)
           FROM worker_resource_samples
          WHERE session=?1 AND ts>=strftime('%Y-%m-%dT%H:%M:%S',?3,'unixepoch') AND ts<=strftime('%Y-%m-%dT%H:%M:%S',?2,'unixepoch')
          GROUP BY 1",
    )?;
    let rows = st.query_map(params![w, r.to, r.from, r.step], |x| {
        Ok((x.get::<_, i64>(0)?, x.get::<_, f64>(1)?, x.get::<_, i64>(2)?, x.get::<_, i64>(3)?, x.get::<_, i64>(4)?))
    })?;
    let mut n = 0;
    for row in rows {
        let (i, cpu, rss, p, k) = row?;
        n += k as usize;
        if let Some(i) = usize::try_from(i).ok().filter(|i| *i < cores.len()) {
            cores[i] = Some(round(cpu / 100.0, 2));
            mem[i] = Some(round(rss as f64 / 1_048_576.0, 2));
            procs[i] = Some(p);
        }
    }
    out["cores"] = json!(cores);
    out["memory_gb"] = json!(mem);
    out["processes"] = json!(procs);
    Ok(n)
}

/// From the ledger, for a CLI that does not say what a request cost. One that
/// does is counted in `activity`: the ledger prices by a built-in rate per model
/// family, which charged a claude-opus-5-6 request $17.69 where the CLI said
/// $4.71 (2026-12-26).
fn spend(c: &Connection, w: &str, r: &Range, out: &mut Value, totals: &mut Value) -> rusqlite::Result<usize> {
    let mut st = c.prepare("SELECT ts, output, cost_usd FROM token_ledger WHERE session=?1 AND ts>=?2 AND ts<=?3")?;
    let rows = st.query_map(params![w, r.from, r.to], |x| Ok((x.get::<_, i64>(0)?, x.get::<_, i64>(1)?, x.get::<_, f64>(2)?)))?;
    let (mut tokens, mut usd) = (vec![0i64; r.len()], vec![0f64; r.len()]);
    let mut n = 0;
    for row in rows {
        let (ts, t, u) = row?;
        n += 1;
        if let Some(i) = r.at(ts) {
            tokens[i] += t;
            usd[i] += u;
        }
    }
    if n > 0 {
        spent(out, totals, &tokens, &usd, "ledger");
    }
    Ok(n)
}

fn spent(out: &mut Value, totals: &mut Value, tokens: &[i64], usd: &[f64], from: &str) {
    totals["output_tokens"] = json!(tokens.iter().sum::<i64>());
    totals["cost_usd"] = json!(round(usd.iter().sum(), 2));
    totals["cost_from"] = json!(from);
    out["output_tokens"] = json!(tokens);
    out["cost_usd"] = json!(usd.iter().map(|v| round(*v, 4)).collect::<Vec<_>>());
}

fn activity(c: &Connection, w: &str, r: &Range, out: &mut Value, totals: &mut Value) -> rusqlite::Result<usize> {
    let mut st = c.prepare(&format!(
        "WITH e AS (SELECT (CAST(strftime('%s',created_at) AS INTEGER)-?4)/?5 AS i, {IS_CALL} AS is_call, event_name AS ev,
                           {DETAIL} AS d
                      FROM _amux_tool_events WHERE worker_id=?1 AND created_at>=?2 AND created_at<=?3)
         SELECT i, SUM(is_call), SUM(is_call AND json_extract(d,'$.ok')=0), SUM(ev='api_error'),
                SUM(ev='api_request'), SUM(CASE WHEN ev='api_request' THEN json_extract(d,'$.duration_ms') END),
                SUM(CASE WHEN ev='api_request' THEN json_extract(d,'$.output_tokens') END),
                SUM(CASE WHEN ev='api_request' THEN json_extract(d,'$.cost_usd') END)
           FROM e GROUP BY i"
    ))?;
    let rows = st.query_map(params![w, rfc(r.from), rfc(r.to), r.from, r.step], |x| {
        let n = |k: usize| Ok::<i64, rusqlite::Error>(x.get::<_, Option<i64>>(k)?.unwrap_or(0));
        Ok((n(0)?, [n(1)?, n(2)?, n(3)?, n(4)?], x.get::<_, Option<f64>>(5)?.unwrap_or(0.0), n(6)?, x.get::<_, Option<f64>>(7)?))
    })?;
    let mut counts = vec![[0i64; 4]; r.len()];
    let mut wait = vec![None; r.len()];
    let (mut sum, mut ms) = ([0i64; 4], 0.0);
    let (mut tokens, mut usd, mut priced) = (vec![0i64; r.len()], vec![0f64; r.len()], false);
    for row in rows {
        let (i, k, t, out_tokens, cost) = row?;
        if let Some(i) = usize::try_from(i).ok().filter(|i| *i < counts.len()) {
            counts[i] = k;
            wait[i] = (k[3] > 0).then(|| round(t / k[3] as f64 / 1000.0, 1));
            (0..4).for_each(|j| sum[j] += k[j]);
            ms += t;
            tokens[i] = out_tokens;
            usd[i] = cost.unwrap_or(0.0);
            priced |= cost.is_some();
        }
    }
    if priced {
        spent(out, totals, &tokens, &usd, "cli");
    }
    let [calls, failed, api_errors, requests] = sum;
    let n = (calls + api_errors + requests) as usize;
    if n > 0 {
        let col = |j: usize| json!(counts.iter().map(|k| k[j]).collect::<Vec<_>>());
        out["tool_calls"] = col(0);
        out["tool_failed"] = col(1);
        out["model_wait_s"] = json!(wait);
        totals["tool_calls"] = json!(calls);
        totals["tool_failed"] = json!(failed);
        totals["model_errors"] = json!(api_errors);
        totals["model_requests"] = json!(requests);
        totals["model_wait_s"] = json!((requests > 0).then(|| round(ms / requests as f64 / 1000.0, 1)));
    }
    Ok(n)
}

/// The latest failures: a tool that failed, or a model request that did. The
/// command is not sent, only what the tool is and what it said.
fn problems(c: &Connection, w: &str, r: &Range) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare(&format!(
        "SELECT CAST(strftime('%s',created_at) AS INTEGER), event_name='api_error', tool,
                json_extract({DETAIL},'$.error'), json_extract({DETAIL},'$.duration_ms'), json_extract({DETAIL},'$.status_code')
           FROM _amux_tool_events
          WHERE worker_id=?1 AND created_at>=?2 AND created_at<=?3
            AND (event_name='api_error' OR ({IS_CALL} AND json_extract({DETAIL},'$.ok')=0))
          ORDER BY created_at DESC LIMIT ?4"
    ))?;
    let rows = st.query_map(params![w, rfc(r.from), rfc(r.to), PROBLEMS as i64], |x| {
        let model = x.get::<_, Option<bool>>(1)?.unwrap_or(false);
        Ok(json!({
            "ts": x.get::<_, i64>(0)?, "kind": if model { "model" } else { "tool" },
            "tool": if model { Value::Null } else { json!(x.get::<_, String>(2)?) },
            "error": x.get::<_, Option<String>>(3)?, "ms": x.get::<_, Option<f64>>(4)?, "status": x.get::<_, Option<i64>>(5)?,
        }))
    })?;
    rows.collect()
}

fn report(c: &Connection, w: &str, since_h: f64, to: i64) -> Value {
    let step = step_for(since_h);
    // On the step, so a refresh moves no reading from one point to the next.
    let from = (to - (since_h * 3600.0) as i64).div_euclid(step) * step;
    let r = Range { from, to, step };
    let (mut series, mut totals) = (json!({}), json!({}));
    let used = resources(c, w, &r, &mut series);
    let did = activity(c, w, &r, &mut series, &mut totals);
    let cost = if totals["cost_from"] == "cli" {
        Ok(totals["model_requests"].as_u64().unwrap_or(0) as usize)
    } else {
        spend(c, w, &r, &mut series, &mut totals)
    };
    let sources = json!({
        "resources": source(used, "it did not run in this range"),
        "spend": source(cost, "no model use recorded in this range"),
        "activity": source(did, "its CLI reported no tool calls or model requests in this range"),
    });
    let (problems, problems_unread) = match problems(c, w, &r) {
        Ok(p) => (p, Value::Null),
        Err(e) => (Vec::new(), json!(e.to_string())),
    };
    let n: u64 = ["resources", "spend", "activity"].iter().filter_map(|k| sources[*k]["n_considered"].as_u64()).sum();
    let body = json!({
        "worker": w, "since_h": since_h, "from": from, "to": to, "step_s": step,
        "ts": (0..r.len() as i64).map(|i| from + i * step).collect::<Vec<_>>(),
        "series": series, "levels": {}, "totals": totals, "sources": sources,
        "problems": problems, "problems_unread": problems_unread,
    });
    if n == 0 {
        unmeasured(body, "nothing is recorded for this worker in this range")
    } else {
        measured(body, n as usize)
    }
}

/// What the worker was running between two times, longest first.
fn doing(c: &Connection, w: &str, from: i64, to: i64) -> rusqlite::Result<Value> {
    // A row is written when the call ends, so one that ran through the stretch
    // ends up to two hours after it.
    let mut st = c.prepare(&format!(
        "SELECT CAST(strftime('%s',created_at) AS INTEGER), tool, json_extract({DETAIL},'$.duration_ms'),
                json_extract({DETAIL},'$.ok'), json_extract({DETAIL},'$.error')
           FROM _amux_tool_events
          WHERE worker_id=?1 AND created_at>=?2 AND created_at<=?3 AND {IS_CALL}"
    ))?;
    let rows = st.query_map(params![w, rfc(from), rfc(to.saturating_add(7200))], |x| {
        Ok((x.get::<_, i64>(0)?, x.get::<_, String>(1)?, x.get::<_, Option<f64>>(2)?, x.get::<_, Option<bool>>(3)?, x.get::<_, Option<String>>(4)?))
    })?;
    let mut calls = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    calls.retain(|k| k.0 - (k.2.unwrap_or(0.0) / 1000.0) as i64 <= to);
    calls.sort_by(|a, b| b.2.unwrap_or(0.0).total_cmp(&a.2.unwrap_or(0.0)).then(a.0.cmp(&b.0)));
    let n = calls.len();
    let shown: Vec<Value> = calls
        .into_iter()
        .take(DOING)
        .map(|(ended, tool, ms, ok, error)| json!({"ended": ended, "tool": tool, "ms": ms, "ok": ok, "error": error}))
        .collect();
    let body = json!({"from": from, "to": to, "calls": shown});
    Ok(if n == 0 { unmeasured(body, "no tool call was recorded then") } else { measured(body, n) })
}

fn bad_name(name: &str) -> Option<Response> {
    (!super::session_verbs::valid_session_name(name))
        .then(|| (StatusCode::BAD_REQUEST, Json(unmeasured(json!({"error": "not a worker name"}), "no worker was named"))).into_response())
}

async fn answer<F>(state: AppState, f: F) -> Response
where
    F: FnOnce(&Connection) -> anyhow::Result<Value> + Send + 'static,
{
    match state.store.read_async(f).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "worker_monitor_unread", "a worker's Monitoring tab could not be read");
            (StatusCode::SERVICE_UNAVAILABLE, Json(unmeasured(json!({"error": e.to_string()}), "the readings could not be read"))).into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct MonitoringQuery {
    since_h: Option<f64>,
}

/// GET /api/sessions/{name}/monitoring?since_h=24
pub async fn monitoring(State(state): State<AppState>, Path(name): Path<String>, Query(q): Query<MonitoringQuery>) -> Response {
    if let Some(no) = bad_name(&name) {
        return no;
    }
    let since_h = q.since_h.filter(|h| h.is_finite()).unwrap_or(24.0).clamp(1.0, MAX_H);
    let to = chrono::Utc::now().timestamp();
    answer(state, move |c| Ok(report(c, &name, since_h, to))).await
}

#[derive(Deserialize)]
pub struct MomentQuery {
    from: i64,
    to: i64,
}

/// GET /api/sessions/{name}/monitoring/moment?from=&to= (unix seconds)
pub async fn moment(State(state): State<AppState>, Path(name): Path<String>, Query(q): Query<MomentQuery>) -> Response {
    if let Some(no) = bad_name(&name) {
        return no;
    }
    let (from, to) = (q.from.min(q.to), q.from.max(q.to));
    let from = from.max(to.saturating_sub((MAX_H * 3600.0) as i64));
    answer(state, move |c| Ok(doing(c, &name, from, to)?)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_340_400; // on the hour

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE worker_resource_samples (session TEXT, ts TEXT, rss_kb INTEGER, cpu_pct REAL, n_procs INTEGER);
             CREATE TABLE token_ledger (ts INTEGER, session TEXT, output INTEGER, cost_usd REAL);
             CREATE TABLE _amux_tool_events (worker_id TEXT, tool TEXT, detail TEXT, created_at TEXT, event_name TEXT);",
        )
        .unwrap();
        c
    }
    fn sample(c: &Connection, w: &str, ago: i64, rss_kb: i64, cpu: f64) {
        let ts = chrono::DateTime::from_timestamp(NOW - ago, 0).unwrap().format("%Y-%m-%dT%H:%M:%S").to_string();
        c.execute("INSERT INTO worker_resource_samples VALUES (?1,?2,?3,?4,3)", params![w, ts, rss_kb, cpu]).unwrap();
    }
    fn event(c: &Connection, w: &str, ago: i64, name: Option<&str>, tool: &str, detail: &str) {
        c.execute("INSERT INTO _amux_tool_events VALUES (?1,?2,?3,?4,?5)", params![w, tool, detail, rfc(NOW - ago), name]).unwrap();
    }
    fn seen(v: &Value) -> Vec<f64> {
        v.as_array().unwrap().iter().filter_map(|x| x.as_f64()).filter(|x| *x != 0.0).collect()
    }

    #[test]
    fn a_step_keeps_its_worst_reading_and_a_stopped_worker_is_a_gap() {
        let c = db();
        sample(&c, "w", 7200, 1_048_576, 50.0);
        sample(&c, "w", 7170, 2_097_152, 350.0);
        sample(&c, "other", 60, 9_999_999, 900.0);
        let v = report(&c, "w", 24.0, NOW);
        assert_eq!(seen(&v["series"]["cores"]), [3.5]);
        assert_eq!(seen(&v["series"]["memory_gb"]), [2.0]);
        assert_eq!(v["series"]["cores"].as_array().unwrap().last().unwrap(), &Value::Null);
        assert_eq!(v["series"]["cores"].as_array().unwrap().len(), v["ts"].as_array().unwrap().len());
        assert_eq!(v["sources"]["resources"]["n_considered"], 2);
        // Nothing said whether its tools failed, and that is not a zero.
        assert_eq!(v["sources"]["activity"]["measured"], false);
        assert!(v["totals"].get("tool_failed").is_none(), "{v}");
    }

    #[test]
    fn calls_failures_and_model_errors_are_counted_apart() {
        let c = db();
        event(&c, "w", 100, None, "Bash", r#"{"ok":true}"#);
        event(&c, "w", 90, Some("tool_result"), "Bash", r#"{"ok":false,"error":"Shell command failed","duration_ms":4000,"input":"secret"}"#);
        event(&c, "w", 80, Some("tool_decision"), "Bash", "{}");
        event(&c, "w", 70, Some("api_request"), "api_request", r#"{"duration_ms":3000}"#);
        event(&c, "w", 60, Some("api_request"), "api_request", r#"{"duration_ms":5000}"#);
        event(&c, "w", 50, Some("api_error"), "api_error", r#"{"error":"revoked","status_code":401}"#);
        event(&c, "w", 40, None, "Read", "not json");
        event(&c, "other", 40, Some("api_error"), "api_error", r#"{"error":"theirs"}"#);
        let v = report(&c, "w", 3.0, NOW);
        let t = &v["totals"];
        assert_eq!((&t["tool_calls"], &t["tool_failed"], &t["model_errors"], &t["model_requests"]), (&json!(3), &json!(1), &json!(1), &json!(2)));
        assert_eq!(t["model_wait_s"], 4.0);
        let p = v["problems"].as_array().unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!((&p[0]["kind"], &p[0]["status"]), (&json!("model"), &json!(401)));
        assert_eq!((&p[1]["tool"], &p[1]["error"]), (&json!("Bash"), &json!("Shell command failed")));
        assert!(!v.to_string().contains("secret"), "a command is never sent");
    }

    #[test]
    fn spend_adds_up_over_the_range_and_stops_at_its_start() {
        let c = db();
        for (ago, w, out, usd) in [(60, "w", 100, 0.5), (7200, "w", 50, 0.25), (90_000, "w", 999, 9.0), (60, "other", 999, 9.0)] {
            c.execute("INSERT INTO token_ledger VALUES (?1,?2,?3,?4)", params![NOW - ago, w, out, usd]).unwrap();
        }
        let v = report(&c, "w", 24.0, NOW);
        assert_eq!((&v["totals"]["output_tokens"], &v["totals"]["cost_usd"]), (&json!(150), &json!(0.75)));
        assert_eq!(seen(&v["series"]["output_tokens"]), [50.0, 100.0]);
        assert_eq!(v["totals"]["cost_from"], "ledger");
        // Once the CLI says what a request cost, its price is the one shown, and not both.
        event(&c, "w", 60, Some("api_request"), "api_request", r#"{"duration_ms":10,"output_tokens":100,"cost_usd":0.1}"#);
        let v = report(&c, "w", 24.0, NOW);
        assert_eq!((&v["totals"]["cost_from"], &v["totals"]["cost_usd"], &v["totals"]["output_tokens"]), (&json!("cli"), &json!(0.1), &json!(100)));
    }

    #[test]
    fn a_worker_with_no_readings_is_not_measured() {
        let v = report(&db(), "new", 24.0, NOW);
        assert_eq!((&v["measured"], &v["n_considered"]), (&json!(false), &json!(0)));
    }

    #[test]
    fn a_missing_table_leaves_the_other_sources_standing() {
        let c = db();
        c.execute_batch("DROP TABLE token_ledger").unwrap();
        sample(&c, "w", 60, 1000, 10.0);
        let v = report(&c, "w", 3.0, NOW);
        assert_eq!((&v["measured"], &v["sources"]["spend"]["measured"]), (&json!(true), &json!(false)));
        assert!(v["sources"]["spend"]["why_unmeasured"].as_str().unwrap().starts_with("not readable"));
    }

    #[test]
    fn a_long_call_that_ended_later_was_running_then() {
        let c = db();
        event(&c, "w", 0, Some("tool_result"), "Bash", r#"{"ok":true,"duration_ms":3600000}"#); // from an hour ago
        event(&c, "w", 1800, None, "Read", r#"{"ok":true,"duration_ms":10}"#);
        event(&c, "w", 60, None, "Edit", r#"{"ok":true,"duration_ms":10}"#); // began after the stretch
        let v = doing(&c, "w", NOW - 1900, NOW - 1700).unwrap();
        let tools: Vec<_> = v["calls"].as_array().unwrap().iter().map(|k| k["tool"].as_str().unwrap()).collect();
        assert_eq!(tools, ["Bash", "Read"]);
        assert_eq!(doing(&c, "w", NOW - 90_000, NOW - 89_000).unwrap()["measured"], false);
    }
}
