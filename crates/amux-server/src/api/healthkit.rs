//! /api/healthkit: the owner's Apple Health data (AMUX-8650,
//! docs/design/health-data.md).
//!
//! The amux iPhone app reads HealthKit (read-only: steps, heart rate, sleep,
//! workouts, body measurements, nutrition) and uploads each sample here, the
//! way location history uploads. Samples are stored as HealthKit delivers them,
//! keyed by HealthKit's own UUID, so a retried upload is a no-op; deletions made
//! in Health on the phone remove the row and are remembered.
//!
//! WRITES ARE OWNER-ONLY (the same rule as location history: every worker runs
//! on this machine, so loopback alone must not let a lane invent health data).
//!
//! READS are the `apple-health` connector's (connectors.rs, Auth::Device).
//! Health data is sensitive (owner, 2026-12-14), so the gate is closed by
//! default: the owner reads; a worker reads when the `connectors` scope enables
//! `apple-health` for it, or, while no layer names it at all, when it is
//! `gainz`; anyone the server cannot identify is refused. Every refusal logs
//! `health_read_refused`.
//!
//! EVENTS: a new workout emits `health.workout` and a new sleep record
//! `health.sleep` (source `health`), once per HealthKit sample, so a worker can
//! subscribe (`amux subscribe`) and be woken. The event names the sample's id,
//! type and times only; the values stay behind the read gate.

use super::AppState;
use axum::extract::{OriginalUri, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};

/// The worker that may read when no scope layer names `apple-health`.
pub const DEFAULT_READER: &str = "gainz";
const CONNECTOR: &str = "apple-health";

/// The refusal to send when this caller may not read health data; None when it may.
fn read_refusal(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    let home = crate::config::amux_home();
    let principal = super::connector_scope::resolve(&home, headers);
    let lane = match &principal {
        super::connector_scope::Principal::Human(_) => return None,
        // A server with no owner credential (first run, tests) has no way to
        // tell the owner from anyone else; the owner's own calls carry no
        // worker header there, so they are let through as the owner.
        super::connector_scope::Principal::Anonymous if state.auth_token.is_none() => return None,
        super::connector_scope::Principal::Anonymous => None,
        super::connector_scope::Principal::Worker { lane, .. } => Some(lane.clone()),
    };
    let allowed = match &lane {
        None => false,
        Some(lane) => {
            let conn = state.store.read().ok();
            match super::scope::effective_connectors(conn.as_deref(), &home, lane) {
                Ok(eff) => match eff.get(CONNECTOR) {
                    Some(cfg) => cfg.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                    None => lane == DEFAULT_READER,
                },
                Err(_) => false,
            }
        }
    };
    if allowed {
        return None;
    }
    let who = lane.clone().unwrap_or_else(|| "an unidentified caller".into());
    tracing::warn!(target: "amux::health", verdict = "health_read_refused", caller = %who, measured = true, n_considered = 1,
        "health data read refused: the apple-health connector does not allow this caller");
    Some((StatusCode::FORBIDDEN, Json(json!({"ok": false, "blocked": "connector_scope", "connector": CONNECTOR,
        "error": format!("{who} may not read health data"),
        "how_to_change": format!("the owner allows a worker in Connectors > Apple Health (PUT /api/scope capability=connectors, {{\"{CONNECTOR}\": {{\"enabled\": true}}}}); until a layer names it, only {DEFAULT_READER} reads")}))).into_response())
}

fn status_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join("health").join("status.json")
}

/// The connector card: (status, detail). `needs_device` until the phone has
/// uploaded; `stale` when the last upload is over two days old.
pub fn connector_status(home: &std::path::Path) -> (&'static str, Value) {
    let st: Value = std::fs::read_to_string(status_path(home)).ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(json!({}));
    let last = st.get("last_upload").and_then(Value::as_f64);
    let status = match last {
        None => "needs_device",
        Some(t) if now() - t > 2.0 * 86_400.0 => "stale",
        Some(_) => "connected",
    };
    let mut detail = st.as_object().cloned().unwrap_or_default();
    detail.insert("measured".into(), json!(true));
    detail.insert("default_reader".into(), json!(DEFAULT_READER));
    detail.insert("readers_note".into(), json!(format!(
        "Readers: the workers this connector's scope enables; while none is named, only {DEFAULT_READER}.")));
    (status, Value::Object(detail))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/samples", post(ingest).get(list))
        .route("/types", get(types))
        .route("/daily", get(daily))
}

/// Largest batch one POST may carry. The phone sends up to 1000.
const MAX_BATCH: usize = 5000;

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct InSample {
    pub id: String,
    pub kind: String,
    #[serde(rename = "type")]
    pub kind_type: String,
    pub start: f64,
    pub end: f64,
    #[serde(default)]
    pub value: Option<f64>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub source_bundle: Option<String>,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Deserialize)]
struct Batch {
    #[serde(default)]
    device: String,
    #[serde(default)]
    samples: Vec<InSample>,
    /// HealthKit UUIDs deleted in Health since the last upload.
    #[serde(default)]
    deleted: Vec<String>,
}

/// Why a sample is refused, or None when it is storable.
pub(crate) fn sample_problem(s: &InSample, now: f64) -> Option<&'static str> {
    if s.id.trim().is_empty() || s.id.len() > 100 {
        return Some("id missing or longer than 100 characters");
    }
    if !matches!(s.kind.as_str(), "quantity" | "category" | "workout") {
        return Some("kind is not quantity, category or workout");
    }
    if s.kind_type.trim().is_empty() || s.kind_type.len() > 120 {
        return Some("type missing or longer than 120 characters");
    }
    let ok_time = |t: f64| t.is_finite() && t >= 0.0 && t <= now + 86_400.0;
    if !ok_time(s.start) || !ok_time(s.end) || s.end < s.start {
        return Some("start/end are not epoch seconds up to tomorrow with end >= start");
    }
    if s.value.is_some_and(|v| !v.is_finite()) {
        return Some("value is not a finite number");
    }
    None
}

/// (accepted, duplicate, deleted, rejected[(id, why)]) for one batch.
pub(crate) type IngestOutcome = (usize, usize, usize, Vec<(String, &'static str)>);

pub(crate) fn db_ingest(c: &Connection, device: &str, samples: &[InSample], deleted: &[String], now: f64) -> rusqlite::Result<IngestOutcome> {
    let (mut accepted, mut duplicate, mut removed, mut rejected) = (0, 0, 0, Vec::new());
    {
        let mut ins = c.prepare_cached(
            "INSERT OR IGNORE INTO health_samples
               (id, device, kind, type, start, end, value, unit, source, source_bundle, device_name, metadata, received)
             SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13
             WHERE NOT EXISTS (SELECT 1 FROM health_deleted WHERE id = ?1)",
        )?;
        for s in samples {
            if let Some(why) = sample_problem(s, now) {
                rejected.push((s.id.clone(), why));
                continue;
            }
            let meta = s.metadata.as_ref().filter(|m| !m.is_null()).map(|m| m.to_string());
            let n = ins.execute(params![
                s.id, device, s.kind, s.kind_type, s.start, s.end, s.value, s.unit, s.source, s.source_bundle,
                s.device_name, meta, now
            ])?;
            if n == 1 { accepted += 1 } else { duplicate += 1 }
        }
    }
    let mut del = c.prepare_cached("DELETE FROM health_samples WHERE id = ?1")?;
    let mut mark = c.prepare_cached("INSERT OR IGNORE INTO health_deleted (id, device, deleted) VALUES (?1, ?2, ?3)")?;
    for id in deleted.iter().filter(|i| !i.trim().is_empty() && i.len() <= 100) {
        removed += del.execute([id])?;
        mark.execute(params![id, device, now])?;
    }
    Ok((accepted, duplicate, removed, rejected))
}

async fn ingest(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Json(batch): Json<Batch>,
) -> Response {
    if !super::location::owner_write_allowed(&state, &headers, &uri) {
        tracing::warn!(target: "amux::health", verdict = "health_write_refused", "health data write refused: owner credential required");
        return (StatusCode::FORBIDDEN, Json(json!({"ok": false,
            "error": "health data is written only by the owner's device (owner bearer required)"}))).into_response();
    }
    if batch.samples.len() + batch.deleted.len() > MAX_BATCH {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"ok": false, "error": format!("at most {MAX_BATCH} samples per request")}))).into_response();
    }
    let device = batch.device.chars().take(100).collect::<String>();
    let t = now();
    let n = batch.samples.len();
    // What may wake a worker: workouts and sleep records in this batch.
    let news: Vec<(String, String, f64, f64)> = batch.samples.iter()
        .filter(|s| s.kind == "workout" || s.kind_type == "HKCategoryTypeIdentifierSleepAnalysis")
        .filter(|s| sample_problem(s, t).is_none())
        .map(|s| (s.id.clone(), s.kind_type.clone(), s.start, s.end))
        .collect();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let s2 = slot.clone();
    let dev = device.clone();
    let res = state
        .store
        .write_async(move |c| {
            let out = db_ingest(c, &device, &batch.samples, &batch.deleted, t)?;
            *s2.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    let out = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    match (res, out) {
        (Ok(_), Some((accepted, duplicate, removed, rejected))) => {
            after_ingest(&state, &dev, &news, t).await;
            tracing::info!(target: "amux::health", verdict = "health_samples_ingested", device = %dev, n_considered = n,
                accepted, duplicate, deleted = removed, rejected = rejected.len(), measured = true, "health samples stored");
            if let Some((_, why)) = rejected.first() {
                tracing::warn!(target: "amux::health", verdict = "health_samples_rejected", n = rejected.len(),
                    first = %why, "health samples refused as malformed");
            }
            Json(json!({"ok": true, "accepted": accepted, "duplicate": duplicate, "deleted": removed,
                "rejected": rejected.iter().map(|(id, why)| json!({"id": id, "why": why})).collect::<Vec<_>>()})).into_response()
        }
        (Err(e), _) => server_error(e),
        (Ok(_), None) => server_error(anyhow::anyhow!("write produced no result")),
    }
}

/// After a stored batch: the connector card's status file, and one event per
/// new workout or sleep record (idempotent on the sample id, so a retried
/// upload wakes nobody twice).
async fn after_ingest(state: &AppState, device: &str, news: &[(String, String, f64, f64)], at: f64) {
    let types = state.store.read_async(|c| {
        let mut stmt = c.prepare("SELECT type, COUNT(*) FROM health_samples GROUP BY type ORDER BY type")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }).await.unwrap_or_default();
    let total: i64 = types.iter().map(|(_, n)| n).sum();
    let st = json!({"last_upload": at, "last_device": device, "total": total,
        "types": types.iter().map(|(t, n)| json!({"type": short_type(t), "n": n})).collect::<Vec<_>>()});
    let p = status_path(&crate::config::amux_home());
    if let Some(dir) = p.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            tracing::warn!(target: "amux::health", verdict = "health_status_unwritten", error = %e, "the Apple Health status folder could not be made");
        }
    }
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, st.to_string()).and_then(|_| std::fs::rename(&tmp, &p)).is_err() {
        tracing::warn!(target: "amux::health", verdict = "health_status_unwritten", "the Apple Health connector status file could not be written");
    }
    for (id, t, start, end) in news {
        let etype = if t == "HKWorkoutTypeIdentifier" { "health.workout" } else { "health.sleep" };
        crate::api::session_verbs::emit_event_store(&state.store, "health", etype,
            Some(json!({"id": id, "type": short_type(t), "start": start, "end": end,
                "read": "GET /api/healthkit/samples?type=... (the apple-health connector must allow you)"})),
            Some(format!("{etype}:{id}")), "health").await;
    }
    if !news.is_empty() {
        tracing::info!(target: "amux::health", verdict = "health_events_emitted", n = news.len(), measured = true,
            n_considered = news.len(), "health events emitted for new workouts and sleep");
    }
}

fn server_error(e: anyhow::Error) -> Response {
    tracing::warn!(target: "amux::health", verdict = "health_store_failed", error = %e, "health data store failed");
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "measured": false, "n_considered": 0, "why_unmeasured": e.to_string()}))).into_response()
}

// ---------------------------------------------------------------------------
// Reads (workers: gainz and the owner's other agents)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ListQ {
    #[serde(rename = "type")]
    kind_type: Option<String>,
    since: Option<f64>,
    until: Option<f64>,
    limit: Option<usize>,
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let meta: Option<String> = r.get(11)?;
    Ok(json!({
        "id": r.get::<_, String>(0)?, "device": r.get::<_, String>(1)?, "kind": r.get::<_, String>(2)?,
        "type": r.get::<_, String>(3)?, "start": r.get::<_, f64>(4)?, "end": r.get::<_, f64>(5)?,
        "value": r.get::<_, Option<f64>>(6)?, "unit": r.get::<_, Option<String>>(7)?,
        "source": r.get::<_, Option<String>>(8)?, "source_bundle": r.get::<_, Option<String>>(9)?,
        "device_name": r.get::<_, Option<String>>(10)?,
        "metadata": meta.and_then(|m| serde_json::from_str::<Value>(&m).ok()),
    }))
}

/// GET /samples?type=&since=&until=&limit=: samples oldest first. `type` is a
/// HealthKit identifier (HKQuantityTypeIdentifierStepCount) or its short form
/// (StepCount); omitted, every type.
async fn list(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<ListQ>) -> Response {
    if let Some(r) = read_refusal(&state, &headers) {
        return r;
    }
    let limit = q.limit.unwrap_or(1000).clamp(1, 20_000);
    let since = q.since.unwrap_or(0.0);
    let until = q.until.unwrap_or(f64::MAX);
    let t = q.kind_type.map(|t| full_type(&t));
    match state
        .store
        .read_async(move |c| {
            let mut stmt = c.prepare(
                "SELECT id, device, kind, type, start, end, value, unit, source, source_bundle, device_name, metadata
                   FROM health_samples WHERE (?1 IS NULL OR type = ?1) AND start >= ?2 AND start < ?3
                  ORDER BY start LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![t, since, until, limit as i64], row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<Value>>>()?)
        })
        .await
    {
        Ok(v) => Json(json!({"ok": true, "measured": true, "n_considered": v.len(), "limit": limit, "samples": v})).into_response(),
        Err(e) => server_error(e),
    }
}

/// GET /types: what has arrived, per type: count, unit, first and last sample,
/// and when the phone last uploaded. Empty with measured:true means the table
/// was read and holds nothing (the phone has not uploaded yet).
async fn types(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(r) = read_refusal(&state, &headers) {
        return r;
    }
    match state
        .store
        .read_async(|c| {
            let mut stmt = c.prepare(
                "SELECT type, kind, MAX(unit), COUNT(*), MIN(start), MAX(start), MAX(received)
                   FROM health_samples GROUP BY type, kind ORDER BY type",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(json!({"type": r.get::<_, String>(0)?, "short": short_type(&r.get::<_, String>(0)?),
                    "kind": r.get::<_, String>(1)?, "unit": r.get::<_, Option<String>>(2)?, "n": r.get::<_, i64>(3)?,
                    "first": r.get::<_, f64>(4)?, "last": r.get::<_, f64>(5)?, "last_received": r.get::<_, f64>(6)?}))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<Value>>>()?)
        })
        .await
    {
        Ok(v) => Json(json!({"ok": true, "measured": true, "n_considered": v.len(), "types": v})).into_response(),
        Err(e) => server_error(e),
    }
}

/// A HealthKit identifier from its short form: StepCount ->
/// HKQuantityTypeIdentifierStepCount, SleepAnalysis -> HKCategoryTypeIdentifier...,
/// Workout -> HKWorkoutTypeIdentifier. A full identifier is returned as is.
pub(crate) fn full_type(t: &str) -> String {
    let t = t.trim();
    if t.starts_with("HK") {
        return t.to_string();
    }
    match t {
        "Workout" | "workout" => "HKWorkoutTypeIdentifier".into(),
        "SleepAnalysis" | "MindfulSession" | "AppleStandHour" => format!("HKCategoryTypeIdentifier{t}"),
        _ => format!("HKQuantityTypeIdentifier{t}"),
    }
}

pub(crate) fn short_type(t: &str) -> String {
    for p in ["HKQuantityTypeIdentifier", "HKCategoryTypeIdentifier", "HKWorkoutTypeIdentifier"] {
        if let Some(rest) = t.strip_prefix(p) {
            return if rest.is_empty() { "Workout".into() } else { rest.into() };
        }
    }
    t.into()
}

/// How a day of a type is summarised: a running total (steps, energy,
/// distance), a level (heart rate, weight), or time spent (sleep, workouts).
pub(crate) fn aggregation(t: &str) -> &'static str {
    let s = short_type(t);
    const TOTALS: &[&str] = &["StepCount", "ActiveEnergyBurned", "BasalEnergyBurned", "DistanceWalkingRunning",
        "DistanceCycling", "DistanceSwimming", "FlightsClimbed", "AppleExerciseTime", "AppleStandTime",
        "SwimmingStrokeCount", "NumberOfTimesFallen"];
    if t.starts_with("HKCategoryTypeIdentifier") || t == "HKWorkoutTypeIdentifier" {
        "duration"
    } else if TOTALS.contains(&s.as_str()) || s.starts_with("Dietary") {
        "sum"
    } else {
        "level"
    }
}

#[derive(Deserialize)]
struct DailyQ {
    #[serde(rename = "type")]
    kind_type: String,
    days: Option<i64>,
}

/// GET /daily?type=StepCount&days=30: one row per local day. Totals sum the
/// day's samples; levels give avg/min/max; sleep and workouts give minutes
/// (sleep counts only asleep stages: HealthKit category values 1 and 3-5).
/// Overlapping samples from two sources (phone and watch both counting steps)
/// are summed as stored; `sources` lists who contributed so a reader can tell.
async fn daily(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<DailyQ>) -> Response {
    if let Some(r) = read_refusal(&state, &headers) {
        return r;
    }
    let t = full_type(&q.kind_type);
    let days = q.days.unwrap_or(30).clamp(1, 3650);
    let since = now() - days as f64 * 86_400.0;
    let how = aggregation(&t);
    let offset = chrono::Local::now().offset().local_minus_utc() as f64;
    let t2 = t.clone();
    match state
        .store
        .read_async(move |c| {
            let value_sql = match how {
                "sum" => "SUM(value), NULL, NULL",
                "level" => "AVG(value), MIN(value), MAX(value)",
                _ => "SUM(CASE WHEN kind='workout' OR type<>'HKCategoryTypeIdentifierSleepAnalysis' OR value IN (1,3,4,5) THEN end-start ELSE 0 END)/60.0, NULL, NULL",
            };
            let sql = format!(
                "SELECT date((start + ?3), 'unixepoch') AS day, {value_sql}, COUNT(*), MAX(unit), group_concat(DISTINCT source)
                   FROM health_samples WHERE type = ?1 AND start >= ?2 GROUP BY day ORDER BY day"
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params![t2, since, offset], |r| {
                Ok(json!({"day": r.get::<_, String>(0)?, "value": r.get::<_, Option<f64>>(1)?,
                    "min": r.get::<_, Option<f64>>(2)?, "max": r.get::<_, Option<f64>>(3)?, "n": r.get::<_, i64>(4)?,
                    "unit": r.get::<_, Option<String>>(5)?,
                    "sources": r.get::<_, Option<String>>(6)?.map(|s| s.split(',').map(String::from).collect::<Vec<_>>())}))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<Value>>>()?)
        })
        .await
    {
        Ok(v) => Json(json!({"ok": true, "measured": true, "n_considered": v.len(), "type": t, "aggregation": how,
            "value_means": match how { "sum" => "the day's total", "level" => "the day's average (min, max beside it)", _ => "minutes" },
            "days": v})).into_response(),
        Err(e) => server_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(id: &str, t: &str, start: f64, v: f64) -> InSample {
        InSample { id: id.into(), kind: "quantity".into(), kind_type: t.into(), start, end: start + 60.0,
            value: Some(v), unit: Some("count".into()), source: Some("iPhone".into()), source_bundle: None,
            device_name: None, metadata: None }
    }

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../migrations/0202_health_samples.sql")).unwrap();
        c
    }

    #[test]
    fn retried_uploads_are_no_ops_and_deletions_stay_deleted() {
        let c = db();
        let t = 1_797_000_000.0;
        let batch = vec![s("A", "HKQuantityTypeIdentifierStepCount", t, 100.0), s("B", "HKQuantityTypeIdentifierStepCount", t + 60.0, 50.0)];
        assert_eq!(db_ingest(&c, "ph", &batch, &[], t + 999.0).unwrap().0, 2);
        let (acc, dup, _, _) = db_ingest(&c, "ph", &batch, &[], t + 999.0).unwrap();
        assert_eq!((acc, dup), (0, 2));
        let (_, _, removed, _) = db_ingest(&c, "ph", &[], &["A".into()], t + 999.0).unwrap();
        assert_eq!(removed, 1);
        let (acc, _, _, _) = db_ingest(&c, "ph", &batch[..1], &[], t + 999.0).unwrap();
        assert_eq!(acc, 0, "a late upload of a deleted sample does not bring it back");
        let n: i64 = c.query_row("SELECT COUNT(*) FROM health_samples", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn malformed_samples_are_refused_with_a_reason() {
        let now = 1_797_000_000.0;
        let mut bad = s("x", "HKQuantityTypeIdentifierStepCount", now, 1.0);
        bad.kind = "other".into();
        assert!(sample_problem(&bad, now).is_some());
        let mut bad = s("x", "HKQuantityTypeIdentifierStepCount", now, f64::NAN);
        bad.value = Some(f64::NAN);
        assert!(sample_problem(&bad, now).is_some());
        let mut bad = s("x", "HKQuantityTypeIdentifierStepCount", now, 1.0);
        bad.end = bad.start - 1.0;
        assert!(sample_problem(&bad, now).is_some());
        assert!(sample_problem(&s("ok", "HKQuantityTypeIdentifierStepCount", now, 1.0), now).is_none());
    }

    #[test]
    fn short_names_and_how_each_type_adds_up() {
        assert_eq!(full_type("StepCount"), "HKQuantityTypeIdentifierStepCount");
        assert_eq!(full_type("SleepAnalysis"), "HKCategoryTypeIdentifierSleepAnalysis");
        assert_eq!(full_type("Workout"), "HKWorkoutTypeIdentifier");
        assert_eq!(short_type("HKQuantityTypeIdentifierHeartRate"), "HeartRate");
        assert_eq!(aggregation("HKQuantityTypeIdentifierStepCount"), "sum");
        assert_eq!(aggregation("HKQuantityTypeIdentifierDietaryProtein"), "sum");
        assert_eq!(aggregation("HKQuantityTypeIdentifierHeartRate"), "level");
        assert_eq!(aggregation("HKCategoryTypeIdentifierSleepAnalysis"), "duration");
        assert_eq!(aggregation("HKWorkoutTypeIdentifier"), "duration");
    }
}
