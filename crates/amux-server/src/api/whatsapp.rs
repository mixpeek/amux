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
