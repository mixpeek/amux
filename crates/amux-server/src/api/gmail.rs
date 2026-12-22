//! /api/gmail read+send — the Mail view's inbox browser (AMUX-2883).
//!
//! The auth half (accounts/auth/callback/account-delete) lives in
//! gmail_auth.rs; this is the MAILBOX half the SPA has been calling into
//! 404s since the python retirement: labels, inbox summaries, full threads,
//! and the legacy send. All logic is on `GmailClient`
//! (integrations/email.rs) — the same plumbing `/api/email/*` ships on, so
//! token refresh, the 401-retry, and the invalid_grant discriminator are
//! shared rather than re-implemented.
//!
//! Contract from 792ce1f^:amux-server.py:72165-72210 + the helpers at
//! :26762-27320, shapes matched not redesigned:
//!
//!   GET  /api/gmail/labels?account=          {"labels":[...]} (system first)
//!   GET  /api/gmail/inbox?account=&label=INBOX&page_token=&q=
//!                                            {"messages":[summary...],
//!                                             "next_page_token":...}
//!   GET  /api/gmail/thread/{id}?account=     full thread, bodies decoded,
//!                                            unread marked read on open
//!   POST /api/gmail/send                     {account,to,subject,body,
//!                                             reply_to_message_id?,thread_id?}
//!
//! Send goes through `compose_send` (multipart/alternative) with the
//! signature OFF — python's legacy path was bare text/plain MIMEText, and
//! auto-appending a signature here would change what this caller has always
//! sent. Successful sends land in the send-audit ledger like every other
//! API send (AMUX-1897: an unattributed send cost real forensics time).

use super::AppState;
use crate::integrations::email::{email_log, GmailClient};
use axum::extract::{Path as AxPath, Query};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

pub fn routes() -> Router<AppState> {
    routes_with(Arc::new(GmailClient::new_default()))
}

/// Absolute paths, merged (same reason as gmail_auth: a nest wildcard at
/// /api/gmail would shadow the public callback route).
pub fn routes_with(client: Arc<GmailClient>) -> Router<AppState> {
    Router::new()
        .route("/api/gmail/labels", get(labels))
        .route("/api/gmail/inbox", get(inbox))
        .route("/api/gmail/thread/{id}", get(thread))
        .route("/api/gmail/send", post(send))
        .route("/api/gmail/threads", get(threads))
        .route("/api/gmail/counts", get(counts))
        .route("/api/gmail/threads/modify", post(threads_modify))
        .route("/api/gmail/threads/trash", post(threads_trash))
        .route("/api/gmail/attachment", get(attachment))
        .layer(Extension(client))
}

fn qp<'a>(q: &'a HashMap<String, String>, k: &str) -> &'a str {
    q.get(k).map(String::as_str).unwrap_or("")
}

async fn labels(
    Extension(client): Extension<Arc<GmailClient>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let labels = client.list_labels(qp(&q, "account")).await;
    Json(json!({ "labels": labels })).into_response()
}

async fn inbox(
    Extension(client): Extension<Arc<GmailClient>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let label = {
        let l = qp(&q, "label");
        if l.is_empty() {
            "INBOX"
        } else {
            l
        }
    };
    let out = client
        .list_messages(
            qp(&q, "account"),
            label,
            qp(&q, "page_token"),
            qp(&q, "q"),
            50,
        )
        .await;
    Json(out).into_response()
}

async fn thread(
    Extension(client): Extension<Arc<GmailClient>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    Json(client.get_thread(qp(&q, "account"), &id).await).into_response()
}

async fn send(
    Extension(client): Extension<Arc<GmailClient>>,
    headers: axum::http::HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    // The Mail view's own send is the owner's. A worker (or an unproven
    // caller where proof is enforced) sends through /api/email/send or
    // /reply, which hold an outside recipient for the owner; this legacy
    // route has no hold, so it used to be a way around it (owner, 2026-11-25:
    // all direct outbound goes through the approval flow).
    if let Some(worker) = super::email::hdr_lane(&headers) {
        tracing::warn!(worker = %worker, measured = true, n_considered = 1, verdict = "gmail_send_worker_refused",
            "gmail: a worker called the Mail view's send, which has no approval hold; refused");
        return (axum::http::StatusCode::FORBIDDEN, Json(json!({
            "ok": false, "code": "use_email_api",
            "error": "this is the Mail view's send for the owner; a worker sends through /api/email/send or /api/email/reply, which holds an outside recipient for the owner's approval",
        }))).into_response();
    }
    if let super::human_proof::Verdict::Refused = super::human_proof::check(&headers, "gmail_send") {
        return super::human_proof::refusal("gmail_send");
    }
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let s = |k: &str| {
        body.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let (account, to) = (s("account"), s("to"));
    let reply_id = s("reply_to_message_id");
    // Cc, Bcc and the signature are the Email tab's compose window (Gmail's
    // fields). Absent, the send is exactly the legacy one: no Cc, no Bcc,
    // signature off. Gmail's send honours a Bcc header and strips it from
    // what recipients see, so Bcc rides as a header.
    let bcc = crate::integrations::email::one_line(&s("bcc"));
    // References defaults to In-Reply-To (python parity); the reader passes
    // the whole chain so the recipient's client threads a long conversation.
    let refs = if s("references").trim().is_empty() { reply_id.clone() } else { s("references") };
    let extra: Vec<(String, String)> = if bcc.trim().is_empty() { vec![] } else { vec![("Bcc".into(), bcc.clone())] };
    let signature = body.get("signature").and_then(Value::as_bool).unwrap_or(false);
    let result = client
        .compose_send_with_headers(
            &account,
            &to,
            &s("subject"),
            &s("body"),
            &s("cc"),
            &reply_id, // In-Reply-To
            &refs,
            &s("thread_id"),
            signature,
            &[], // the compose window carries no attachments yet
            &extra,
        )
        .await;
    match result {
        Ok(v) => {
            // Audit-log the send like python did — only on success, same
            // endpoint tag, with the session attribution header if present.
            let session = headers
                .get("x-amux-session")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            email_log(
                client.home(),
                json!({
                    "endpoint": "gmail_send_legacy",
                    "via": "gmail",
                    "from": account,
                    "to": to,
                    "cc": s("cc"),
                    "bcc": bcc,
                    "subject": s("subject"),
                    "session": session,
                }),
            );
            Json(v).into_response()
        }
        Err(e) => Json(json!({ "error": e })).into_response(),
    }
}

// ---- the Email tab's Gmail-shaped mailbox ---------------------------------

/// A mailbox write is the owner's, as the send above is: a worker files and
/// archives through its own tools, and an unproven caller is refused where
/// proof is enforced. `None` means go ahead.
fn owner_only(headers: &axum::http::HeaderMap, gate: &'static str) -> Option<Response> {
    if let Some(worker) = super::email::hdr_lane(headers) {
        tracing::warn!(worker = %worker, gate, measured = true, n_considered = 1, verdict = "gmail_mailbox_worker_refused",
            "gmail: a worker called the Email tab's mailbox write; refused");
        return Some((axum::http::StatusCode::FORBIDDEN, Json(json!({
            "ok": false, "code": "owner_mailbox",
            "error": "this is the Email tab's mailbox write for the owner",
        }))).into_response());
    }
    if let super::human_proof::Verdict::Refused = super::human_proof::check(headers, gate) {
        return Some(super::human_proof::refusal(gate));
    }
    None
}

async fn threads(
    Extension(client): Extension<Arc<GmailClient>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    // `label` absent is the inbox; `label=` (present, empty) is All Mail.
    let label = q.get("label").map(String::as_str).unwrap_or("INBOX");
    let max = qp(&q, "max").parse::<usize>().unwrap_or(50);
    Json(client.list_threads(qp(&q, "account"), label, qp(&q, "q"), qp(&q, "page_token"), max).await).into_response()
}

async fn counts(
    Extension(client): Extension<Arc<GmailClient>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let account = qp(&q, "account");
    let labels = client.list_labels(account).await;
    let user: Vec<String> = labels
        .iter()
        .filter(|l| l.get("type").and_then(Value::as_str) == Some("user"))
        .filter_map(|l| l.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let counts = client.label_counts(account, &user).await;
    Json(json!({ "labels": labels, "counts": counts })).into_response()
}

fn id_list(body: &Value, k: &str) -> Vec<String> {
    body.get(k)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

fn write_result(action: &str, account: &str, n: usize, failed: Vec<Value>) -> Response {
    let ok = failed.is_empty();
    tracing::info!(account = %account, action, n_considered = n, failed = failed.len(), measured = true,
        verdict = if ok { "gmail_threads_written" } else { "gmail_threads_partial" }, "gmail: Email tab thread write");
    let status = if ok || failed.len() < n { axum::http::StatusCode::OK } else { axum::http::StatusCode::BAD_GATEWAY };
    (status, Json(json!({ "ok": ok, "changed": n - failed.len(), "failed": failed }))).into_response()
}

async fn threads_modify(
    Extension(client): Extension<Arc<GmailClient>>,
    headers: axum::http::HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if let Some(r) = owner_only(&headers, "gmail_modify") {
        return r;
    }
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let account = body.get("account").and_then(Value::as_str).unwrap_or("").to_string();
    let (ids, add, remove) = (id_list(&body, "ids"), id_list(&body, "add"), id_list(&body, "remove"));
    if account.is_empty() || ids.is_empty() || (add.is_empty() && remove.is_empty()) {
        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({
            "ok": false, "error": "account, ids and at least one of add/remove are required",
        }))).into_response();
    }
    let failed = client.modify_threads(&account, &ids, &add, &remove).await;
    write_result("modify", &account, ids.len(), failed)
}

async fn threads_trash(
    Extension(client): Extension<Arc<GmailClient>>,
    headers: axum::http::HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if let Some(r) = owner_only(&headers, "gmail_trash") {
        return r;
    }
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let account = body.get("account").and_then(Value::as_str).unwrap_or("").to_string();
    let ids = id_list(&body, "ids");
    if account.is_empty() || ids.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": "account and ids are required" }))).into_response();
    }
    let undo = body.get("undo").and_then(Value::as_bool).unwrap_or(false);
    let failed = client.trash_threads(&account, &ids, undo).await;
    write_result(if undo { "untrash" } else { "trash" }, &account, ids.len(), failed)
}

/// One attachment's bytes, for the reader's download and image preview.
async fn attachment(
    Extension(client): Extension<Arc<GmailClient>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (account, message, id) = (qp(&q, "account"), qp(&q, "message"), qp(&q, "id"));
    if account.is_empty() || message.is_empty() || id.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "error": "account, message and id are required" }))).into_response();
    }
    match client.get_attachment(account, message, id).await {
        Ok(bytes) => {
            // Shown inline only for images and PDF; everything else downloads,
            // so a mailed HTML file never runs as this origin.
            let mime = qp(&q, "mime").to_ascii_lowercase();
            let inline_ok = (mime.starts_with("image/") && mime != "image/svg+xml") || mime == "application/pdf";
            let ctype = if inline_ok { mime.clone() } else { "application/octet-stream".to_string() };
            let name: String = qp(&q, "filename").chars().filter(|c| !matches!(c, '"' | '\\' | '\r' | '\n')).collect();
            let disp = format!("{}; filename=\"{}\"", if inline_ok { "inline" } else { "attachment" }, if name.is_empty() { "attachment" } else { &name });
            let mut resp = bytes.into_response();
            let h = resp.headers_mut();
            if let Ok(v) = axum::http::HeaderValue::from_str(&ctype) { h.insert(axum::http::header::CONTENT_TYPE, v); }
            if let Ok(v) = axum::http::HeaderValue::from_str(&disp) { h.insert(axum::http::header::CONTENT_DISPOSITION, v); }
            h.insert(axum::http::header::X_CONTENT_TYPE_OPTIONS, axum::http::HeaderValue::from_static("nosniff"));
            resp
        }
        Err(e) => (axum::http::StatusCode::BAD_GATEWAY, Json(json!({ "error": e, "account": account }))).into_response(),
    }
}
