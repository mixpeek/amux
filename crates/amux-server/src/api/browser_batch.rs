//! Several browser steps in one call: `amux browser route batch`.
//!
//! Filling a form of five fields cost a worker five calls, and each call is a
//! model turn over its whole context: seconds of waiting for milliseconds of
//! browser work. Athena's agent sends up to 25 steps at once and gets one
//! picture back (`chrome_batch`; measured 2026-12-24, a form in three calls).
//!
//! Every step goes through the same door as a single call, with the caller's
//! own headers, so take over, profile scope, outbound approval and the audit
//! record apply to each one. The batch stops at the first step that fails:
//! the steps after it were written for a page that is not there.
use super::AppState;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Instant;

const MAX_STEPS: usize = 25;
/// Verbs a step may name. `start`, `stop` and `advance` change which browser
/// the later steps would land on.
const STEP_VERBS: [&str; 3] = ["navigate", "state", "screenshot"];

#[derive(Deserialize)]
pub struct Batch {
    session: String,
    steps: Vec<Value>,
    /// What to read when the last step has run: `state` (default), `screenshot` or `none`.
    #[serde(default)]
    then: Option<String>,
}

/// A step as the route verb and body it runs.
fn step(v: &Value) -> Result<(String, Value), String> {
    let Some(o) = v.as_object() else { return Err("each step is an object, e.g. {\"action\":\"click\",\"ref\":\"e3\"}".into()) };
    let mut body = o.clone();
    if let Some(verb) = body.remove("verb") {
        let verb = verb.as_str().unwrap_or("").to_string();
        return if STEP_VERBS.contains(&verb.as_str()) { Ok((verb, Value::Object(body))) }
            else { Err(format!("a step cannot be {verb:?}; use an action, or verb {}", STEP_VERBS.join(", "))) };
    }
    if o.get("action").and_then(Value::as_str).is_none_or(|a| a.trim().is_empty()) {
        return Err("a step needs an action (amux browser actions lists them) or a verb".into());
    }
    Ok(("action".into(), Value::Object(body)))
}

/// The steps as (verb, body), and what to read once they have run.
type Plan = (Vec<(String, Value)>, Option<String>);

fn read(b: &Batch) -> Result<Plan, String> {
    if b.steps.is_empty() || b.steps.len() > MAX_STEPS {
        return Err(format!("steps takes 1 to {MAX_STEPS} steps, got {}", b.steps.len()));
    }
    let then = match b.then.as_deref().map(str::trim).unwrap_or("state") {
        "none" => None,
        "state" => Some("state".to_string()),
        "screenshot" | "shot" => Some("screenshot".to_string()),
        other => return Err(format!("then is state, screenshot or none, not {other:?}")),
    };
    // All of it is checked before any of it runs.
    let steps = b.steps.iter().enumerate()
        .map(|(i, s)| step(s).map_err(|e| format!("step {}: {e}", i + 1)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((steps, then))
}

/// What a step's reply is worth in a list of them.
fn brief(n: usize, verb: &str, body: &Value, v: &Value) -> Value {
    let mut out = json!({ "step": n, "did": body.get("action").and_then(Value::as_str).unwrap_or(verb) });
    for k in ["observed_effect", "expect", "clicked", "typed", "field_after", "moved", "pane", "page", "path", "data", "result", "note"] {
        if let Some(x) = v.get(k).filter(|x| !x.is_null()) {
            out[k] = x.clone();
        }
    }
    out
}

fn failed(status: StatusCode, v: &Value) -> bool {
    !status.is_success() || v.get("error").is_some_and(|e| !e.is_null()) || v.get("ok") == Some(&json!(false)) || v.get("bot_check").is_some()
}

/// `POST /api/browser/routing/batch {session, steps, then}`
pub async fn batch(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Batch>) -> Response {
    let started = Instant::now();
    let (steps, then) = match read(&b) {
        Ok(x) => x,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e,
            "next": "amux browser route batch '{\"steps\":[{\"action\":\"input\",\"ref\":\"e2\",\"text\":\"Ann\"},{\"action\":\"click\",\"ref\":\"e5\"}]}'" }))).into_response(),
    };
    let total = steps.len();
    let mut did = Vec::with_capacity(total);
    for (i, (verb, body)) in steps.into_iter().enumerate() {
        let (status, v) = super::browser_routing::one(&state, &headers, &b.session, &verb, body.clone()).await;
        if failed(status, &v) {
            tracing::info!(session = %b.session, done = i, total, step = i + 1, ms = started.elapsed().as_millis() as u64,
                measured = true, n_considered = total, verdict = "browser_batch_stopped", "a browser batch stopped at a step that failed");
            // The step's own reply, whole: it carries the error and what to run next.
            let mut out = v;
            if let Some(o) = out.as_object_mut() {
                o.insert("ok".into(), json!(false));
                o.insert("stopped_at".into(), json!(i + 1));
                o.insert("not_run".into(), json!(total - i - 1));
                o.insert("steps".into(), json!(did));
            }
            let code = if status.is_success() { StatusCode::UNPROCESSABLE_ENTITY } else { status };
            return (code, Json(out)).into_response();
        }
        did.push(brief(i + 1, &verb, &body, &v));
    }
    let mut out = json!({ "ok": true, "steps": did });
    if let Some(verb) = then {
        let (status, v) = super::browser_routing::one(&state, &headers, &b.session, &verb, json!({})).await;
        out[if verb == "state" { "state" } else { "screenshot" }] = v;
        out["read_ok"] = json!(status.is_success());
    }
    tracing::info!(session = %b.session, done = total, total, ms = started.elapsed().as_millis() as u64,
        measured = true, n_considered = total, verdict = "browser_batch_done", "a browser batch ran");
    Json(out).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(steps: Value, then: Option<&str>) -> Batch {
        Batch { session: "w".into(), steps: steps.as_array().unwrap().clone(), then: then.map(str::to_string) }
    }

    #[test]
    fn steps_are_actions_or_reads_and_never_change_the_browser() {
        let (s, then) = read(&b(json!([{"action":"click","ref":"e1"}, {"verb":"navigate","url":"https://a.test"}]), None)).unwrap();
        assert_eq!(s[0], ("action".into(), json!({"action":"click","ref":"e1"})));
        assert_eq!(s[1], ("navigate".into(), json!({"url":"https://a.test"})));
        assert_eq!(then.as_deref(), Some("state"));
        for verb in ["stop", "start", "advance", "goal", "batch"] {
            assert!(read(&b(json!([{"verb": verb}]), None)).unwrap_err().starts_with("step 1:"), "{verb}");
        }
    }

    #[test]
    fn a_bad_batch_is_refused_whole() {
        assert!(read(&b(json!([]), None)).is_err());
        assert!(read(&b(json!(vec![json!({"action":"wait"}); MAX_STEPS + 1]), None)).is_err());
        assert!(read(&b(json!([{"action":"click"}, {"ref":"e1"}]), None)).unwrap_err().starts_with("step 2:"));
        assert!(read(&b(json!([{"action":"click"}]), Some("video"))).is_err());
    }

    #[test]
    fn a_step_that_did_not_do_its_job_stops_the_batch() {
        assert!(failed(StatusCode::CONFLICT, &json!({})));
        assert!(failed(StatusCode::OK, &json!({"ok": false})));
        assert!(failed(StatusCode::OK, &json!({"ok": true, "bot_check": {"provider": "x"}})));
        assert!(!failed(StatusCode::OK, &json!({"ok": true, "error": null})));
    }
}
