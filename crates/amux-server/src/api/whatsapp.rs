//! WhatsApp from the owner's own account (bridge/whatsapp_native.rs).
//!
//! - `GET /api/whatsapp/status`: linked, connected, a pending pairing code.
//! - `POST /api/whatsapp/link {phone?}`: link amux as a device. With a phone
//!   number WhatsApp issues an 8-character code to type on the phone; the QR
//!   is `GET /api/whatsapp/link/qr.svg`. The owner's only; a worker is refused.
//! - `POST /api/whatsapp/send {to, text}`: the same rule as email. The owner
//!   (no worker identity) sends at once; a worker may message the owner's own
//!   number at once, and anyone else is held in Outbound for the owner to
//!   approve, edit or schedule (api/outbound.rs), never sent directly.

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::AppState;

/// The lane a send that names no worker is held to (shared with the mail routes).
const UNATTRIBUTED: &str = super::email::UNATTRIBUTED_LANE;

fn digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

fn owner_digits() -> String {
    crate::bridge::setting("AMUX_OWNER_PHONE").map(|p| digits(&p)).unwrap_or_default()
}

fn worker(headers: &HeaderMap) -> Option<String> {
    super::capabilities::acting_worker(&crate::config::amux_home(), headers).or_else(|| {
        headers.get("x-amux-session").and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(String::from)
    })
}

async fn status() -> Response {
    Json(crate::bridge::whatsapp_native::status().await).into_response()
}

async fn link(headers: HeaderMap, b: Option<Json<Value>>) -> Response {
    if let Some(w) = worker(&headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "owner_only",
            "error": format!("{w} is a worker; linking WhatsApp to the owner's account is the owner's to do")}))).into_response();
    }
    let phone = b.and_then(|Json(v)| v.get("phone").and_then(Value::as_str).map(str::to_string));
    match crate::bridge::whatsapp_native::start_link(phone).await {
        Ok(v) => Json(json!({"ok": true, "status": v,
            "next": "On the phone: WhatsApp > Settings > Linked devices > Link a device. Scan the QR (GET /api/whatsapp/link/qr.svg), or tap 'Link with phone number instead' and type pair_code."})).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"ok": false, "error": e}))).into_response(),
    }
}

async fn qr() -> Response {
    match crate::bridge::whatsapp_native::qr_svg() {
        Some(svg) => ([(header::CONTENT_TYPE, "image/svg+xml"), (header::CACHE_CONTROL, "no-store")], svg).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"ok": false, "code": "no_qr", "error": "no pairing in progress: POST /api/whatsapp/link first"}))).into_response(),
    }
}

async fn send(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let to = b.get("to").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let text = [b.get("text"), b.get("body")].into_iter().flatten().find_map(Value::as_str).unwrap_or("").trim().to_string();
    if digits(&to).is_empty() || text.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "code": "missing_fields", "error": "need {to: a phone number, text}"}))).into_response();
    }
    let owner = owner_digits();
    let to_owner = !owner.is_empty() && digits(&to) == owner;
    let mut headers = headers;
    // FAIL CLOSED, the same rule as the mail routes (AMUX-3510): a caller
    // that names no worker and proves no owner is held as lane
    // `unattributed`. On 2026-12-23 an isolated worker's send script (its
    // shell has no AMUX_SESSION) reached this route with no header and was
    // treated as the owner; only the linked device being down kept it from
    // going out unapproved.
    if worker(&headers).is_none() && !to_owner && !super::session_verbs::owner_ui_proof(&state, &headers)
        && super::human_proof::proven(&headers).is_none()
    {
        tracing::warn!(measured = true, n_considered = 1, verdict = "whatsapp_send_unattributed_held",
            "whatsapp: a send named no worker and carried no owner proof; it is held as lane `unattributed`");
        headers.insert("x-amux-session", axum::http::HeaderValue::from_static(UNATTRIBUTED));
    }
    if let Some(w) = worker(&headers) {
        if !to_owner {
            // A worker's message to someone else waits for the owner.
            let mut hold = b.clone();
            hold["channel"] = json!("whatsapp");
            hold["to"] = json!(to);
            hold["text"] = json!(text);
            if hold.get("action").and_then(Value::as_str).is_none_or(str::is_empty) {
                hold["action"] = json!("message");
            }
            // The /whatsapp script has no way to say why; the owner still sees
            // the worker, the recipient and the full text.
            if ["reason", "why"].iter().all(|k| hold.get(*k).and_then(Value::as_str).is_none_or(|v| v.trim().is_empty())) {
                hold["reason"] = json!(format!("{w} sent it with the WhatsApp send command and gave no reason"));
            }
            tracing::info!(worker = %w, measured = true, n_considered = 1, verdict = "whatsapp_send_held",
                "whatsapp: a worker's message to someone else is held in Outbound for the owner");
            return super::outbound::create(State(state), headers, Json(hold)).await;
        }
    }
    match crate::bridge::whatsapp_app::send_to(&to, &text).await {
        Ok(id) => Json(json!({"ok": true, "sent": true, "id": id, "via": if id.starts_with("wa:") { "linked_device" } else { "app" }})).into_response(),
        Err(e) => {
            let code = if e.starts_with("wait:") || e.starts_with("unavailable:") { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::BAD_GATEWAY };
            (code, Json(json!({"ok": false, "sent": false, "error": e}))).into_response()
        }
    }
}

pub fn routes() -> Router<AppState> {
    use axum::routing::{get, post};
    Router::new()
        .route("/api/whatsapp/status", get(status))
        .route("/api/whatsapp/link", post(link))
        .route("/api/whatsapp/link/qr.svg", get(qr))
        .route("/api/whatsapp/send", post(send))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-23: a send with no worker header and no owner proof was
    /// treated as the owner's own. It is held in Outbound as `unattributed`,
    /// and nothing reaches WhatsApp.
    #[tokio::test]
    async fn a_send_that_names_no_worker_and_proves_no_owner_is_held() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        // No linked device and no send script in this home, whatever happens.
        std::fs::write(home.path().join("server.env"),
            "AMUX_OWNER_PHONE=14105550100\nAMUX_WHATSAPP_NATIVE=0\nAMUX_WHATSAPP_APP_SEND=/nonexistent/send-whatsapp.sh\n").unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&home.path().join("amux.db")).unwrap());
        let st = AppState { store, started: std::time::Instant::now(), build_hash: "test".into(),
            auth_token: None, reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)) };
        let r = send(State(st.clone()), HeaderMap::new(),
            Json(json!({"to": "14155550199", "text": "hello from nobody", "reason": "test"}))).await;
        let code = r.status();
        let b: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap_or(Value::Null);
        assert_eq!((code, b["state"].as_str()), (StatusCode::ACCEPTED, Some("held")), "{b}");
        let id = b["id"].as_str().unwrap().trim_start_matches("OUT-").parse::<i64>().unwrap();
        let row = crate::api::outbound::get_in(&st.store.read().unwrap(), id).unwrap().unwrap();
        assert_eq!(row["worker"], UNATTRIBUTED);
    }
}
