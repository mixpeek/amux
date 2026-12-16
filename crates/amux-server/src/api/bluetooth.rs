//! /api/bluetooth: readings from the owner's Bluetooth sensors (the Bluetooth
//! tab, owner 2026-12-15: "push my chest strap data to amux").
//!
//! The server never talks Bluetooth itself. The client that holds the
//! connection (the amux iPhone app over Core Bluetooth, or the dashboard in
//! Chrome over Web Bluetooth) uploads readings here in batches. This module
//! stores them append-only and idempotent by the client-generated id, and
//! groups heart-rate readings into sessions ON READ (a gap of more than
//! SESSION_GAP_S starts a new one), the same split location history uses
//! between raw points and computed trips.
//!
//! LIVE: every reading a client posts is also broadcast, as it arrives, to
//! `GET /api/bluetooth/live` (server-sent events), so another device or an
//! agent sees the heart rate in real time while the phone holds the strap. A
//! client posts about once a second while connected. `store: false` streams
//! without keeping (watching, not recording). `GET /api/bluetooth/live/latest`
//! is the newest reading per sensor for a caller that cannot hold a stream.
//!
//! WRITES ARE OWNER-ONLY, for the reason location.rs gives: every worker runs
//! on this machine, and the loopback shortcut would otherwise let any lane
//! invent readings. Reads follow normal dashboard auth, so the owner's own
//! agents (the gainz lane) can read workouts.

use super::AppState;
use axum::extract::{OriginalUri, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/samples", post(ingest).get(list_samples))
        .route("/sessions", get(sessions))
        .route("/devices", get(devices))
        .route("/export", get(export))
        .route("/live", get(live_stream))
        .route("/live/latest", get(live_latest))
}

// ---------------------------------------------------------------------------
// Live stream
// ---------------------------------------------------------------------------

/// Every posted reading, as a complete JSON SSE body, to every live subscriber.
fn live_channel() -> &'static broadcast::Sender<String> {
    static TX: OnceLock<broadcast::Sender<String>> = OnceLock::new();
    TX.get_or_init(|| broadcast::channel(1024).0)
}

/// Newest reading per (sensor, kind), for /live/latest and a new subscriber's
/// first frame.
fn latest() -> &'static Mutex<HashMap<(String, String), Value>> {
    static L: OnceLock<Mutex<HashMap<(String, String), Value>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Publish valid readings to the live stream; returns how many reached at
/// least one open subscriber. Readings older than a minute
/// (a backlog a phone uploads after being offline) are stored but not
/// streamed: they are history, not "now".
fn publish_live(source: &str, samples: &[InSample], stored: bool, now: f64) -> usize {
    let tx = live_channel();
    let mut sent = 0;
    let mut last = latest().lock().unwrap_or_else(|e| e.into_inner());
    for s in samples.iter().filter(|s| sample_problem(s, now).is_none() && now - s.ts <= 60.0) {
        let v = json!({
            "type": "reading", "id": s.id, "device": s.device, "device_name": s.device_name, "source": source,
            "kind": s.kind, "ts": s.ts, "value": s.value, "rr": s.rr, "stored": stored,
        });
        last.insert((s.device.clone(), s.kind.clone()), v.clone());
        // Err means no subscriber is open: nobody is watching, which is fine.
        if tx.send(v.to_string()).is_ok() {
            sent += 1;
        }
    }
    sent
}

fn latest_snapshot() -> Vec<Value> {
    let last = latest().lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<Value> = last.values().cloned().collect();
    v.sort_by(|a, b| b["ts"].as_f64().unwrap_or(0.0).total_cmp(&a["ts"].as_f64().unwrap_or(0.0)));
    v
}

async fn live_latest() -> Response {
    let readings = latest_snapshot();
    let newest = readings.first().and_then(|r| r["ts"].as_f64());
    Json(json!({"ok": true, "measured": true, "n_considered": readings.len(), "readings": readings,
        "age_s": newest.map(|t| (now() - t).max(0.0).round())}))
    .into_response()
}

/// Server-sent events: `{"type":"snapshot","readings":[...]}` first, then one
/// `{"type":"reading",...}` per reading as clients post them.
async fn live_stream() -> Response {
    let rx = live_channel().subscribe();
    let first = Event::default().data(json!({"type": "snapshot", "readings": latest_snapshot()}).to_string());
    let live = futures::stream::unfold(rx, |mut rx| async move {
        let ev = match rx.recv().await {
            Ok(s) => Event::default().data(s),
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(target: "amux::bluetooth", verdict = "bluetooth_live_lagged", missed,
                    measured = true, n_considered = missed, "bluetooth live subscriber fell behind");
                Event::default().data(json!({"type": "gap", "missed": missed}).to_string())
            }
            Err(broadcast::error::RecvError::Closed) => return None,
        };
        Some((Ok::<_, std::convert::Infallible>(ev), rx))
    });
    let head = futures::stream::iter(std::iter::once(Ok::<_, std::convert::Infallible>(first)));
    use futures::StreamExt;
    Sse::new(head.chain(live))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)).event(Event::default().data(json!({"type": "ping"}).to_string())))
        .into_response()
}

/// Largest batch one POST may carry. Clients send at most 500.
const MAX_BATCH: usize = 5000;
/// A gap longer than this between two heart-rate readings from one sensor
/// ends a session.
pub(crate) const SESSION_GAP_S: f64 = 120.0;
/// Sessions shorter than this many readings are noise (a strap touched
/// while putting it away) and are not listed.
const SESSION_MIN_SAMPLES: usize = 10;
/// Kinds a client may store.
const KINDS: [&str; 2] = ["heart_rate", "battery"];

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn owner_write_allowed(state: &AppState, headers: &HeaderMap, uri: &axum::http::Uri) -> bool {
    match &state.auth_token {
        Some(expected) => super::auth::provided_owner_token(headers, uri)
            .is_some_and(|t| super::auth::constant_time_eq(t.as_bytes(), expected.as_bytes())),
        None => !headers.contains_key("x-amux-session") && !headers.contains_key("x-amux-worker"),
    }
}

fn server_error(e: anyhow::Error) -> Response {
    tracing::warn!(target: "amux::bluetooth", verdict = "bluetooth_store_failed", error = %e, "bluetooth store failed");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"ok": false, "measured": false, "n_considered": 0, "why_unmeasured": e.to_string()})),
    )
        .into_response()
}

fn bad_request(why: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"ok": false, "measured": false, "n_considered": 0, "why_unmeasured": why, "error": why})),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Ingest
// ---------------------------------------------------------------------------

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct InSample {
    pub id: String,
    pub device: String,
    #[serde(default)]
    pub device_name: String,
    pub kind: String,
    pub ts: f64,
    pub value: f64,
    #[serde(default)]
    pub rr: Option<Vec<f64>>,
}

#[derive(Deserialize)]
struct Batch {
    #[serde(default)]
    source: String,
    /// false: stream to live subscribers without storing (watching, not recording).
    #[serde(default = "yes")]
    store: bool,
    samples: Vec<InSample>,
}

fn yes() -> bool {
    true
}

/// Why a reading is refused, or None when it is storable.
pub(crate) fn sample_problem(s: &InSample, now: f64) -> Option<&'static str> {
    if s.id.trim().is_empty() || s.id.len() > 100 {
        return Some("id missing or longer than 100 characters");
    }
    if s.device.trim().is_empty() || s.device.len() > 200 {
        return Some("device missing or longer than 200 characters");
    }
    if !KINDS.contains(&s.kind.as_str()) {
        return Some("kind must be heart_rate or battery");
    }
    if !s.ts.is_finite() || s.ts < 946_684_800.0 || s.ts > now + 86_400.0 {
        return Some("ts is not epoch seconds between 2000 and tomorrow");
    }
    let range = if s.kind == "heart_rate" { 0.0..=300.0 } else { 0.0..=100.0 };
    if !s.value.is_finite() || !range.contains(&s.value) {
        return Some("value out of range for its kind");
    }
    if s.rr.as_ref().is_some_and(|rr| rr.len() > 64 || rr.iter().any(|v| !v.is_finite() || *v <= 0.0 || *v > 5000.0)) {
        return Some("rr must be at most 64 intervals of 0-5000 ms");
    }
    None
}

/// (accepted, duplicate, rejected[(id, why)]) for one batch.
pub(crate) type IngestOutcome = (usize, usize, Vec<(String, &'static str)>);

pub(crate) fn db_ingest(c: &Connection, source: &str, samples: &[InSample], now: f64) -> rusqlite::Result<IngestOutcome> {
    let (mut accepted, mut duplicate, mut rejected) = (0, 0, Vec::new());
    let mut stmt = c.prepare_cached(
        "INSERT OR IGNORE INTO bluetooth_samples (id, device, device_name, source, kind, ts, value, rr, received)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
    )?;
    for s in samples {
        if let Some(why) = sample_problem(s, now) {
            rejected.push((s.id.clone(), why));
            continue;
        }
        let rr = s.rr.as_ref().filter(|v| !v.is_empty()).map(|v| serde_json::to_string(v).unwrap_or_default());
        let name: String = s.device_name.chars().take(200).collect();
        let n = stmt.execute(params![s.id, s.device, name, source, s.kind, s.ts, s.value, rr, now])?;
        if n == 1 {
            accepted += 1
        } else {
            duplicate += 1
        }
    }
    Ok((accepted, duplicate, rejected))
}

async fn write_value<T, F>(state: &AppState, f: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
{
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let s2 = slot.clone();
    state
        .store
        .write_async(move |c| {
            let v = f(c)?;
            *s2.lock().unwrap_or_else(|e| e.into_inner()) = Some(v);
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await?;
    let v = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    v.ok_or_else(|| anyhow::anyhow!("write produced no value"))
}

async fn ingest(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Json(batch): Json<Batch>,
) -> Response {
    if !owner_write_allowed(&state, &headers, &uri) {
        tracing::warn!(target: "amux::bluetooth", verdict = "bluetooth_write_refused",
            "bluetooth readings write refused: owner credential required");
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "Bluetooth readings are written only by the owner's devices (owner bearer required)"})),
        )
            .into_response();
    }
    if batch.samples.len() > MAX_BATCH {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"ok": false, "error": format!("at most {MAX_BATCH} samples per request")})),
        )
            .into_response();
    }
    let n = batch.samples.len();
    let source: String = batch.source.chars().take(100).collect();
    let src = source.clone();
    let t = now();
    let streamed = publish_live(&source, &batch.samples, batch.store, t);
    if !batch.store {
        let rejected: Vec<Value> = batch.samples.iter()
            .filter_map(|s| sample_problem(s, t).map(|why| json!({"id": s.id, "why": why})))
            .collect();
        return Json(json!({"ok": true, "accepted": 0, "duplicate": 0, "streamed": streamed, "stored": false,
            "rejected": rejected, "measured": true, "n_considered": n})).into_response();
    }
    match write_value(&state, move |c| db_ingest(c, &source, &batch.samples, t)).await {
        Ok((accepted, duplicate, rejected)) => {
            // A batch where nothing stored is the signature of a client bug
            // (wrong units, a stale clock): say so in the log, not only in the reply.
            if !rejected.is_empty() {
                tracing::warn!(target: "amux::bluetooth", verdict = "bluetooth_samples_rejected", source = %src,
                    rejected = rejected.len(), first_why = rejected[0].1, measured = true, n_considered = n,
                    "bluetooth: client sent readings the server refused");
            }
            tracing::info!(target: "amux::bluetooth", verdict = "bluetooth_ingest", source = %src, accepted, duplicate,
                rejected = rejected.len(), measured = true, n_considered = n, "bluetooth readings ingested");
            Json(json!({
                "ok": true, "accepted": accepted, "duplicate": duplicate, "streamed": streamed, "stored": true,
                "rejected": rejected.iter().map(|(id, why)| json!({"id": id, "why": why})).collect::<Vec<_>>(),
                "measured": true, "n_considered": n,
            }))
            .into_response()
        }
        Err(e) => server_error(e),
    }
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct RangeQ {
    from: Option<f64>,
    to: Option<f64>,
    device: Option<String>,
    kind: Option<String>,
    limit: Option<usize>,
    format: Option<String>,
}

impl RangeQ {
    /// Defaults to the last 30 days.
    fn bounds(&self) -> (f64, f64) {
        let to = self.to.unwrap_or_else(|| now() + 60.0);
        (self.from.unwrap_or(to - 30.0 * 86_400.0), to)
    }
}

fn sample_row(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let rr: Option<String> = r.get(7)?;
    Ok(json!({
        "id": r.get::<_, String>(0)?, "device": r.get::<_, String>(1)?, "device_name": r.get::<_, String>(2)?,
        "source": r.get::<_, String>(3)?, "kind": r.get::<_, String>(4)?, "ts": r.get::<_, f64>(5)?,
        "value": r.get::<_, f64>(6)?,
        "rr": rr.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
    }))
}

const COLS: &str = "id, device, device_name, source, kind, ts, value, rr";

fn query_samples(c: &Connection, from: f64, to: f64, device: Option<&str>, kind: Option<&str>, limit: usize) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = c.prepare_cached(&format!(
        "SELECT {COLS} FROM bluetooth_samples
          WHERE ts >= ?1 AND ts < ?2 AND (?3 IS NULL OR device = ?3) AND (?4 IS NULL OR kind = ?4)
          ORDER BY ts LIMIT ?5"
    ))?;
    let rows = stmt.query_map(params![from, to, device, kind, limit as i64], sample_row)?;
    rows.collect()
}

async fn list_samples(State(state): State<AppState>, Query(q): Query<RangeQ>) -> Response {
    let (from, to) = q.bounds();
    if from >= to {
        return bad_request("from must be before to");
    }
    let limit = q.limit.unwrap_or(10_000).min(100_000);
    match state
        .store
        .read_async(move |c| Ok(query_samples(c, from, to, q.device.as_deref(), q.kind.as_deref(), limit)?))
        .await
    {
        Ok(samples) => Json(json!({"ok": true, "measured": true, "n_considered": samples.len(), "limit": limit,
            "from": from, "to": to, "samples": samples}))
        .into_response(),
        Err(e) => server_error(e),
    }
}

/// One heart-rate reading, the input to session grouping.
#[derive(Clone, Debug)]
pub(crate) struct Hr {
    pub device: String,
    pub device_name: String,
    pub ts: f64,
    pub bpm: f64,
}

/// Group heart-rate readings into sessions: per sensor, split where two
/// readings are more than SESSION_GAP_S apart. Input in any order. Newest
/// session first.
pub(crate) fn group_sessions(mut hr: Vec<Hr>) -> Vec<Value> {
    hr.sort_by(|a, b| a.device.cmp(&b.device).then(a.ts.total_cmp(&b.ts)));
    let mut out: Vec<(f64, Value)> = Vec::new();
    let mut i = 0;
    while i < hr.len() {
        let mut j = i + 1;
        while j < hr.len() && hr[j].device == hr[i].device && hr[j].ts - hr[j - 1].ts <= SESSION_GAP_S {
            j += 1;
        }
        let run = &hr[i..j];
        if run.len() >= SESSION_MIN_SAMPLES {
            let start = run[0].ts;
            let end = run[run.len() - 1].ts;
            let sum: f64 = run.iter().map(|h| h.bpm).sum();
            let max = run.iter().map(|h| h.bpm).fold(f64::MIN, f64::max);
            let min = run.iter().map(|h| h.bpm).fold(f64::MAX, f64::min);
            let name = run.iter().rev().find(|h| !h.device_name.is_empty()).map(|h| h.device_name.clone()).unwrap_or_default();
            out.push((
                start,
                json!({
                    "device": run[0].device, "device_name": name, "start": start, "end": end,
                    "duration_s": (end - start).round(), "samples": run.len(),
                    "avg_bpm": (sum / run.len() as f64).round(), "max_bpm": max, "min_bpm": min,
                }),
            ));
        }
        i = j;
    }
    out.sort_by(|a, b| b.0.total_cmp(&a.0));
    out.into_iter().map(|(_, v)| v).collect()
}

async fn sessions(State(state): State<AppState>, Query(q): Query<RangeQ>) -> Response {
    let (from, to) = q.bounds();
    if from >= to {
        return bad_request("from must be before to");
    }
    match state
        .store
        .read_async(move |c| {
            let mut stmt = c.prepare_cached(
                "SELECT device, device_name, ts, value FROM bluetooth_samples
                  WHERE kind = 'heart_rate' AND ts >= ?1 AND ts < ?2 AND (?3 IS NULL OR device = ?3)",
            )?;
            let rows = stmt.query_map(params![from, to, q.device.as_deref()], |r| {
                Ok(Hr { device: r.get(0)?, device_name: r.get(1)?, ts: r.get(2)?, bpm: r.get(3)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<Hr>>>()?)
        })
        .await
    {
        Ok(hr) => {
            let n = hr.len();
            let list = group_sessions(hr);
            Json(json!({"ok": true, "measured": true, "n_considered": n, "from": from, "to": to,
                "gap_s": SESSION_GAP_S, "sessions": list}))
            .into_response()
        }
        Err(e) => server_error(e),
    }
}

async fn devices(State(state): State<AppState>) -> Response {
    match state
        .store
        .read_async(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT device, MAX(device_name), COUNT(*), MIN(ts), MAX(ts),
                        (SELECT value FROM bluetooth_samples b WHERE b.device = s.device AND b.kind = 'battery' ORDER BY ts DESC LIMIT 1),
                        GROUP_CONCAT(DISTINCT source)
                   FROM bluetooth_samples s GROUP BY device ORDER BY 5 DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(json!({
                    "device": r.get::<_, String>(0)?, "device_name": r.get::<_, String>(1)?,
                    "samples": r.get::<_, i64>(2)?, "first_ts": r.get::<_, f64>(3)?, "last_ts": r.get::<_, f64>(4)?,
                    "battery": r.get::<_, Option<f64>>(5)?, "sources": r.get::<_, Option<String>>(6)?,
                }))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<Value>>>()?)
        })
        .await
    {
        Ok(list) => Json(json!({"ok": true, "measured": true, "n_considered": list.len(), "devices": list})).into_response(),
        Err(e) => server_error(e),
    }
}

/// Every reading in a range, as CSV (`format=csv`, the default) or JSON.
async fn export(State(state): State<AppState>, Query(q): Query<RangeQ>) -> Response {
    let (from, to) = q.bounds();
    if from >= to {
        return bad_request("from must be before to");
    }
    let csv = q.format.as_deref() != Some("json");
    match state
        .store
        .read_async(move |c| Ok(query_samples(c, from, to, q.device.as_deref(), q.kind.as_deref(), 1_000_000)?))
        .await
    {
        Ok(samples) if csv => {
            let mut body = String::from("ts,iso,device,device_name,source,kind,value,rr_ms\n");
            for s in &samples {
                let ts = s["ts"].as_f64().unwrap_or(0.0);
                let iso = chrono::DateTime::from_timestamp_millis((ts * 1000.0) as i64)
                    .map(|d| d.to_rfc3339())
                    .unwrap_or_default();
                let rr = s["rr"].as_array().map(|a| a.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
                let q = |v: &Value| format!("\"{}\"", v.as_str().unwrap_or("").replace('"', "\"\""));
                body.push_str(&format!(
                    "{ts},{iso},{},{},{},{},{},{rr}\n",
                    q(&s["device"]), q(&s["device_name"]), q(&s["source"]), q(&s["kind"]), s["value"]
                ));
            }
            (
                [
                    (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                    (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"bluetooth-readings.csv\""),
                ],
                body,
            )
                .into_response()
        }
        Ok(samples) => Json(json!({"ok": true, "measured": true, "n_considered": samples.len(), "samples": samples})).into_response(),
        Err(e) => server_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hr(device: &str, ts: f64, bpm: f64) -> Hr {
        Hr { device: device.into(), device_name: "Strap".into(), ts, bpm }
    }

    #[test]
    fn sessions_split_on_gap_and_per_device() {
        let mut v = Vec::new();
        for i in 0..20 {
            v.push(hr("a", 1000.0 + i as f64, 100.0 + i as f64));
        }
        // Gap longer than SESSION_GAP_S: a second session for the same strap.
        for i in 0..15 {
            v.push(hr("a", 5000.0 + i as f64, 150.0));
        }
        // Another strap overlapping the first session: its own session.
        for i in 0..12 {
            v.push(hr("b", 1005.0 + i as f64, 80.0));
        }
        // Too short to be a session.
        for i in 0..3 {
            v.push(hr("a", 9000.0 + i as f64, 90.0));
        }
        let s = group_sessions(v);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0]["start"], 5000.0, "newest first");
        assert_eq!(s[0]["samples"], 15);
        let first_a = s.iter().find(|x| x["device"] == "a" && x["start"] == 1000.0).unwrap();
        assert_eq!(first_a["max_bpm"], 119.0);
        assert_eq!(first_a["min_bpm"], 100.0);
        assert_eq!(first_a["duration_s"], 19.0);
        assert!(s.iter().any(|x| x["device"] == "b"));
    }

    #[test]
    fn sample_validation() {
        let now = 1_800_000_000.0;
        let ok = InSample { id: "x".into(), device: "d".into(), device_name: String::new(), kind: "heart_rate".into(),
            ts: now - 5.0, value: 120.0, rr: Some(vec![500.0, 510.0]) };
        assert_eq!(sample_problem(&ok, now), None);
        assert!(sample_problem(&InSample { value: 400.0, ..ok.clone() }, now).is_some());
        assert!(sample_problem(&InSample { kind: "steps".into(), ..ok.clone() }, now).is_some());
        assert!(sample_problem(&InSample { ts: 5.0, ..ok.clone() }, now).is_some());
        assert!(sample_problem(&InSample { rr: Some(vec![-1.0]), ..ok.clone() }, now).is_some());
        assert_eq!(sample_problem(&InSample { kind: "battery".into(), value: 87.0, rr: None, ..ok.clone() }, now), None);
        assert!(sample_problem(&InSample { kind: "battery".into(), value: 120.0, rr: None, ..ok }, now).is_some());
    }

    #[test]
    fn ingest_is_idempotent() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../migrations/0201_bluetooth_samples.sql")).unwrap();
        let now = 1_800_000_000.0;
        let s = vec![
            InSample { id: "1".into(), device: "d".into(), device_name: "Strap".into(), kind: "heart_rate".into(),
                ts: now - 2.0, value: 120.0, rr: Some(vec![500.0]) },
            InSample { id: "2".into(), device: "d".into(), device_name: "Strap".into(), kind: "heart_rate".into(),
                ts: now - 1.0, value: 999.0, rr: None },
        ];
        let (a, d, r) = db_ingest(&c, "chrome", &s, now).unwrap();
        assert_eq!((a, d, r.len()), (1, 0, 1));
        let (a, d, _) = db_ingest(&c, "chrome", &s, now).unwrap();
        assert_eq!((a, d), (0, 1), "a retried upload is a duplicate, not a second row");
        let rows = query_samples(&c, 0.0, now + 1.0, None, None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["rr"], json!([500.0]));
    }
}
