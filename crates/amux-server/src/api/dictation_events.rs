//! A durable record of every dictation take (owner, 2026-12-08: "The mic is
//! unreliable in amux dictation can u make sure that sort of shit gets logged
//! so we can troubleshoot").
//!
//! Dictation history keeps only takes that produced text. Client beacons went
//! to a 500-entry in-memory ring that empties on every deploy and to a log that
//! rolls over in about two hours, so a take that failed, heard nothing, or lost
//! its microphone could not be looked at afterwards. The page now posts each
//! step of a take here (`POST /api/dictation/events`): started (which path,
//! which mic was asked for and which one recorded), microphone changes and
//! dropouts during the take, and how it ended (length, bytes, how loud the
//! audio was, text or the error). They are kept 30 days.
//!
//! `GET /api/dictation/diagnostics?since_h=168` reads them back: takes started,
//! how each ended, the share that failed or came back silent, the recent
//! failures with their mic and path, and how often the microphones changed.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

use super::AppState;

const KEEP_S: i64 = 30 * 86_400;
const MAX_BODY: usize = 4_000;

/// Verdicts that mean a take did not give the person their words.
pub const FAILED: &[&str] = &[
    "dict_take_failed", "dict_take_silent", "dict_native_error", "dict_native_empty", "dict_native_save_failed",
    "mic_permission_refused", "dict_recorder_error", "dict_track_ended", "dict_send_failed", "dict_storage_hung",
    "dict_live_recover_failed", "dict_take_stuck",
];

fn now() -> i64 {
    crate::config::now_f64() as i64
}

/// `POST /api/dictation/events {verdict, take?, ...}`: keep one step of a take.
pub async fn record(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let verdict = body.get("verdict").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if verdict.is_empty() || verdict.len() > 80 {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "verdict required (a short name such as dict_take_started)"}))).into_response();
    }
    let take = body.get("take").map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default();
    let hdr = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").chars().take(200).collect::<String>();
    let (client, ua) = (hdr("x-amux-client"), hdr("user-agent"));
    let mut raw = body.to_string();
    if raw.len() > MAX_BODY {
        raw = json!({"verdict": verdict, "take": take, "truncated": raw.len()}).to_string();
    }
    let failed = FAILED.contains(&verdict.as_str());
    if failed {
        tracing::warn!(verdict = %verdict, take = %take, client = %client, payload = %raw, measured = true, n_considered = 1,
            "dictation: a take did not give the person their words");
    } else {
        tracing::info!(verdict = %verdict, take = %take, client = %client, payload = %raw, measured = true, n_considered = 1,
            "dictation event");
    }
    let at = now();
    let res = state
        .store
        .write_async(move |c| {
            c.execute(
                "INSERT INTO dictation_events (ts, verdict, take, client, ua, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![at, verdict, take, client, ua, raw],
            )?;
            c.execute("DELETE FROM dictation_events WHERE ts < ?1", [at - KEEP_S])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    match res {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "dictation_event_not_saved",
                "dictation: a take's event could not be stored; the log line above is the only copy");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": e.to_string()}))).into_response()
        }
    }
}

/// One stored event, parsed.
#[derive(Debug, Clone)]
pub struct Ev {
    pub ts: i64,
    pub verdict: String,
    pub take: String,
    pub body: Value,
}

/// The summary `diagnostics` answers, from events oldest first.
pub fn summarize(evs: &[Ev]) -> Value {
    let mut by_verdict: BTreeMap<String, i64> = BTreeMap::new();
    for e in evs {
        *by_verdict.entry(e.verdict.clone()).or_default() += 1;
    }
    // A take is its started event plus whatever shares its id.
    let mut takes: BTreeMap<String, Vec<&Ev>> = BTreeMap::new();
    for e in evs.iter().filter(|e| !e.take.is_empty()) {
        takes.entry(e.take.clone()).or_default().push(e);
    }
    let started: Vec<&Vec<&Ev>> = takes.values().filter(|v| v.iter().any(|e| e.verdict == "dict_take_started")).collect();
    let ended_how = |t: &Vec<&Ev>| -> &'static str {
        // Text delivered decides it: the outbox retries a failed send, so a
        // take can report dict_send_failed and then dict_take_done.
        if t.iter().any(|e| matches!(e.verdict.as_str(), "dict_take_done" | "dict_native_done")) {
            "ok"
        } else if t.iter().any(|e| e.verdict == "dict_take_silent") {
            "silent"
        } else if t.iter().any(|e| e.verdict == "dict_take_stuck") {
            // The page's watchdog ended a take the app stopped answering (AF-1783).
            "stuck"
        } else if t.iter().any(|e| FAILED.contains(&e.verdict.as_str())) {
            "failed"
        } else if t.iter().any(|e| e.verdict == "dict_cancelled") {
            "cancelled"
        } else {
            "no_end_reported"
        }
    };
    let mut outcomes: BTreeMap<&str, i64> = BTreeMap::new();
    let mut recent_failures = Vec::new();
    for t in &started {
        let how = ended_how(t);
        *outcomes.entry(how).or_default() += 1;
        if matches!(how, "silent" | "failed" | "stuck" | "no_end_reported") {
            let start = t.iter().find(|e| e.verdict == "dict_take_started").map(|e| e.body.clone()).unwrap_or(Value::Null);
            recent_failures.push(json!({
                "take": t[0].take, "ts": t[0].ts, "outcome": how,
                "path": start.get("path"), "mic_asked": start.get("mic_asked"), "mic_used": start.get("mic_used"),
                "steps": t.iter().map(|e| e.verdict.clone()).collect::<Vec<_>>(),
                "last": t.last().map(|e| e.body.clone()),
            }));
        }
    }
    recent_failures.reverse();
    recent_failures.truncate(20);
    let n = started.len() as i64;
    let bad = ["silent", "failed", "stuck"].iter().map(|k| outcomes.get(k).copied().unwrap_or(0)).sum::<i64>();
    json!({
        "takes_started": n,
        "outcomes": outcomes,
        "failure_rate": if n > 0 { json!((bad as f64 / n as f64 * 1000.0).round() / 1000.0) } else { Value::Null },
        "by_verdict": by_verdict,
        "mic_changes": by_verdict.get("dict_mic_changed").copied().unwrap_or(0),
        "recent_failures": recent_failures,
    })
}

/// `GET /api/dictation/diagnostics?since_h=168`: how dictation has gone.
pub async fn diagnostics(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let since_h: i64 = q.get("since_h").and_then(|v| v.parse().ok()).filter(|v| *v > 0).unwrap_or(168).min(24 * 30);
    let from = now() - since_h * 3600;
    let rows = state.store.read().map_err(|e| e.to_string()).and_then(|c| {
        let mut st = c
            .prepare("SELECT ts, verdict, take, body FROM dictation_events WHERE ts >= ?1 ORDER BY id")
            .map_err(|e| e.to_string())?;
        let v: Vec<Ev> = st
            .query_map([from], |r| {
                let body: String = r.get(3)?;
                Ok(Ev { ts: r.get(0)?, verdict: r.get(1)?, take: r.get(2)?, body: serde_json::from_str(&body).unwrap_or(Value::Null) })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        Ok(v)
    });
    match rows {
        Ok(evs) => {
            let mut s = summarize(&evs);
            s["measured"] = json!(true);
            s["n_considered"] = json!(evs.len());
            s["since_h"] = json!(since_h);
            s["note"] = json!("Events the dashboard and Mac app post for each dictation take, kept 30 days. A take with no end reported was cut off before the page could say how it ended.");
            Json(s).into_response()
        }
        Err(e) => Json(json!({"measured": false, "n_considered": 0, "why_unmeasured": e, "since_h": since_h})).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(ts: i64, verdict: &str, take: &str, body: Value) -> Ev {
        Ev { ts, verdict: verdict.into(), take: take.into(), body }
    }

    #[test]
    fn takes_are_judged_by_how_they_ended() {
        let evs = vec![
            ev(1, "dict_take_started", "a", json!({"path": "web", "mic_used": "MacBook Pro Microphone"})),
            ev(2, "dict_take_done", "a", json!({"ms": 4000})),
            ev(3, "dict_take_started", "b", json!({"path": "web", "mic_asked": "AirPods", "mic_used": "AirPods"})),
            ev(4, "dict_mic_changed", "b", json!({"removed": 1})),
            ev(5, "dict_track_ended", "b", json!({})),
            ev(6, "dict_take_started", "c", json!({"path": "native"})),
            ev(7, "dict_take_silent", "c", json!({"peak": 0.01})),
            ev(8, "dict_take_started", "d", json!({"path": "web"})),
            ev(9, "dict_take_started", "e", json!({"path": "web"})),
            ev(10, "dict_cancelled", "e", json!({})),
        ];
        let s = summarize(&evs);
        assert_eq!(s["takes_started"], 5);
        assert_eq!(s["outcomes"], json!({"ok": 1, "failed": 1, "silent": 1, "no_end_reported": 1, "cancelled": 1}));
        assert_eq!(s["failure_rate"], json!(0.4), "silent and failed over all started");
        assert_eq!(s["mic_changes"], 1);
        let f = s["recent_failures"].as_array().unwrap();
        assert_eq!(f.len(), 3);
        assert_eq!(f[0]["take"], "d", "newest first");
        let b = f.iter().find(|x| x["take"] == "b").unwrap();
        assert_eq!(b["mic_used"], "AirPods");
        assert_eq!(b["steps"], json!(["dict_take_started", "dict_mic_changed", "dict_track_ended"]));
    }

    #[test]
    fn a_take_whose_retry_delivered_text_is_ok() {
        let evs = vec![
            ev(1, "dict_take_started", "r", json!({"path": "web"})),
            ev(2, "dict_send_failed", "r", json!({"error": "network"})),
            ev(3, "dict_take_done", "r", json!({"ms": 3000})),
        ];
        let s = summarize(&evs);
        assert_eq!(s["outcomes"], json!({"ok": 1}));
        assert_eq!(s["failure_rate"], json!(0.0));
        assert_eq!(s["recent_failures"], json!([]));
    }

    #[test]
    fn a_take_the_watchdog_ended_reads_as_stuck() {
        let evs = vec![
            ev(1, "dict_take_started", "s", json!({"path": "native"})),
            ev(2, "dict_take_stuck", "s", json!({"reason": "native_never_started", "ms": 10000})),
        ];
        let s = summarize(&evs);
        assert_eq!(s["outcomes"], json!({"stuck": 1}));
        assert_eq!(s["failure_rate"], json!(1.0));
        assert_eq!(s["recent_failures"][0]["last"]["reason"], "native_never_started");
        assert!(FAILED.contains(&"dict_take_stuck"), "logged at WARN");
    }

    #[test]
    fn no_takes_reads_as_none_not_zero_failure() {
        let s = summarize(&[]);
        assert_eq!(s["takes_started"], 0);
        assert!(s["failure_rate"].is_null());
    }
}
