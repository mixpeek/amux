//! What idle stop sees, and the owner's way to make room now.
//!
//! `GET /api/idle-workers` is the reaper's own survey: every running worker,
//! how long it has been idle and what holds it, beside the memory reading.
//! `POST /api/idle-workers/stop` stops the longest-idle ones the owner chose
//! from a failed start. It runs the reaper's `stop_one`, so a worker that has
//! begun work since the dialog opened is left alone and named.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::health::Admission;
use super::{session_verbs as sv, AppState};
use crate::runtime_jobs::idle_reaper as reaper;

pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(list)).route("/stop", post(stop))
}

async fn list(State(state): State<AppState>) -> Response {
    let survey = reaper::survey(&state).await;
    let mem = reaper::Memory::read();
    let mut all = survey.clone().unwrap_or_default();
    all.sort_by_key(|c| -c.idle_s);
    Json(json!({
        "measured": survey.is_some(),
        "n_considered": all.len(),
        "why_unmeasured": survey.is_none().then_some("the fleet could not be read"),
        "memory": mem,
        "memory_short": mem.short(reaper::mem_pct_limit()),
        "settings": {
            "AMUX_IDLE_STOP_MEM_PCT": reaper::mem_pct_limit(),
            "AMUX_IDLE_STOP_PRESSURE_MIN": reaper::pressure_min(),
        },
        "workers": all.iter().map(reaper::candidate_json).collect::<Vec<_>>(),
    }))
    .into_response()
}

/// Stopping another worker is the owner's act (`worker_stop_refusal`), so this
/// takes the same proof. Body: `{"names": [...]}`.
async fn stop(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let names: Vec<String> = body["names"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();
    if names.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "names the workers to stop"}))).into_response();
    }
    for n in &names {
        if let Some(refusal) = sv::worker_stop_refusal(&state, &headers, n, None) {
            return refusal;
        }
    }
    let (mut stopped, mut kept) = (vec![], vec![]);
    for n in names {
        match reaper::stop_one(&state, &n, reaper::Why::Memory, reaper::pressure_min()).await {
            Ok(_) => stopped.push(n),
            Err(hold) => kept.push(json!({"name": n, "code": hold, "text": reaper::hold_text(&hold)})),
        }
    }
    Json(json!({"ok": kept.is_empty(), "stopped": stopped, "kept": kept})).into_response()
}

/// Refuse to start a worker on a host that is out of memory, saying so and
/// naming the idle workers that could make room. `None`: go ahead.
pub(crate) async fn memory_refusal(state: &AppState, name: &str) -> Option<Response> {
    let admission = admission_now();
    if admission != Admission::Deny {
        return None;
    }
    Some(refusal_response(name, &reaper::Memory::read(), &reaper::offer(state).await))
}

/// How many of the longest idle to offer at once: each frees about 130 MiB.
const OFFER: usize = 3;

fn refusal_response(name: &str, mem: &reaper::Memory, idle: &[reaper::Candidate]) -> Response {
    tracing::warn!(session = %name, pressure = mem.pressure, unavailable_pct = ?mem.unavailable_pct, swap_used_mb = ?mem.swap_used_mb,
        measured = mem.measured, n_considered = idle.len(), verdict = "session_start_refused_memory",
        "start refused: the host is out of memory");
    let swap = mem.swap_used_mb.map(|s| format!(", {:.1} GB swapped to disk", s / 1024.0)).unwrap_or_default();
    // 409, not 503: the dashboard's outbox holds and replays any 5xx as an
    // outage, so the owner saw "1 pending" instead of this answer.
    (
        StatusCode::CONFLICT,
        Json(json!({
            "ok": false,
            "code": "out_of_memory",
            "error": format!("{name} was not started: this machine is out of memory (pressure {}{swap}).", mem.pressure),
            "memory": mem,
            "idle": idle.iter().take(OFFER).map(reaper::candidate_json).collect::<Vec<_>>(),
            "idle_total": idle.len(),
        })),
    )
        .into_response()
}

#[cfg(not(test))]
fn admission_now() -> Admission {
    if crate::environment::process("AMUX_START_MEM_GATE").as_deref().map(str::trim) == Some("0") {
        return Admission::Allow;
    }
    super::health::admission()
}

// Tests say what the host reads; the suite must not depend on this machine's
// memory (see `health::AdmissionOverride`).
#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_ADMISSION: Admission; }
#[cfg(test)]
fn admission_now() -> Admission {
    TEST_ADMISSION.try_with(|a| *a).unwrap_or(Admission::Allow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_start_refused_for_memory_says_so_and_names_the_longest_idle() {
        let mem = reaper::Memory { measured: true, unavailable_pct: Some(96.0), admission: Admission::Deny, pressure: "critical", swap_used_mb: Some(12288.0) };
        let idle: Vec<_> = (0..5)
            .map(|i| reaper::Candidate { name: format!("w{i}"), idle_s: 9000 - i, limit_min: 30, holds: vec![] })
            .collect();
        let r = refusal_response("new-one", &mem, &idle);
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let b: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(b["code"], "out_of_memory");
        assert!(b["error"].as_str().unwrap().contains("out of memory") && b["error"].as_str().unwrap().contains("12.0 GB"), "{b}");
        assert_eq!((b["idle"].as_array().unwrap().len(), b["idle"][0]["name"].as_str(), b["idle_total"].as_u64()), (3, Some("w0"), Some(5)));
    }
}
