//! Telegram connector: poll status and outbound send.
//!
//! Mounted at `/api/telegram`. The bot TOKEN itself is not managed here: it
//! rides the connector credential path (`api/connectors.rs`'s `telegram`
//! registry row, `POST /api/connectors/telegram/credentials`), same as every
//! other API-key connector. Chat links are the chat bridge's: `/link` from
//! the chat, or `POST /api/bridge/links` and `DELETE
//! /api/bridge/links/telegram/<chat_id>`, listed by `GET /api/bridge`.
//!
//! Inbound routing (Telegram -> session) lives in
//! `runtime_jobs::telegram_poll`.

use super::AppState;
use crate::db::telegram as tg_db;
use crate::runtime_jobs::telegram_poll;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use std::sync::Arc;
use crate::integrations::email::{HttpTransport, ReqwestTransport};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::json;

pub fn routes() -> Router<AppState> {
    routes_with(Arc::new(ReqwestTransport::new()))
}
pub fn routes_with(http: Arc<dyn HttpTransport>) -> Router<AppState> {
    Router::new()
        .route("/status", get(status))
        .route("/send", axum::routing::post(send))
        .route("/send-file", axum::routing::post(send_file))
        .layer(Extension(http))
}

fn err(status: StatusCode, body: serde_json::Value) -> Response {
    (status, Json(body)).into_response()
}

async fn status(State(state): State<AppState>) -> Response {
    let mapping_count = state
        .store
        .read()
        .ok()
        .and_then(|conn| tg_db::count(&conn).ok())
        .unwrap_or(0);
    let report = telegram_poll::last_report();
    (
        StatusCode::OK,
        Json(json!({
            "bot_token_set": telegram_poll::bot_token().is_some(),
            "mapping_count": mapping_count,
            "last_poll_at": report.last_poll_at,
            "last_error": report.last_error,
            "messages_routed": report.messages_routed,
            "messages_unlinked": report.messages_unlinked,
            "messages_group_ignored": report.messages_group_ignored,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct SendReq {
    /// Either `session` (resolved to its most-recently-linked chat) or a raw
    /// `chat_id` — exactly one must be present. `session` is the common case
    /// (a hook knows the session it's running as, not the chat_id);
    /// `chat_id` exists for callers that already resolved it (or want to
    /// message a chat with no session mapping at all).
    session: Option<String>,
    chat_id: Option<i64>,
    text: String,
    /// Telegram's `parse_mode` — "HTML" is the only mode this codebase's
    /// senders (the amux-relay Stop hook) produce; MarkdownV2 is valid
    /// Telegram-side too but nothing here generates it. `None` = Telegram's
    /// default plain-text interpretation, unchanged from before this field
    /// existed.
    parse_mode: Option<String>,
}

async fn send(
    State(state): State<AppState>,
    Extension(http): Extension<Arc<dyn HttpTransport>>,
    headers: HeaderMap,
    Json(body): Json<SendReq>,
) -> Response {
    if let Some(worker) = headers.get("X-Amux-Session").and_then(|v| v.to_str().ok()) {
        let conn = state.store.read().ok();
        if let Err(denial) = super::connectors::connector_entitlement_check(
            conn.as_deref(),
            &crate::config::amux_home(),
            worker,
            "telegram",
            None,
        ) {
            tracing::warn!(
                worker,
                verdict = "telegram_send_not_entitled",
                "worker connector scope denied Telegram send"
            );
            return err(StatusCode::FORBIDDEN, denial);
        }
    }
    if body.text.trim().is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "text is required" }),
        );
    }
    let chat_id = match (body.chat_id, body.session.as_deref()) {
        (Some(id), _) => Some(id),
        (None, Some(session)) => {
            let looked_up = state
                .store
                .read()
                .ok()
                .and_then(|conn| tg_db::by_session(&conn, session).ok().flatten());
            match looked_up {
                Some(m) => Some(m.chat_id),
                None => {
                    return err(
                        StatusCode::NOT_FOUND,
                        json!({ "error": "no Telegram chat linked to that session", "session": session }),
                    );
                }
            }
        }
        (None, None) => {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": "one of chat_id or session is required" }),
            );
        }
    };
    let Some(chat_id) = chat_id else {
        unreachable!()
    };
    // A worker's message to a chat it names by id may reach someone outside,
    // so it needs an approved outbound request for that chat
    // (api/outbound.rs, channel telegram, to <chat_id>). A message to the
    // chat linked to its own session (the owner linked it, private only) is
    // its relay to the owner and goes as before.
    let approval = match outbound_approval(&state, &headers, chat_id, body.chat_id.is_some()) {
        Ok(a) => a,
        Err(refusal) => return *refusal,
    };
    let Some(token) = telegram_poll::bot_token() else {
        return err(
            StatusCode::PRECONDITION_FAILED,
            json!({ "error": "TELEGRAM_BOT_TOKEN not set" }),
        );
    };
    match telegram_poll::send_message_with(
        http.as_ref(),
        &token,
        chat_id,
        &body.text,
        body.parse_mode.as_deref(),
    )
    .await
    {
        Ok(()) => {
            if let (Some(id), Some(worker)) = (&approval, headers.get("X-Amux-Session").and_then(|v| v.to_str().ok())) {
                super::outbound::mark_sent(&state, id, worker, &format!("sent to Telegram chat {chat_id}")).await;
            }
            (StatusCode::OK, Json(json!({ "sent": true, "chat_id": chat_id, "approval": approval }))).into_response()
        }
        Err(e) => {
            // Telegram answered 4xx: this send was refused (a deleted group, a
            // blocked bot), which is the caller's chat link, not amux failing.
            // Only a transport failure or a 5xx is a bad gateway.
            let refused = send_error_is_refusal(&e);
            tracing::warn!(chat_id, refused, measured = true, n_considered = 1, verdict = "telegram_send_failed", error = %e,
                "telegram: the send did not go out");
            if refused {
                err(StatusCode::UNPROCESSABLE_ENTITY, json!({ "code": "telegram_chat_refused", "error": e }))
            } else {
                err(StatusCode::BAD_GATEWAY, json!({ "error": e }))
            }
        }
    }
}

/// A worker's message or file to a chat it names by id may reach someone
/// outside, so it needs an approved outbound request for that chat
/// (api/outbound.rs, channel telegram, to <chat_id>). The chat linked to its
/// own session (the owner linked it, private only) is its relay to the owner
/// and goes as before, as does any send without a worker. One rule for /send
/// and /send-file: the file route first shipped without it.
fn outbound_approval(state: &AppState, headers: &HeaderMap, chat_id: i64, by_id: bool) -> Result<Option<String>, Box<Response>> {
    let own_chat = |worker: &str| {
        state.store.read().ok().and_then(|c| tg_db::by_chat(&c, chat_id).ok().flatten()).is_some_and(|m| m.session == worker)
    };
    if let (Some(worker), true) = (headers.get("X-Amux-Session").and_then(|v| v.to_str().ok()).filter(|w| !own_chat(w)), by_id) {
        let host = super::outbound::recipient_key("telegram", &chat_id.to_string());
        let approval = state.store.read().ok().and_then(|c| super::outbound::window_in(&c, worker, &host, crate::config::now_f64() as i64));
        if approval.is_none() {
            tracing::warn!(worker, chat_id, measured = true, n_considered = 1, verdict = "telegram_send_needs_approval",
                "telegram: a worker's message to a chat by id has no approved outbound request; refused");
            return Err(Box::new(err(StatusCode::FORBIDDEN, json!({
                "code": "outbound_needs_approval",
                "error": "a message to a Telegram chat by id needs the owner's approval of that exact message first",
                "next": format!("POST $AMUX_URL/api/outbound {{\"channel\":\"telegram\",\"action\":\"message\",\"to\":\"{chat_id}\",\"text\":...,\"reason\":...}}; send it here once approved"),
            }))));
        }
        return Ok(approval);
    }
    Ok(None)
}

/// True when `send_message_with` failed because Telegram answered with a 4xx
/// other than 429 (rate limiting is transient: it stays a bad gateway).
fn send_error_is_refusal(e: &str) -> bool {
    e.split("(HTTP ")
        .nth(1)
        .and_then(|rest| rest.get(..3))
        .is_some_and(|code| code.starts_with('4') && code != "429" && code.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod send_refusal_tests {
    use super::send_error_is_refusal;

    #[test]
    fn a_4xx_from_telegram_is_a_refusal_and_anything_else_is_not() {
        assert!(send_error_is_refusal("Telegram send rejected (HTTP 403)"));
        assert!(send_error_is_refusal("Telegram send rejected (HTTP 400)"));
        assert!(!send_error_is_refusal("Telegram send rejected (HTTP 502)"));
        assert!(!send_error_is_refusal("Telegram send rejected (HTTP 429)"), "rate limiting is transient");
        assert!(!send_error_is_refusal("connection reset by peer"));
    }
}

#[derive(Deserialize)]
struct SendFileReq {
    session: Option<String>,
    chat_id: Option<i64>,
    /// Absolute path of a regular file on this box. Read by the server, so the
    /// caller never handles the bytes. Secret-bearing locations are refused.
    path: String,
    caption: Option<String>,
    /// `Some(true)` = sendPhoto, `Some(false)` = sendDocument, `None` = photo
    /// for png/jpg/jpeg, document for anything else.
    as_photo: Option<bool>,
}

const SEND_FILE_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// Path components that mean "this file may hold a credential". Matched on any
/// component of the canonical path, so a symlink into one is refused too.
fn path_is_sensitive(p: &std::path::Path) -> bool {
    p.components().any(|c| {
        let n = c.as_os_str().to_string_lossy().to_lowercase();
        matches!(
            n.as_str(),
            ".ssh" | ".gnupg" | "secrets" | ".aws" | ".kube"
                | "server.env" | ".env" | "id_rsa" | "id_ed25519"
        ) || n.starts_with(".claude")
            || n.ends_with(".pem")
            || n.ends_with(".key")
            || n.ends_with(".age")
            || n.starts_with(".env.")
    })
}

async fn send_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SendFileReq>,
) -> Response {
    if let Some(worker) = headers.get("X-Amux-Session").and_then(|v| v.to_str().ok()) {
        let conn = state.store.read().ok();
        if let Err(denial) = super::connectors::connector_entitlement_check(
            conn.as_deref(),
            &crate::config::amux_home(),
            worker,
            "telegram",
            None,
        ) {
            tracing::warn!(
                worker,
                verdict = "telegram_send_not_entitled",
                "worker connector scope denied Telegram send-file"
            );
            return err(StatusCode::FORBIDDEN, denial);
        }
    }
    let chat_id = match (body.chat_id, body.session.as_deref()) {
        (Some(id), _) => id,
        (None, Some(session)) => {
            let looked_up = state
                .store
                .read()
                .ok()
                .and_then(|conn| tg_db::by_session(&conn, session).ok().flatten());
            match looked_up {
                Some(m) => m.chat_id,
                None => {
                    return err(
                        StatusCode::NOT_FOUND,
                        json!({ "error": "no Telegram chat linked to that session", "session": session }),
                    )
                }
            }
        }
        (None, None) => {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": "one of chat_id or session is required" }),
            )
        }
    };
    let approval = match outbound_approval(&state, &headers, chat_id, body.chat_id.is_some()) {
        Ok(a) => a,
        Err(refusal) => return *refusal,
    };
    let canon = match std::fs::canonicalize(&body.path) {
        Ok(p) => p,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("cannot read path: {e}") }),
            )
        }
    };
    if path_is_sensitive(&canon) {
        tracing::warn!("telegram send-file refused sensitive path {}", canon.display());
        return err(
            StatusCode::FORBIDDEN,
            json!({ "error": "path is in a credential location and is refused" }),
        );
    }
    let meta = match std::fs::metadata(&canon) {
        Ok(m) if m.is_file() => m,
        _ => {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": "path is not a regular file" }),
            )
        }
    };
    if meta.len() == 0 || meta.len() > SEND_FILE_MAX_BYTES {
        return err(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "file must be 1 byte to 20 MB", "bytes": meta.len() }),
        );
    }
    let bytes = match std::fs::read(&canon) {
        Ok(b) => b,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("read failed: {e}") }),
            )
        }
    };
    let name = canon
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let ext = canon
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let as_photo = body
        .as_photo
        .unwrap_or(matches!(ext.as_str(), "png" | "jpg" | "jpeg"));
    let caption = body.caption.as_deref().map(|c| c.chars().take(1024).collect::<String>());
    let Some(token) = telegram_poll::bot_token() else {
        return err(
            StatusCode::PRECONDITION_FAILED,
            json!({ "error": "TELEGRAM_BOT_TOKEN not set" }),
        );
    };
    match telegram_poll::send_file(&token, chat_id, &name, &bytes, caption.as_deref(), as_photo)
        .await
    {
        Ok(()) => {
            if let (Some(id), Some(worker)) = (&approval, headers.get("X-Amux-Session").and_then(|v| v.to_str().ok())) {
                super::outbound::mark_sent(&state, id, worker, &format!("sent a file to Telegram chat {chat_id}")).await;
            }
            tracing::info!(
                "telegram send-file ok chat={chat_id} file={name} bytes={} photo={as_photo}",
                bytes.len()
            );
            (
                StatusCode::OK,
                Json(json!({ "sent": true, "chat_id": chat_id, "as_photo": as_photo, "bytes": bytes.len(), "approval": approval })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::warn!("telegram send-file failed chat={chat_id} file={name}: {e}");
            err(StatusCode::BAD_GATEWAY, json!({ "error": e }))
        }
    }
}

#[cfg(test)]
mod send_file_tests {
    use super::path_is_sensitive;
    use std::path::Path;

    #[test]
    fn credential_locations_are_refused_and_plain_files_are_not() {
        for p in ["/home/u/.ssh/id_rsa", "/home/u/.amux/server.env", "/home/u/secrets/x.yaml", "/srv/a/key.pem", "/home/u/app/.env.local"] {
            assert!(path_is_sensitive(Path::new(p)), "{p} must be refused");
        }
        for p in ["/home/u/qr/bill-1.png", "/tmp/invoice.pdf"] {
            assert!(!path_is_sensitive(Path::new(p)), "{p} must be allowed");
        }
    }
}

#[cfg(test)]
mod send_file_approval_tests {
    use super::*;

    fn state(home: &std::path::Path) -> AppState {
        AppState {
            store: std::sync::Arc::new(crate::db::Store::open(&home.join("t.db")).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: Some("tok".into()),
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    async fn call(st: &AppState, worker: Option<&str>, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
        let mut headers = HeaderMap::new();
        if let Some(w) = worker {
            headers.insert("X-Amux-Session", w.parse().unwrap());
        }
        let r = send_file(State(st.clone()), headers, Json(serde_json::from_value(body).unwrap())).await;
        let status = r.status();
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// A file to a chat a worker names by id needs the owner's approval, as a
    /// message does. /send-file first shipped without the check, so a worker
    /// could post any readable file to any chat the bot can reach.
    #[tokio::test]
    async fn a_worker_needs_approval_to_post_a_file_to_a_chat_by_id() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let st = state(home.path());
        let file = home.path().join("bill.png");
        std::fs::write(&file, b"png").unwrap();
        let path = file.to_string_lossy().to_string();

        let (status, body) = call(&st, Some("w1"), json!({"chat_id": 4242, "path": path})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "outbound_needs_approval", "{body}");

        // The owner (no worker header) is not held: it goes on to the token.
        let (status, body) = call(&st, None, json!({"chat_id": 4242, "path": path})).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    }
}
