//! /api/healthkit: the owner's Apple Health data (AMUX-8650,
//! docs/design/health-data.md).
//!
//! The amux iPhone app reads HealthKit (read-only: every sample type it lets an
//! app read) and uploads each sample here, the way location history uploads. Samples are stored as HealthKit delivers them,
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
//! FILES: the same data is kept as plain files in `<AMUX_HOME>/health/`
//! (owner, 2026-12-17: "pull anything from my health data ... into Amux as just,
//! like, a local file"): one CSV per type, `daily.csv` and `index.json`, written
//! again a moment after each upload that changed something (`export`). Owner-only
//! file modes; every worker runs as the owner, so a worker can open them.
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
        "Readers: the workers this connector's scope enables; while none is named, only {DEFAULT_READER}. \
         It is also kept as files on this Mac, in {}.", files_dir(home).display())));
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
            export_soon(&state);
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
        Ok(v) => {
            // Also where files a crash left behind are put right.
            if !v.is_empty() {
                export_soon(&state);
            }
            Json(json!({"ok": true, "measured": true, "n_considered": v.len(), "types": v,
                "files": files_dir(&crate::config::amux_home()).display().to_string()})).into_response()
        }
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
        "Electrocardiogram" => "HKDataTypeIdentifierElectrocardiogram".into(),
        "StateOfMind" => "HKDataTypeStateOfMind".into(),
        _ if CATEGORIES.contains(&t) => format!("HKCategoryTypeIdentifier{t}"),
        _ => format!("HKQuantityTypeIdentifier{t}"),
    }
}

pub(crate) fn short_type(t: &str) -> String {
    for p in ["HKQuantityTypeIdentifier", "HKCategoryTypeIdentifier", "HKWorkoutTypeIdentifier", "HKDataTypeIdentifier", "HKDataType"] {
        if let Some(rest) = t.strip_prefix(p) {
            return if rest.is_empty() { "Workout".into() } else { rest.into() };
        }
    }
    t.into()
}

/// Every HealthKit category type the app reads (ios HealthCatalog.categoryNames),
/// so a short name finds its full identifier.
const CATEGORIES: &[&str] = &[
    "AppleStandHour", "EnvironmentalAudioExposureEvent", "HeadphoneAudioExposureEvent", "HighHeartRateEvent",
    "HypertensionEvent", "IrregularHeartRhythmEvent", "LowCardioFitnessEvent", "LowHeartRateEvent",
    "MindfulSession", "AppleWalkingSteadinessEvent", "HandwashingEvent", "ToothbrushingEvent",
    "BleedingAfterPregnancy", "BleedingDuringPregnancy", "CervicalMucusQuality", "Contraceptive",
    "InfrequentMenstrualCycles", "IntermenstrualBleeding", "IrregularMenstrualCycles", "Lactation",
    "MenstrualFlow", "OvulationTestResult", "PersistentIntermenstrualBleeding", "Pregnancy",
    "PregnancyTestResult", "ProgesteroneTestResult", "ProlongedMenstrualPeriods", "SexualActivity",
    "SleepApneaEvent", "SleepAnalysis", "AbdominalCramps", "Acne", "AppetiteChanges", "BladderIncontinence",
    "Bloating", "BreastPain", "ChestTightnessOrPain", "Chills", "Constipation", "Coughing", "Diarrhea",
    "Dizziness", "DrySkin", "Fainting", "Fatigue", "Fever", "GeneralizedBodyAche", "HairLoss", "Headache",
    "Heartburn", "HotFlashes", "LossOfSmell", "LossOfTaste", "LowerBackPain", "MemoryLapse", "MoodChanges",
    "Nausea", "NightSweats", "PelvicPain", "RapidPoundingOrFlutteringHeartbeat", "RunnyNose",
    "ShortnessOfBreath", "SinusCongestion", "SkippedHeartbeat", "SleepChanges", "SoreThroat",
    "VaginalDryness", "Vomiting", "Wheezing",
];

/// Quantities HealthKit calls cumulative: a day's value is their sum.
const TOTALS: &[&str] = &[
    "ActiveEnergyBurned", "AppleExerciseTime", "AppleMoveTime", "AppleStandTime", "BasalEnergyBurned",
    "DistanceCrossCountrySkiing", "DistanceCycling", "DistanceDownhillSnowSports", "DistancePaddleSports",
    "DistanceRowing", "DistanceSkatingSports", "DistanceSwimming", "DistanceWalkingRunning",
    "DistanceWheelchair", "FlightsClimbed", "NikeFuel", "PushCount", "StepCount", "SwimmingStrokeCount",
    "InsulinDelivery", "NumberOfAlcoholicBeverages", "NumberOfTimesFallen", "TimeInDaylight", "InhalerUsage",
];

/// How a day of a type is summarised: a running total (steps, energy,
/// distance), a level (heart rate, weight), time spent (sleep, workouts), or
/// how many there were (heart events, symptoms, ECGs).
pub(crate) fn aggregation(t: &str) -> &'static str {
    let s = short_type(t);
    if t == "HKWorkoutTypeIdentifier"
        || matches!(s.as_str(), "SleepAnalysis" | "MindfulSession" | "HandwashingEvent" | "ToothbrushingEvent") {
        "duration"
    } else if t.starts_with("HKCategoryTypeIdentifier") || s == "Electrocardiogram" {
        "count"
    } else if TOTALS.contains(&s.as_str()) || s.starts_with("Dietary") {
        "sum"
    } else {
        "level"
    }
}

/// What a stored value means, where the number alone does not say.
fn value_label(t: &str, value: Option<f64>) -> &'static str {
    match (short_type(t).as_str(), value.map(|v| v as i64)) {
        ("SleepAnalysis", Some(0)) => "in bed",
        ("SleepAnalysis", Some(1)) => "asleep",
        ("SleepAnalysis", Some(2)) => "awake",
        ("SleepAnalysis", Some(3)) => "core",
        ("SleepAnalysis", Some(4)) => "deep",
        ("SleepAnalysis", Some(5)) => "REM",
        ("AppleStandHour", Some(0)) => "stood",
        ("AppleStandHour", Some(1)) => "idle",
        ("Electrocardiogram", Some(1)) => "sinus rhythm",
        ("Electrocardiogram", Some(2)) => "atrial fibrillation",
        _ => "",
    }
}

fn value_means(how: &str) -> &'static str {
    match how {
        "sum" => "the day's total",
        "level" => "the day's average (min, max beside it)",
        "count" => "how many that day",
        _ => "minutes",
    }
}

/// One type's days since `since`, as `/daily` and `daily.csv` give them.
fn daily_rows(c: &Connection, t: &str, since: f64) -> rusqlite::Result<Vec<Value>> {
    let offset = chrono::Local::now().offset().local_minus_utc() as f64;
    let value_sql = match aggregation(t) {
        "sum" => "SUM(value), NULL, NULL",
        "level" => "AVG(value), MIN(value), MAX(value)",
        // An AppleStandHour is also written for an hour sat through (value 1).
        "count" => "CAST(SUM(CASE WHEN type='HKCategoryTypeIdentifierAppleStandHour' AND value<>0 THEN 0 ELSE 1 END) AS REAL), NULL, NULL",
        _ => "SUM(CASE WHEN kind='workout' OR type<>'HKCategoryTypeIdentifierSleepAnalysis' OR value IN (1,3,4,5) THEN end-start ELSE 0 END)/60.0, NULL, NULL",
    };
    let sql = format!(
        "SELECT date((start + ?3), 'unixepoch') AS day, {value_sql}, COUNT(*), MAX(unit), group_concat(DISTINCT source)
           FROM health_samples WHERE type = ?1 AND start >= ?2 GROUP BY day ORDER BY day"
    );
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt.query_map(params![t, since, offset], |r| {
        Ok(json!({"day": r.get::<_, String>(0)?, "value": r.get::<_, Option<f64>>(1)?,
            "min": r.get::<_, Option<f64>>(2)?, "max": r.get::<_, Option<f64>>(3)?, "n": r.get::<_, i64>(4)?,
            "unit": r.get::<_, Option<String>>(5)?,
            "sources": r.get::<_, Option<String>>(6)?.map(|s| s.split(',').map(String::from).collect::<Vec<_>>())}))
    })?;
    rows.collect()
}

// ---------------------------------------------------------------------------
// The files
// ---------------------------------------------------------------------------

/// Where the files are: beside the connector's status.json.
pub(crate) fn files_dir(home: &std::path::Path) -> std::path::PathBuf {
    home.join("health")
}

/// A CSV field: quoted when it holds a comma, a quote or a line break.
fn csv(v: &str) -> String {
    if v.contains([',', '"', '\n', '\r']) { format!("\"{}\"", v.replace('"', "\"\"")) } else { v.to_string() }
}

fn csv_num(v: &Value) -> String {
    v.as_f64().map(|n| n.to_string()).unwrap_or_default()
}

fn local_time(epoch: f64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt((epoch * 1000.0).round() as i64).single() {
        Some(t) => t.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        None => String::new(),
    }
}

/// Write one file the owner alone may read, in place in one step: a reader sees
/// the old file or the new one, never half of one.
fn write_file(path: &std::path::Path, fill: impl FnOnce(&mut dyn std::io::Write) -> anyhow::Result<()>) -> anyhow::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut w = std::io::BufWriter::new(opts.open(&tmp)?);
    fill(&mut w)?;
    w.flush()?;
    drop(w);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Bring the files in `<home>/health/` up to date with the table. What changed
/// is read from index.json (each type's count and newest arrival), not from
/// memory, so files a crash left behind are put right by the next run. Returns
/// (files written or removed, types).
pub(crate) fn export(c: &Connection, home: &std::path::Path) -> anyhow::Result<(usize, usize)> {
    let dir = files_dir(home);
    let index = dir.join("index.json");
    let had: Value = std::fs::read_to_string(&index).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let mut now_is: Vec<Value> = Vec::new();
    {
        let mut stmt = c.prepare("SELECT type, COUNT(*), MIN(start), MAX(start), MAX(received), MAX(unit) FROM health_samples GROUP BY type ORDER BY type")?;
        let rows = stmt.query_map([], |r| {
            let t: String = r.get(0)?;
            // The type names the file: letters and digits only, whatever was uploaded.
            let name: String = short_type(&t).chars().filter(|c| c.is_ascii_alphanumeric()).take(80).collect();
            Ok(json!({"type": t, "file": format!("{name}.csv"), "n": r.get::<_, i64>(1)?,
                "first": local_time(r.get(2)?), "last": local_time(r.get(3)?), "last_received": r.get::<_, f64>(4)?,
                "unit": r.get::<_, Option<String>>(5)?}))
        })?;
        for row in rows {
            let mut row = row?;
            row["daily_value_is"] = json!(value_means(aggregation(row["type"].as_str().unwrap_or(""))));
            now_is.push(row);
        }
    }
    let empty = Vec::new();
    let before = had["types"].as_array().unwrap_or(&empty);
    let same = |x: &Value| before.iter().any(|b| b["type"] == x["type"] && b["n"] == x["n"] && b["last_received"] == x["last_received"]);
    let stale: Vec<&Value> = now_is.iter().filter(|x| !same(x) || !dir.join(x["file"].as_str().unwrap_or("")).exists()).collect();
    let gone: Vec<&Value> = before.iter().filter(|b| !now_is.iter().any(|x| x["file"] == b["file"])).collect();
    if stale.is_empty() && gone.is_empty() {
        return Ok((0, now_is.len()));
    }
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    for x in &stale {
        let (t, file) = (x["type"].as_str().unwrap_or(""), x["file"].as_str().unwrap_or(""));
        write_file(&dir.join(file), |w| {
            writeln!(w, "start,end,value,unit,label,source,device,metadata,id")?;
            let mut stmt = c.prepare("SELECT start, end, value, unit, source, device_name, metadata, id FROM health_samples WHERE type = ?1 ORDER BY start, id")?;
            let mut rows = stmt.query([t])?;
            while let Some(r) = rows.next()? {
                let text = |i: usize| -> rusqlite::Result<String> { Ok(csv(&r.get::<_, Option<String>>(i)?.unwrap_or_default())) };
                let value: Option<f64> = r.get(2)?;
                writeln!(w, "{},{},{},{},{},{},{},{},{}", local_time(r.get(0)?), local_time(r.get(1)?),
                    value.map(|v| v.to_string()).unwrap_or_default(), text(3)?, value_label(t, value), text(4)?, text(5)?, text(6)?, text(7)?)?;
            }
            Ok(())
        })?;
    }
    for g in &gone {
        // Only a name this function wrote: index.json is a file anyone may edit.
        let name = g["file"].as_str().unwrap_or("");
        if name.strip_suffix(".csv").is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric())) && name != "daily.csv" {
            if let Err(e) = std::fs::remove_file(dir.join(name)) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e.into());
                }
            }
        }
    }
    write_file(&dir.join("daily.csv"), |w| {
        writeln!(w, "day,type,value,unit,value_is,min,max,samples,sources")?;
        for x in &now_is {
            let t = x["type"].as_str().unwrap_or("");
            let how = aggregation(t);
            for d in daily_rows(c, t, 0.0)? {
                let unit = match how { "duration" => "min", "count" => "count", _ => d["unit"].as_str().unwrap_or("") };
                let sources = d["sources"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")).unwrap_or_default();
                writeln!(w, "{},{},{},{},{},{},{},{},{}", d["day"].as_str().unwrap_or(""), short_type(t), csv_num(&d["value"]), csv(unit),
                    csv(value_means(how)), csv_num(&d["min"]), csv_num(&d["max"]), d["n"], csv(&sources))?;
            }
        }
        Ok(())
    })?;
    // Last: a crash before this leaves the old index, and the next run writes
    // the same files again.
    let doc = json!({"about": "Apple Health, as the amux iPhone app sent it. One CSV per type (every sample), and daily.csv (one row per type and local day).",
        "updated": local_time(now()), "measured": true, "n_considered": now_is.len(), "types": now_is});
    write_file(&index, |w| Ok(serde_json::to_writer_pretty(w, &doc)?))?;
    Ok((stale.len() + gone.len(), now_is.len()))
}

/// Refresh the files shortly: a first sync arrives as hundreds of uploads, and
/// one pass after they settle covers them all.
fn export_soon(state: &AppState) {
    static WAITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    use std::sync::atomic::Ordering::SeqCst;
    if WAITING.swap(true, SeqCst) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(if cfg!(debug_assertions) { 200 } else { 3000 })).await;
        // Cleared first: an upload that lands during the pass asks for another.
        WAITING.store(false, SeqCst);
        let started = std::time::Instant::now();
        let home = crate::config::amux_home();
        let shown = files_dir(&home);
        let done = tokio::task::spawn_blocking(move || -> anyhow::Result<(usize, usize)> {
            // One at a time: two passes would write the same temporary file.
            static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
            let c = state.store.read()?;
            export(&c, &home)
        }).await;
        match done {
            Ok(Ok((0, _))) => {}
            Ok(Ok((files, types))) => tracing::info!(target: "amux::health", verdict = "health_files_written", files, measured = true, n_considered = types,
                ms = started.elapsed().as_millis() as u64, dir = %shown.display(), "health files updated"),
            Ok(Err(e)) => tracing::warn!(target: "amux::health", verdict = "health_files_not_written", measured = false, n_considered = 0, error = %e,
                dir = %shown.display(), "the health files could not be updated; the next upload tries again"),
            Err(e) => tracing::warn!(target: "amux::health", verdict = "health_files_not_written", measured = false, n_considered = 0, error = %e,
                "the health file task ended early"),
        }
    });
}

#[derive(Deserialize)]
struct DailyQ {
    #[serde(rename = "type")]
    kind_type: String,
    days: Option<i64>,
}

/// GET /daily?type=StepCount&days=30: one row per local day. Totals sum the
/// day's samples; levels give avg/min/max; events are counted; sleep and workouts give minutes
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
    let t2 = t.clone();
    match state
        .store
        .read_async(move |c| Ok(daily_rows(c, &t2, since)?))
        .await
    {
        Ok(v) => Json(json!({"ok": true, "measured": true, "n_considered": v.len(), "type": t, "aggregation": how,
            "value_means": value_means(how),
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
        assert_eq!(full_type("Headache"), "HKCategoryTypeIdentifierHeadache");
        assert_eq!(full_type("Electrocardiogram"), "HKDataTypeIdentifierElectrocardiogram");
        assert_eq!(short_type("HKDataTypeStateOfMind"), "StateOfMind");
        assert_eq!(aggregation("HKCategoryTypeIdentifierHighHeartRateEvent"), "count");
        assert_eq!(aggregation("HKQuantityTypeIdentifierTimeInDaylight"), "sum");
    }

    /// The files hold what the table holds, follow a deletion, and are written
    /// again after a crash that lost one of them.
    #[test]
    fn the_files_follow_the_table() {
        let (c, home) = (db(), tempfile::tempdir().unwrap());
        assert_eq!(export(&c, home.path()).unwrap(), (0, 0));
        assert!(!files_dir(home.path()).exists(), "no health data, no folder");
        let t = 1_797_000_000.0;
        let mut odd = s("H1", "HKQuantityTypeIdentifierHeartRate", t, 61.5);
        odd.source = Some("Ann's, \"old\" watch".into());
        let mut sleep = s("Z1", "HKCategoryTypeIdentifierSleepAnalysis", t, 4.0);
        sleep.kind = "category".into();
        sleep.unit = None;
        let evil = s("E1", "../../evil", t, 1.0);
        db_ingest(&c, "ph", &[s("A", "HKQuantityTypeIdentifierStepCount", t, 100.0), odd, sleep, evil], &[], t + 999.0).unwrap();
        assert_eq!(export(&c, home.path()).unwrap(), (4, 4));
        let dir = files_dir(home.path());
        let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_else(|e| panic!("{f}: {e}"));
        let steps = read("StepCount.csv");
        assert!(steps.starts_with("start,end,value,unit,label,source,device,metadata,id\n") && steps.contains(",100,count,,iPhone,,,A\n"), "{steps}");
        assert!(read("HeartRate.csv").contains(r#"61.5,count,,"Ann's, ""old"" watch",,,H1"#), "{}", read("HeartRate.csv"));
        assert!(read("SleepAnalysis.csv").contains(",4,,deep,"), "{}", read("SleepAnalysis.csv"));
        assert!(dir.join("evil.csv").exists(), "an uploaded type cannot name a file outside the folder");
        let daily = read("daily.csv");
        assert!(daily.contains(",StepCount,100,count,") && daily.contains(",SleepAnalysis,1,min,minutes,"), "{daily}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join("StepCount.csv")).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        assert_eq!(export(&c, home.path()).unwrap(), (0, 4), "nothing changed, nothing written");
        std::fs::remove_file(dir.join("HeartRate.csv")).unwrap();
        assert_eq!(export(&c, home.path()).unwrap(), (1, 4), "a lost file is written again");
        db_ingest(&c, "ph", &[], &["A".into()], t + 1999.0).unwrap();
        assert_eq!(export(&c, home.path()).unwrap(), (1, 3));
        assert!(!dir.join("StepCount.csv").exists() && !read("daily.csv").contains("StepCount"), "deleted in Health, gone from the files");
    }
}
